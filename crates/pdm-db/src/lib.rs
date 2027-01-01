//! PDM database layer: migration runner and repository queries.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

use chrono::{DateTime, Duration, Utc};
use pdm_core::revision::{ReleaseKind, RevisionSettings};
use pdm_core::*;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

pub mod migrate;
pub mod password;
mod scim;

pub use password::{hash_password, verify_password};
pub use scim::*;

// ── Migrations ───────────────────────────────────────────────────────────

pub async fn migrate(pool: &PgPool) -> Result<(), PdmError> {
    migrate::run_migrations(pool).await
}

// ── Organizations ────────────────────────────────────────────────────────

pub async fn create_org(pool: &PgPool, name: &str) -> Result<Organization, PdmError> {
    let org = sqlx::query_as::<_, Organization>(
        "INSERT INTO organizations (name) VALUES ($1) RETURNING id, name, created_at",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    // Orgs created after migration 0014 missed its one-time seed.
    seed_standard_lifecycle(pool, org.id).await?;
    Ok(org)
}

/// Seed the "Standard" lifecycle (wip -> in_review -> released -> obsolete) for one org.
/// Idempotent: safe to call where the migration's org-wide seed has not run for this org.
pub async fn seed_standard_lifecycle(pool: &PgPool, org_id: Uuid) -> Result<(), PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    seed_standard_lifecycle_in(&mut conn, org_id).await
}

/// The same seed inside a transaction, so the first-run setup can seed the organization it
/// makes in the same transaction that makes it.
async fn seed_standard_lifecycle_in(conn: &mut sqlx::PgConnection, org_id: Uuid) -> Result<(), PdmError> {
    let def_id: Uuid = match sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO lifecycle_definitions (org_id, name)
         SELECT $1, 'Standard'
         WHERE NOT EXISTS (SELECT 1 FROM lifecycle_definitions d WHERE d.org_id = $1)
         RETURNING id",
    )
    .bind(org_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(PdmError::Db)?
    {
        Some(id) => id,
        None => sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM lifecycle_definitions WHERE org_id = $1 AND name = 'Standard'",
        )
        .bind(org_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(PdmError::Db)?,
    };
    for (name, is_released, is_terminal) in [
        ("wip", false, false),
        ("in_review", false, false),
        ("released", true, false),
        ("obsolete", false, true),
    ] {
        sqlx::query(
            "INSERT INTO lifecycle_states (definition_id, name, is_released, is_terminal)
             SELECT $1, $2, $3, $4
             WHERE NOT EXISTS (
                 SELECT 1 FROM lifecycle_states st WHERE st.definition_id = $1 AND st.name = $2
             )",
        )
        .bind(def_id)
        .bind(name)
        .bind(is_released)
        .bind(is_terminal)
        .execute(&mut *conn)
        .await
        .map_err(PdmError::Db)?;
    }
    for (from, to) in [
        ("wip", "in_review"),
        ("in_review", "released"),
        ("released", "obsolete"),
    ] {
        sqlx::query(
            "INSERT INTO lifecycle_transitions (definition_id, from_state, to_state)
             SELECT d.id, fs.id, ts.id
             FROM lifecycle_definitions d
             JOIN lifecycle_states fs ON fs.definition_id = d.id AND fs.name = $1
             JOIN lifecycle_states ts ON ts.definition_id = d.id AND ts.name = $2
             WHERE d.org_id = $3
               AND NOT EXISTS (
                   SELECT 1 FROM lifecycle_transitions t
                   WHERE t.definition_id = d.id AND t.from_state = fs.id AND t.to_state = ts.id
               )",
        )
        .bind(from)
        .bind(to)
        .bind(org_id)
        .execute(&mut *conn)
        .await
        .map_err(PdmError::Db)?;
    }
    Ok(())
}

pub async fn get_org_by_name(pool: &PgPool, name: &str) -> Result<Option<Organization>, PdmError> {
    sqlx::query_as::<_, Organization>(
        "SELECT id, name, created_at FROM organizations WHERE name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_org_by_id(pool: &PgPool, id: Uuid) -> Result<Option<Organization>, PdmError> {
    sqlx::query_as::<_, Organization>(
        "SELECT id, name, created_at FROM organizations WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub fn parse_gpu_policy(s: &str) -> Result<&'static str, PdmError> {
    match s.trim() {
        "auto" => Ok("auto"),
        "hardware" => Ok("hardware"),
        "software" => Ok("software"),
        "cpu" => Ok("cpu"),
        _ => Err(PdmError::BadRequest(
            "gpu_policy must be auto, hardware, software or cpu".into(),
        )),
    }
}

/// Preview renderer policy (`auto` / `hardware` / `software` / `cpu`). The renderer runs on
/// the shared worker, so the policy is server-wide (`host_settings`, set by a host admin);
/// `_org_id` is kept so callers read it the same way as before it moved there.
pub async fn get_gpu_policy(pool: &PgPool, _org_id: Uuid) -> Result<String, PdmError> {
    let v = get_host_setting_str(pool, HOST_GPU_POLICY).await?;
    match v.as_deref().and_then(|s| parse_gpu_policy(s).ok()) {
        Some(p) => Ok(p.to_string()),
        None => Ok("auto".into()),
    }
}

pub fn parse_preview_style(style: &str) -> Result<&'static str, PdmError> {
    match style {
        "transparent" => Ok("transparent"),
        "viewport" => Ok("viewport"),
        _ => Err(PdmError::BadRequest(
            "preview_style must be transparent or viewport".into(),
        )),
    }
}

pub async fn get_preview_style(pool: &PgPool, org_id: Uuid) -> Result<String, PdmError> {
    let style: Option<String> =
        sqlx::query_scalar("SELECT settings->>'preview_style' FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?
            .flatten();
    Ok(style
        .as_deref()
        .and_then(|s| parse_preview_style(s).ok())
        .unwrap_or("transparent")
        .to_string())
}

pub async fn set_preview_style(
    pool: &PgPool,
    org_id: Uuid,
    style: &str,
) -> Result<String, PdmError> {
    let style = parse_preview_style(style)?;
    sqlx::query("UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{preview_style}', to_jsonb($1::text), true) WHERE id = $2")
        .bind(style).bind(org_id).execute(pool).await.map_err(PdmError::Db)?;
    Ok(style.to_string())
}

// ── Organization default reading font ──────────────────────────────────

/// The org's default reading font (`settings->'reading_font'`); unset or unreadable faces read
/// as `system`.
pub async fn get_reading_font(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<pdm_core::reading_font::ReadingFont, PdmError> {
    let v: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT settings->'reading_font' FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?
            .flatten();
    Ok(pdm_core::reading_font::ReadingFont::from_stored(v.as_ref()))
}

/// Store the org's default reading font (parsed by `ReadingFont::parse`); returns what reads back.
pub async fn set_reading_font(
    pool: &PgPool,
    org_id: Uuid,
    font: &pdm_core::reading_font::ReadingFont,
) -> Result<pdm_core::reading_font::ReadingFont, PdmError> {
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{reading_font}', $1, true) WHERE id = $2",
    )
    .bind(font.to_json())
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    get_reading_font(pool, org_id).await
}

// ── Organization branding ──────────────────────────────────────────────

/// Stored branding as read back: an absent or unreadable object gives the default; entries that
/// no longer pass validation are dropped one by one (see `BrandingSettings::sanitized`).
fn parse_branding(v: Option<serde_json::Value>) -> pdm_core::branding::BrandingSettings {
    v.and_then(|v| serde_json::from_value::<pdm_core::branding::BrandingSettings>(v).ok())
        .map(pdm_core::branding::BrandingSettings::sanitized)
        .unwrap_or_default()
}

/// The org's branding (`settings->'branding'`).
pub async fn get_branding(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<pdm_core::branding::BrandingSettings, PdmError> {
    let v: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT settings->'branding' FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?
            .flatten();
    Ok(parse_branding(v))
}

/// Apply a partial update to the org's branding (`BrandingSettings::apply_patch`) and store it,
/// holding the organization row locked from read to write so two admins' saves, or a save and
/// a reset, cannot overwrite each other. Returns the stored settings and what changed.
pub async fn update_branding(
    pool: &PgPool,
    org_id: Uuid,
    patch: &serde_json::Value,
) -> Result<
    (
        pdm_core::branding::BrandingSettings,
        pdm_core::branding::BrandingChange,
    ),
    PdmError,
> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let row: Option<Option<serde_json::Value>> = sqlx::query_scalar(
        "SELECT settings->'branding' FROM organizations WHERE id = $1 FOR UPDATE",
    )
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some(current) = row else {
        return Err(PdmError::NotFound("organization".into()));
    };
    let mut settings = parse_branding(current);
    let change = settings.apply_patch(patch)?;
    let json = serde_json::to_value(&settings).map_err(|e| PdmError::Internal(e.to_string()))?;
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{branding}', $1, true) WHERE id = $2",
    )
    .bind(json)
    .bind(org_id)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok((settings, change))
}

/// Store the org's branding (validated first; replaces the whole object). Returns what was
/// stored.
pub async fn set_branding(
    pool: &PgPool,
    org_id: Uuid,
    settings: &pdm_core::branding::BrandingSettings,
) -> Result<pdm_core::branding::BrandingSettings, PdmError> {
    let mut settings = settings.clone();
    settings.validate()?;
    let json = serde_json::to_value(&settings).map_err(|e| PdmError::Internal(e.to_string()))?;
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{branding}', $1, true) WHERE id = $2",
    )
    .bind(json)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(settings)
}

/// Remove the org's branding: the settings and every branding image.
pub async fn clear_branding(pool: &PgPool, org_id: Uuid) -> Result<(), PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query("UPDATE organizations SET settings = settings - 'branding' WHERE id = $1")
        .bind(org_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    sqlx::query("DELETE FROM org_branding_assets WHERE org_id = $1")
        .bind(org_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)
}

/// A branding image's details without its bytes (`kind` is `logo` or `icon`).
pub async fn get_branding_asset_meta(
    pool: &PgPool,
    org_id: Uuid,
    kind: &str,
) -> Result<Option<pdm_core::branding::BrandingAssetMeta>, PdmError> {
    sqlx::query_as(
        "SELECT mime, sha256, width, height, octet_length(bytes) AS size_bytes, updated_at
         FROM org_branding_assets WHERE org_id = $1 AND kind = $2",
    )
    .bind(org_id)
    .bind(kind)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// A branding image with its bytes.
pub async fn get_branding_asset(
    pool: &PgPool,
    org_id: Uuid,
    kind: &str,
) -> Result<Option<pdm_core::branding::BrandingAsset>, PdmError> {
    sqlx::query_as(
        "SELECT mime, sha256, width, height, octet_length(bytes) AS size_bytes, updated_at, bytes
         FROM org_branding_assets WHERE org_id = $1 AND kind = $2",
    )
    .bind(org_id)
    .bind(kind)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Store (or replace) a branding image. `info` comes from `pdm_core::branding::sniff_logo`.
pub async fn put_branding_asset(
    pool: &PgPool,
    org_id: Uuid,
    kind: &str,
    info: &pdm_core::branding::LogoInfo,
    bytes: &[u8],
    sha256: &str,
    updated_by: Option<Uuid>,
) -> Result<pdm_core::branding::BrandingAssetMeta, PdmError> {
    let width = i32::try_from(info.width).map_err(|e| PdmError::Validation(e.to_string()))?;
    let height = i32::try_from(info.height).map_err(|e| PdmError::Validation(e.to_string()))?;
    sqlx::query_as(
        "INSERT INTO org_branding_assets (org_id, kind, mime, bytes, sha256, width, height, updated_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (org_id, kind) DO UPDATE SET
             mime = EXCLUDED.mime, bytes = EXCLUDED.bytes, sha256 = EXCLUDED.sha256,
             width = EXCLUDED.width, height = EXCLUDED.height,
             updated_at = now(), updated_by = EXCLUDED.updated_by
         RETURNING mime, sha256, width, height, octet_length(bytes) AS size_bytes, updated_at",
    )
    .bind(org_id)
    .bind(kind)
    .bind(info.mime)
    .bind(bytes)
    .bind(sha256)
    .bind(width)
    .bind(height)
    .bind(updated_by)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Delete a branding image; `true` when there was one.
pub async fn delete_branding_asset(
    pool: &PgPool,
    org_id: Uuid,
    kind: &str,
) -> Result<bool, PdmError> {
    let done = sqlx::query("DELETE FROM org_branding_assets WHERE org_id = $1 AND kind = $2")
        .bind(org_id)
        .bind(kind)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// The organization whose branding the sign-in page shows, before anyone has signed in:
/// - `name` given (the server's `PDM_SIGNIN_ORG`): the organization with that name, or none;
/// - otherwise the only organization, when the server hosts exactly one;
/// - otherwise none, so one tenant's name and logo are never shown to another's users.
pub async fn signin_org(pool: &PgPool, name: Option<&str>) -> Result<Option<Uuid>, PdmError> {
    if let Some(name) = name {
        return sqlx::query_scalar("SELECT id FROM organizations WHERE name = $1")
            .bind(name)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db);
    }
    let ids: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM organizations ORDER BY created_at LIMIT 2")
            .fetch_all(pool)
            .await
            .map_err(PdmError::Db)?;
    Ok(match ids.as_slice() {
        [only] => Some(*only),
        _ => None,
    })
}

/// The org's Dutchman settings: conversion options from `organizations.settings`, and the
/// release channel, which is server-wide (`host_settings`, `latest` until a host admin
/// picks one). Absent or malformed values fall back to the defaults.
pub async fn get_dutchman_settings(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<pdm_core::DutchmanSettings, PdmError> {
    let v: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT settings->'dutchman' FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?
            .flatten();
    let default = pdm_core::DutchmanSettings::default();
    let channel = host_dutchman_channel(pool)
        .await?
        .unwrap_or_else(|| default.channel.clone());
    let parsed = v
        .as_ref()
        .and_then(|v| serde_json::from_value::<pdm_core::DutchmanSettings>(v.clone()).ok())
        .map(|s| pdm_core::DutchmanSettings {
            channel: channel.clone(),
            ..s
        });
    let settings = match parsed {
        Some(s) if s.validate().is_ok() => s,
        _ => pdm_core::DutchmanSettings { channel, ..default },
    };
    Ok(settings)
}

/// The org's saved laser-nest create-panel defaults, if any.
pub async fn get_org_nest_defaults(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Option<pdm_core::NestDefaults>, PdmError> {
    let v: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT settings->'nest_defaults' FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?
            .flatten();
    match v {
        Some(v) => Ok(serde_json::from_value(v).ok()),
        None => Ok(None),
    }
}

/// Store the org's laser-nest defaults (replaces the whole object).
pub async fn set_org_nest_defaults(
    pool: &PgPool,
    org_id: Uuid,
    defaults: &pdm_core::NestDefaults,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{nest_defaults}', to_jsonb($1::jsonb), true) WHERE id = $2",
    )
    .bind(serde_json::to_value(defaults).map_err(|e| PdmError::Validation(e.to_string()))?)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Store the org's Dutchman settings (validated; replaces the whole object).
pub async fn set_dutchman_settings(
    pool: &PgPool,
    org_id: Uuid,
    settings: &pdm_core::DutchmanSettings,
) -> Result<(), PdmError> {
    settings.validate()?;
    let json = serde_json::to_value(settings).map_err(|e| PdmError::Internal(e.to_string()))?;
    sqlx::query("UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{dutchman}', $1, true) WHERE id = $2")
        .bind(json)
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

pub async fn get_mail_settings(pool: &PgPool, org_id: Uuid) -> Result<serde_json::Value, PdmError> {
    let v: Option<serde_json::Value> = sqlx::query_scalar::<_, Option<serde_json::Value>>(
        "SELECT settings->'mail' FROM organizations WHERE id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?
    .flatten();
    Ok(v.unwrap_or_else(|| serde_json::json!({})))
}

/// The mail settings of every org that has them, with the org id (read only).
pub async fn all_mail_settings(pool: &PgPool) -> Result<Vec<(Uuid, serde_json::Value)>, PdmError> {
    sqlx::query_as::<_, (Uuid, serde_json::Value)>(
        "SELECT id, settings->'mail' FROM organizations WHERE settings->'mail' IS NOT NULL",
    )
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The orgs whose mail settings hold a plain `password` or `jmap_token`. Their rows stay locked
/// until `tx` ends.
pub async fn mail_settings_with_plain_secrets(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<Vec<(Uuid, serde_json::Value)>, PdmError> {
    sqlx::query_as::<_, (Uuid, serde_json::Value)>(
        "SELECT id, settings->'mail' FROM organizations \
         WHERE (settings->'mail') ? 'password' OR (settings->'mail') ? 'jmap_token' \
         FOR UPDATE",
    )
    .fetch_all(&mut **tx)
    .await
    .map_err(PdmError::Db)
}

/// Replaces an org's mail settings inside `tx` (see `mail_settings_with_plain_secrets`).
pub async fn set_mail_settings_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: Uuid,
    mail: &serde_json::Value,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{mail}', $1, true) WHERE id = $2",
    )
    .bind(mail)
    .bind(org_id)
    .execute(&mut **tx)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

pub async fn get_onshape_settings(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<serde_json::Value, PdmError> {
    let v: Option<serde_json::Value> = sqlx::query_scalar::<_, Option<serde_json::Value>>(
        "SELECT settings->'onshape' FROM organizations WHERE id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?
    .flatten();
    Ok(v.unwrap_or_else(|| serde_json::json!({})))
}

pub async fn set_onshape_settings(
    pool: &PgPool,
    org_id: Uuid,
    value: &serde_json::Value,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{onshape}', $1, true) WHERE id = $2",
    )
    .bind(value)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

pub async fn set_mail_settings(
    pool: &PgPool,
    org_id: Uuid,
    mail: &serde_json::Value,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{mail}', $1, true) WHERE id = $2",
    )
    .bind(mail)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Set the server-wide preview renderer policy (callers check for a host admin).
pub async fn set_gpu_policy(pool: &PgPool, policy: &str) -> Result<String, PdmError> {
    let policy = parse_gpu_policy(policy)?;
    set_host_setting_str(pool, HOST_GPU_POLICY, policy).await?;
    Ok(policy.to_string())
}

/// How many background tasks may run at once (1–64). `None` means the worker's
/// `PDM_WORKER_CONCURRENCY` env value is still in charge.
pub fn parse_worker_max_tasks(n: i32) -> Result<i32, PdmError> {
    if (1..=64).contains(&n) {
        Ok(n)
    } else {
        Err(PdmError::BadRequest(
            "max_tasks must be a whole number from 1 to 64".into(),
        ))
    }
}

/// CPU cores one task may use. `0` means no limit (every core).
pub fn parse_worker_cpu_cores(n: i32) -> Result<i32, PdmError> {
    if (0..=256).contains(&n) {
        Ok(n)
    } else {
        Err(PdmError::BadRequest(
            "cpu_cores must be a whole number from 0 to 256 (0 uses every core)".into(),
        ))
    }
}

/// Server-wide cap on background work. Unset fields stay `None` so the worker
/// keeps its env default until a host admin saves the setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerLimits {
    pub max_tasks: Option<i32>,
    pub cpu_cores: Option<i32>,
}

pub async fn get_worker_limits(pool: &PgPool) -> Result<WorkerLimits, PdmError> {
    let max_tasks = get_host_setting_str(pool, HOST_WORKER_MAX_TASKS)
        .await?
        .and_then(|s| s.parse().ok())
        .and_then(|n| parse_worker_max_tasks(n).ok());
    let cpu_cores = get_host_setting_str(pool, HOST_WORKER_CPU_CORES)
        .await?
        .and_then(|s| s.parse().ok())
        .and_then(|n| parse_worker_cpu_cores(n).ok());
    Ok(WorkerLimits {
        max_tasks,
        cpu_cores,
    })
}

/// Store both limits (callers check for a host admin). The worker reads them
/// on its next poll, so a save applies without a restart.
pub async fn set_worker_limits(
    pool: &PgPool,
    max_tasks: i32,
    cpu_cores: i32,
) -> Result<WorkerLimits, PdmError> {
    let max_tasks = parse_worker_max_tasks(max_tasks)?;
    let cpu_cores = parse_worker_cpu_cores(cpu_cores)?;
    set_host_setting_str(pool, HOST_WORKER_MAX_TASKS, &max_tasks.to_string()).await?;
    set_host_setting_str(pool, HOST_WORKER_CPU_CORES, &cpu_cores.to_string()).await?;
    Ok(WorkerLimits {
        max_tasks: Some(max_tasks),
        cpu_cores: Some(cpu_cores),
    })
}

// ── Worker registry (issue #135: remote servers / containers) ────────────

/// A worker process registered in the `workers` table: the machine it runs
/// on, the job kinds it claims (empty = every server job kind), its build and
/// when it last beat. A worker on another server or container shows up here
/// like any other, so the System panel can tell what runs where.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct WorkerInfo {
    pub name: String,
    pub kinds: Vec<String>,
    pub build: String,
    pub host: String,
    pub last_seen: chrono::DateTime<chrono::Utc>,
    pub registered_at: chrono::DateTime<chrono::Utc>,
}

/// Heartbeat: register this worker or refresh its row. `kinds` empty means the
/// worker claims every server job kind (what a worker without a kind filter
/// does). The row keeps the registration time, so a restart does not lose it.
/// Every beat also prunes the rows a worker has not beaten for 30 days, so
/// the registry stays small without a write in the read path (`GET
/// /system-info` only reads).
pub async fn upsert_worker(
    pool: &PgPool,
    name: &str,
    kinds: &[String],
    build: &str,
    host: &str,
) -> Result<(), PdmError> {
    sqlx::query("DELETE FROM workers WHERE last_seen < now() - interval '30 days'")
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    sqlx::query(
        "INSERT INTO workers (name, kinds, build, host, last_seen)
         VALUES ($1, $2, $3, $4, now())
         ON CONFLICT (name) DO UPDATE
            SET kinds = EXCLUDED.kinds, build = EXCLUDED.build,
                host = EXCLUDED.host, last_seen = now()",
    )
    .bind(name)
    .bind(kinds)
    .bind(build)
    .bind(host)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Every registered worker, most recent heartbeat first. A stale worker keeps
/// its row until a heartbeat prunes it (30 days), so the panel can show it as
/// offline with its last beat.
pub async fn list_workers(pool: &PgPool) -> Result<Vec<WorkerInfo>, PdmError> {
    sqlx::query_as::<_, WorkerInfo>(
        "SELECT name, kinds, build, host, last_seen, registered_at
         FROM workers ORDER BY last_seen DESC, name",
    )
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The running jobs per worker, keyed by the name the claim stored in
/// `jobs.locked_by`. Workers registered before a job was claimed keep an
/// absent count until they claim one.
pub async fn running_job_counts(pool: &PgPool) -> Result<std::collections::HashMap<String, i64>, PdmError> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT locked_by, count(*)::bigint FROM jobs
         WHERE status = 'running' AND runner = 'server' AND locked_by <> ''
         GROUP BY locked_by",
    )
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(rows.into_iter().collect())
}

// ── Server-wide settings (host_settings) ────────────────────────────────

const HOST_GPU_POLICY: &str = "gpu_policy";
const HOST_WORKER_MAX_TASKS: &str = "worker_max_tasks";
const HOST_WORKER_CPU_CORES: &str = "worker_cpu_cores";

async fn get_host_setting_str(pool: &PgPool, key: &str) -> Result<Option<String>, PdmError> {
    let v: Option<Option<String>> =
        sqlx::query_scalar("SELECT value #>> '{}' FROM host_settings WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    Ok(v.flatten())
}

async fn set_host_setting_str(pool: &PgPool, key: &str, value: &str) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO host_settings (key, value) VALUES ($1, to_jsonb($2::text))
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

const HOST_PDM_UPDATE_REPO: &str = "pdm_update_repo";

pub async fn host_pdm_update_repo(pool: &PgPool) -> Result<Option<String>, PdmError> {
    Ok(get_host_setting_str(pool, HOST_PDM_UPDATE_REPO)
        .await?
        .filter(|repo| !repo.is_empty()))
}

pub async fn set_host_pdm_update_repo(pool: &PgPool, repo: Option<&str>) -> Result<(), PdmError> {
    set_host_setting_str(pool, HOST_PDM_UPDATE_REPO, repo.unwrap_or_default()).await
}

/// The server-wide Dutchman release channel (`None` until a host admin picks
/// one). Every conversion uses the one installed binary, so the channel is not
/// per organization. The channel lives in the Dutchman tool's settings record
/// (`tool.dutchman`); a value that does not validate (only possible through a
/// manual edit) reads as unset.
pub async fn host_dutchman_channel(pool: &PgPool) -> Result<Option<String>, PdmError> {
    let setting = host_tool_setting(pool, ToolKey::Dutchman).await?;
    Ok(Some(setting.version).filter(|c| {
        pdm_core::DutchmanSettings {
            channel: c.clone(),
            ..Default::default()
        }
        .validate()
        .is_ok()
    }))
}

/// Set the server-wide Dutchman release channel (validated; callers check for
/// a host admin). It is the `version` of the Dutchman tool's settings record.
pub async fn set_host_dutchman_channel(pool: &PgPool, channel: &str) -> Result<(), PdmError> {
    let channel = channel.trim();
    pdm_core::DutchmanSettings {
        channel: channel.to_string(),
        ..Default::default()
    }
    .validate()?;
    let mut setting = host_tool_setting(pool, ToolKey::Dutchman).await?;
    setting.version = channel.to_string();
    set_host_tool_setting(pool, ToolKey::Dutchman, &setting).await
}

// ── Server-wide auto-update switches (host_settings) ────────────────────

/// A product whose runtime auto-update a host admin can switch on or off from
/// the System panel. The env vars (`PDM_CLI_UPDATE`, `PDM_WEB_UPDATE`,
/// `PDM_DUTCHMAN_UPDATE`, `PDM_CRAFT_UPDATE`) remain the deployment-level
/// override: where one forces the update off, the saved switch cannot turn it
/// back on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoUpdateTarget {
    CadCli,
    SolidcraftWeb,
    Dutchman,
    Craft,
}

impl AutoUpdateTarget {
    fn key(self) -> &'static str {
        match self {
            AutoUpdateTarget::CadCli => "auto_update_cad_cli",
            AutoUpdateTarget::SolidcraftWeb => "auto_update_solidcraft_web",
            AutoUpdateTarget::Dutchman => "auto_update_dutchman",
            AutoUpdateTarget::Craft => "auto_update_craft",
        }
    }
}

async fn get_host_setting_bool(pool: &PgPool, key: &str) -> Result<Option<bool>, PdmError> {
    let v: Option<bool> =
        sqlx::query_scalar("SELECT value = 'true'::jsonb FROM host_settings WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    Ok(v)
}

async fn set_host_setting_bool(pool: &PgPool, key: &str, value: bool) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO host_settings (key, value) VALUES ($1, to_jsonb($2::bool))
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// The saved auto-update switch for a product: `true` until a host admin turns
/// it off (a missing row reads as enabled).
pub async fn host_auto_update_enabled(
    pool: &PgPool,
    target: AutoUpdateTarget,
) -> Result<bool, PdmError> {
    Ok(get_host_setting_bool(pool, target.key())
        .await?
        .unwrap_or(true))
}

/// Set the saved auto-update switch (callers check for a host admin).
pub async fn set_host_auto_update(
    pool: &PgPool,
    target: AutoUpdateTarget,
    enabled: bool,
) -> Result<(), PdmError> {
    set_host_setting_bool(pool, target.key(), enabled).await
}

// ── Server-wide per-tool install settings (host_settings) ────────────────

/// A bundled tool whose install a host admin configures server-wide from
/// Settings › System: where its releases come from and which version to track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKey {
    CadCli,
    SolidcraftWeb,
    Dutchman,
    Pdfcraft,
    Cadcraft,
}

impl ToolKey {
    /// Every configurable tool, in the order the System panel shows them.
    pub const ALL: [ToolKey; 5] = [
        ToolKey::CadCli,
        ToolKey::SolidcraftWeb,
        ToolKey::Dutchman,
        ToolKey::Pdfcraft,
        ToolKey::Cadcraft,
    ];

    /// The `host_settings` key of the tool's record.
    pub fn key(self) -> &'static str {
        match self {
            ToolKey::CadCli => "tool.cad_cli",
            ToolKey::SolidcraftWeb => "tool.solidcraft_web",
            ToolKey::Dutchman => "tool.dutchman",
            ToolKey::Pdfcraft => "tool.pdfcraft",
            ToolKey::Cadcraft => "tool.cadcraft",
        }
    }

    /// The name the API routes and the panel use ("cad-cli", "solidcraft-web", …).
    pub fn api_name(self) -> &'static str {
        match self {
            ToolKey::CadCli => "cad-cli",
            ToolKey::SolidcraftWeb => "solidcraft-web",
            ToolKey::Dutchman => "dutchman",
            ToolKey::Pdfcraft => "pdfcraft",
            ToolKey::Cadcraft => "cadcraft",
        }
    }

    /// Parse an API tool name; `None` for anything else.
    pub fn parse(name: &str) -> Option<ToolKey> {
        match name {
            "cad-cli" => Some(ToolKey::CadCli),
            "solidcraft-web" => Some(ToolKey::SolidcraftWeb),
            "dutchman" => Some(ToolKey::Dutchman),
            "pdfcraft" => Some(ToolKey::Pdfcraft),
            "cadcraft" => Some(ToolKey::Cadcraft),
            _ => None,
        }
    }

    /// The upstream GitHub `owner/repo` that publishes the tool. A record
    /// without a repo tracks the upstream.
    pub fn default_repo(self) -> &'static str {
        match self {
            ToolKey::CadCli | ToolKey::SolidcraftWeb => "tangency-labs/solidcraft",
            ToolKey::Dutchman => "dutchman-cad/dutchman",
            ToolKey::Pdfcraft => "storytold/pdfcraft",
            ToolKey::Cadcraft => "storytold/cadcraft",
        }
    }
}

/// One bundled tool's server-wide install settings, stored in `host_settings`
/// under [`ToolKey::key`]. With no record the values are what the server did
/// before the settings existed: the upstream repo, `latest`, enabled. A record
/// that misses fields reads them as the defaults (a hand-edited row cannot
/// lose the Install switch).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ToolSetting {
    /// Install on/off. Off means the server never downloads or updates the
    /// tool; the installed files stay until a host admin removes them.
    pub enabled: bool,
    /// The GitHub `owner/repo` its releases come from.
    pub repo: String,
    /// `latest`, `nightly` where the repo publishes one, or a pinned release tag.
    pub version: String,
}

impl Default for ToolSetting {
    fn default() -> Self {
        Self {
            enabled: true,
            repo: String::new(),
            version: "latest".to_string(),
        }
    }
}

impl ToolSetting {
    /// The settings a tool has with no record: upstream repo, `latest`, on.
    pub fn for_tool(tool: ToolKey) -> Self {
        Self {
            enabled: true,
            repo: tool.default_repo().to_string(),
            version: "latest".to_string(),
        }
    }
}

/// Whether `s` is a GitHub `owner/repo`: two segments of letters, digits, `.`,
/// `_` or `-`, each 1–100 characters and none of them `..`. No URL, no `..`,
/// nothing else (the repo field of a [`ToolSetting`]).
pub fn valid_tool_repo(s: &str) -> bool {
    let s = s.trim();
    let mut parts = s.split('/');
    let (Some(owner), Some(repo), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let seg_ok = |seg: &str| {
        !seg.is_empty()
            && seg.len() <= 100
            && seg != ".."
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-')
    };
    seg_ok(owner) && seg_ok(repo)
}

/// Whether a version spec is acceptable: `latest`, `nightly` or a release tag
/// — non-empty, no whitespace or control characters, at most 200 characters.
pub fn valid_tool_version(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && s.len() <= 200 && s.bytes().all(|b| !b.is_ascii_whitespace() && !b.is_ascii_control())
}

/// The server-wide install settings of one tool (defaults when no record
/// exists yet; a record that does not parse reads as the defaults too).
pub async fn host_tool_setting(pool: &PgPool, tool: ToolKey) -> Result<ToolSetting, PdmError> {
    let value: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT value FROM host_settings WHERE key = $1")
            .bind(tool.key())
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    Ok(match value {
        Some(value) => {
            let mut setting: ToolSetting = serde_json::from_value(value).unwrap_or_default();
            if setting.repo.trim().is_empty() {
                setting.repo = tool.default_repo().to_string();
            }
            setting.repo = setting.repo.trim().to_string();
            setting.version = setting.version.trim().to_string();
            if !valid_tool_version(&setting.version) {
                setting.version = "latest".to_string();
            }
            setting
        }
        None => ToolSetting::for_tool(tool),
    })
}

/// Set the server-wide install settings of one tool (validated; callers check
/// for a host admin).
pub async fn set_host_tool_setting(
    pool: &PgPool,
    tool: ToolKey,
    setting: &ToolSetting,
) -> Result<(), PdmError> {
    if !valid_tool_repo(&setting.repo) {
        return Err(PdmError::Validation(format!(
            "repository {:?} is not an owner/repo",
            setting.repo
        )));
    }
    if !valid_tool_version(&setting.version) {
        return Err(PdmError::Validation(format!(
            "version {:?} is not a release tag, latest or nightly",
            setting.version
        )));
    }
    let value = serde_json::to_value(setting)
        .map_err(|e| PdmError::Db(sqlx::Error::Decode(Box::new(e))))?;
    sqlx::query(
        "INSERT INTO host_settings (key, value) VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = now()",
    )
    .bind(tool.key())
    .bind(value)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Apply the image's tool exclusions once per database: tools the image was
/// built without start off. The image records them in `PDM_IMAGE_EXCLUDED_TOOLS`
/// (a comma-separated list of API names) or in `/etc/pdm/excluded-tools` (one
/// name per line, written by the install scripts when a `WITH_*` build arg
/// left the tool out). A host admin can turn one back on later — it then
/// downloads at runtime — and the flag makes the exclusion apply once, so a
/// later re-enable survives restarts and image rebuilds.
pub async fn apply_image_tool_exclusions(pool: &PgPool) -> Result<(), PdmError> {
    let mut excluded: Vec<String> = std::env::var("PDM_IMAGE_EXCLUDED_TOOLS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if let Ok(text) = std::fs::read_to_string("/etc/pdm/excluded-tools") {
        excluded.extend(
            text.lines()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        );
    }
    if excluded.is_empty() {
        return Ok(());
    }
    let applied: Option<bool> =
        sqlx::query_scalar("SELECT value = 'true'::jsonb FROM host_settings WHERE key = $1")
            .bind("image_tool_exclusions_applied")
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    if applied == Some(true) {
        return Ok(());
    }
    for name in excluded {
        if let Some(tool) = ToolKey::parse(&name) {
            let mut setting = host_tool_setting(pool, tool).await?;
            setting.enabled = false;
            set_host_tool_setting(pool, tool, &setting).await?;
            tracing::info!(tool = tool.api_name(), "the image was built without this tool: it starts off");
        } else {
            tracing::debug!(name, "the image excludes an unknown tool");
        }
    }
    set_host_setting_bool(pool, "image_tool_exclusions_applied", true).await
}

/// Set a boolean flag in the org's `settings` JSONB. It is stored as a JSON boolean, which
/// [`org_setting_bool`] reads back as the same value.
pub async fn set_org_setting_bool(
    pool: &PgPool,
    org_id: Uuid,
    key: &str,
    value: bool,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), ARRAY[$1::text], to_jsonb($2::bool), true) WHERE id = $3",
    )
    .bind(key)
    .bind(value)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Read a boolean flag from the org's `settings` JSONB (missing → false).
pub async fn org_setting_bool(pool: &PgPool, org_id: Uuid, key: &str) -> Result<bool, PdmError> {
    // The org row always exists; the flag itself may be missing (NULL → false).
    let v: Option<bool> = sqlx::query_scalar::<_, Option<bool>>(
        "SELECT (settings->>$1)::bool FROM organizations WHERE id = $2",
    )
    .bind(key)
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(v.unwrap_or(false))
}

/// Set a text value in the org's `settings` JSONB. It is stored as a JSON string, which
/// [`org_setting_text`] reads back as the same value.
pub async fn set_org_setting_text(
    pool: &PgPool,
    org_id: Uuid,
    key: &str,
    value: &str,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), ARRAY[$1::text], to_jsonb($2::text), true) WHERE id = $3",
    )
    .bind(key)
    .bind(value)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Read a text value from the org's `settings` JSONB. A missing value gives None.
pub async fn org_setting_text(
    pool: impl sqlx::PgExecutor<'_>,
    org_id: Uuid,
    key: &str,
) -> Result<Option<String>, PdmError> {
    // The org row always exists. The value itself may be missing, which gives None.
    let v: Option<String> = sqlx::query_scalar::<_, Option<String>>(
        "SELECT settings->>$1 FROM organizations WHERE id = $2",
    )
    .bind(key)
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(v)
}

/// The key in the organization's `settings` that holds the release BOM check: `warn` or `strict`.
/// Missing means `warn`.
pub const RELEASE_BOM_CHECK_KEY: &str = "release_bom_check";

/// The key in the organization's `settings` that holds the revision scheme.
pub const REVISION_SCHEME_KEY: &str = "revision_scheme";

/// The key in the organization's `settings` that turns on a `drawing.pdf` job for each release.
pub const RELEASE_DRAWING_PDF_KEY: &str = "release_drawing_pdf";

/// The key in the organization's `settings` that says purchased parts need no production release.
/// Missing means false.
pub const RELEASE_BOM_SKIP_PURCHASED_KEY: &str = "release_bom_skip_purchased";

/// The key in the organization's `settings` that holds the required properties of a production
/// release: an object with a rule for each design kind (`part`, `assembly`, `drawing`). Missing
/// means every rule is off. See `pdm_core::release_properties`.
pub const RELEASE_REQUIRED_PROPERTIES_KEY: &str = "release_required_properties";

/// The org's revision settings (`settings->'revision_scheme'`); unset reads as the default
/// (letters scheme, "P" preliminary prefix).
pub async fn get_revision_settings(
    pool: impl sqlx::PgExecutor<'_>,
    org_id: Uuid,
) -> Result<RevisionSettings, PdmError> {
    let v: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT settings->'revision_scheme' FROM organizations WHERE id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?
    .flatten();
    Ok(RevisionSettings::from_stored(v.as_ref()))
}

/// Store the org's revision settings (validated first; replaces the whole object). Returns what
/// was stored.
pub async fn set_revision_settings(
    pool: &PgPool,
    org_id: Uuid,
    settings: &RevisionSettings,
) -> Result<RevisionSettings, PdmError> {
    let mut settings = settings.clone();
    settings.validate()?;
    let json = settings.to_json();
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{revision_scheme}', $1, true) WHERE id = $2",
    )
    .bind(json)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(settings)
}

// ── Users ────────────────────────────────────────────────────────────────

pub async fn create_user(
    pool: &PgPool,
    org_id: Uuid,
    email: &str,
    display_name: &str,
    role: &str,
    password_hash: Option<&str>,
) -> Result<User, PdmError> {
    sqlx::query_as::<_, User>(
        "INSERT INTO users (org_id, email, display_name, role, password_hash)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash",
    )
    .bind(org_id)
    .bind(email)
    .bind(display_name)
    .bind(role)
    .bind(password_hash)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_user_by_email(
    pool: &PgPool,
    org_id: Uuid,
    email: &str,
) -> Result<Option<User>, PdmError> {
    sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
             FROM users WHERE org_id = $1 AND email = $2",
    )
    .bind(org_id)
    .bind(email)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_user_by_id(pool: &PgPool, id: Uuid) -> Result<Option<User>, PdmError> {
    sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
             FROM users WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Sets a password for a user who signs in with one. Returns false, and changes nothing, when the
/// user is on the company sign-in (`sign_in = 'sso'`) or does not exist. The caller turns false
/// into the `sso_account` refusal.
pub async fn set_user_password(
    pool: &PgPool,
    user_id: Uuid,
    password_hash: &str,
) -> Result<bool, PdmError> {
    let done = sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1 AND sign_in = 'password'")
        .bind(user_id)
        .bind(password_hash)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Delete a user's unused password links, so an older link can't set the password after a new one
/// was set. Returns how many were deleted.
pub async fn void_password_links(pool: &PgPool, user_id: Uuid) -> Result<u64, PdmError> {
    let done = sqlx::query("DELETE FROM password_links WHERE user_id = $1 AND used_at IS NULL")
        .bind(user_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected())
}

// ── One-time password links ─────────────────────────────────────────────

/// A password link made for a user. The token itself is never stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PasswordLink {
    pub id: Uuid,
    pub user_id: Uuid,
    pub org_id: Uuid,
    /// `invite` or `reset`.
    pub purpose: String,
    pub expires_at: DateTime<Utc>,
}

/// A usable link, with its user's email and whether the account is active.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PasswordLinkFound {
    pub user_id: Uuid,
    pub org_id: Uuid,
    pub purpose: String,
    pub expires_at: DateTime<Utc>,
    pub email: String,
    pub active: bool,
}

/// Store a new link for a user. The user's unused links are deleted first, so a new link replaces
/// the old ones.
pub async fn create_password_link(
    pool: &PgPool,
    user_id: Uuid,
    org_id: Uuid,
    purpose: &str,
    token_hash: &str,
    expires_at: DateTime<Utc>,
    created_by: Option<Uuid>,
) -> Result<PasswordLink, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // Lock the user row first, as `use_password_link` does, so both take the locks in one order.
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    sqlx::query("DELETE FROM password_links WHERE user_id = $1 AND used_at IS NULL")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let link = sqlx::query_as::<_, PasswordLink>(
        "INSERT INTO password_links (user_id, org_id, purpose, token_hash, expires_at, created_by)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, user_id, org_id, purpose, expires_at",
    )
    .bind(user_id)
    .bind(org_id)
    .bind(purpose)
    .bind(token_hash)
    .bind(expires_at)
    .bind(created_by)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(link)
}

/// The unused, unexpired link with this token hash.
pub async fn find_password_link(pool: &PgPool, token_hash: &str) -> Result<Option<PasswordLinkFound>, PdmError> {
    sqlx::query_as::<_, PasswordLinkFound>(
        "SELECT l.user_id, l.org_id, l.purpose, l.expires_at, u.email, u.active
           FROM password_links l JOIN users u ON u.id = l.user_id
          WHERE l.token_hash = $1 AND l.used_at IS NULL AND l.expires_at > now()",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The outcome of [`use_password_link`].
pub enum PasswordLinkUse {
    /// The link was used and the password is set. `web_sessions_ended` counts the web sign-ins
    /// the new password ended.
    Done {
        link: PasswordLink,
        web_sessions_ended: u64,
    },
    /// The link can't be used: unknown, used, expired, or its account is inactive.
    Unusable,
    /// The account is on the company sign-in. The link is marked used, and no password is set.
    SsoAccount,
}

/// The sign-in method (`'password'` or `'sso'`) of the account that a link belongs to. Unlike
/// [`find_password_link`] this ignores whether the link is used, expired or its account active,
/// so a link made before the move still answers with the company sign-in. `None` for no link.
pub async fn password_link_sign_in(pool: &PgPool, token_hash: &str) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar::<_, String>(
        "SELECT u.sign_in FROM password_links l JOIN users u ON u.id = l.user_id WHERE l.token_hash = $1",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Marks a link used without setting a password. Used for a link whose account is on the company
/// sign-in. Returns false when no link has this hash.
pub async fn void_password_link(pool: &PgPool, token_hash: &str) -> Result<bool, PdmError> {
    let done = sqlx::query("UPDATE password_links SET used_at = now() WHERE token_hash = $1 AND used_at IS NULL")
        .bind(token_hash)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Use a link. In one transaction: mark it used (only if it is unused, unexpired and its account
/// active), set the password, delete the user's other unused links and end the user's web
/// sign-ins. The password is set only when the account signs in with a password. On an account on
/// the company sign-in, the link is still marked used and nothing else changes. `Unusable` when the
/// link can't be used, so of two uses at once, one wins.
pub async fn use_password_link(
    pool: &PgPool,
    token_hash: &str,
    password_hash: &str,
) -> Result<PasswordLinkUse, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // Lock the user row before the link row, so every change to both takes them in one order.
    let owner = sqlx::query_scalar::<_, Uuid>("SELECT user_id FROM password_links WHERE token_hash = $1")
        .bind(token_hash)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let Some(owner) = owner else {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(PasswordLinkUse::Unusable);
    };
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM users WHERE id = $1 FOR UPDATE")
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let link = sqlx::query_as::<_, PasswordLink>(
        "UPDATE password_links l SET used_at = now()
           FROM users u
          WHERE l.token_hash = $1 AND l.used_at IS NULL AND l.expires_at > now()
            AND u.id = l.user_id AND u.active
         RETURNING l.id, l.user_id, l.org_id, l.purpose, l.expires_at",
    )
    .bind(token_hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some(link) = link else {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(PasswordLinkUse::Unusable);
    };
    let set = sqlx::query("UPDATE users SET password_hash = $2 WHERE id = $1 AND sign_in = 'password'")
        .bind(link.user_id)
        .bind(password_hash)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    if set.rows_affected() == 0 {
        // The account is on the company sign-in (or was just moved). Keep the used mark, set
        // nothing else.
        tx.commit().await.map_err(PdmError::Db)?;
        return Ok(PasswordLinkUse::SsoAccount);
    }
    sqlx::query("DELETE FROM password_links WHERE user_id = $1 AND used_at IS NULL")
        .bind(link.user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let web_sessions_ended = sqlx::query("DELETE FROM api_tokens WHERE user_id = $1 AND kind = 'web'")
        .bind(link.user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .rows_affected();
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(PasswordLinkUse::Done {
        link,
        web_sessions_ended,
    })
}

/// Moves a staff account to the company sign-in, in one transaction: sets `sign_in = 'sso'`,
/// clears the password hash, marks the account's unused password links used, and deletes its web
/// sign-in tokens (kind `web`). Agent and API tokens (kind `api`) stay. `NotFound` when the user
/// does not exist. This is the unguarded move, used by `pdm-cli`.
pub async fn move_user_to_sso(pool: &PgPool, user_id: Uuid) -> Result<SsoMove, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let moved = move_user_to_sso_in(&mut tx, user_id).await?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(moved)
}

/// The refusal for the admin's own move (the web route).
pub const SELF_SSO_MESSAGE: &str = "You cannot move your own account to the company sign-in. Ask another admin.";
/// The refusal for a move that would leave no active admin (or host admin) on a password.
pub const LAST_PASSWORD_ADMIN_MESSAGE: &str = "Keep at least one admin with a password for emergencies.";

/// An active admin, read for the last-password-admin guard. `can_sign_in` is the one definition of
/// "can sign in with a password" in this guard: the account is active, `sign_in = 'password'`, and
/// a password hash is stored. An invited admin with no password set does not count.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AdminSignIn {
    pub id: Uuid,
    pub is_host_admin: bool,
    pub can_sign_in: bool,
}

/// A change to an admin account that can remove the last administrator who can sign in with a
/// password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminChange {
    /// The account moves to the company sign-in and loses its password.
    Move,
    /// The account is disabled.
    Disable,
    /// The account stops being an admin: a role change, or an outside account.
    Demote,
    /// Host admin is revoked. The account stays an admin.
    RevokeHost,
}

/// The refusal for a change to the admin account `target`, given the active admins of its
/// organization and the active host admins of the server (each lists `target` when it qualifies).
/// It refuses when the change removes the last admin who can sign in with a password from the
/// organization, or the last host admin who can sign in with a password from the server. Pure, so
/// tests can call it.
pub fn admin_change_refusal(
    org_admins: &[AdminSignIn],
    hosts: &[AdminSignIn],
    target: Uuid,
    change: AdminChange,
) -> Option<&'static str> {
    let others_can_sign_in = |rows: &[AdminSignIn]| rows.iter().any(|a| a.id != target && a.can_sign_in);
    // Every change but a host revoke takes the account out of the organization's admins.
    let org_loses = change != AdminChange::RevokeHost
        && org_admins.iter().any(|a| a.id == target && a.can_sign_in);
    // Every change takes the host status away from the account, too.
    let host_loses = hosts.iter().any(|a| a.id == target && a.can_sign_in);
    if (org_loses && !others_can_sign_in(org_admins)) || (host_loses && !others_can_sign_in(hosts)) {
        Some(LAST_PASSWORD_ADMIN_MESSAGE)
    } else {
        None
    }
}

/// Locks what the guard reads, in the one order every guarded change uses: the host-admin lock
/// (as `set_host_admin` takes it), then the admin rows of the organization, then the host admin
/// rows of the server. The caller locks the organization row first.
async fn lock_admin_capacity(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
) -> Result<(Vec<AdminSignIn>, Vec<AdminSignIn>), PdmError> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(HOST_ADMIN_LOCK)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let org_admins = sqlx::query_as::<_, AdminSignIn>(
        "SELECT id, is_host_admin, (sign_in = 'password' AND password_hash IS NOT NULL) AS can_sign_in
           FROM users WHERE org_id = $1 AND role = 'admin' AND active
          ORDER BY id FOR UPDATE",
    )
    .bind(org_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let hosts = sqlx::query_as::<_, AdminSignIn>(
        "SELECT id, is_host_admin, (sign_in = 'password' AND password_hash IS NOT NULL) AS can_sign_in
           FROM users WHERE is_host_admin AND active
          ORDER BY id FOR UPDATE",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    Ok((org_admins, hosts))
}

/// Locks the organization row. Account changes in one organization run one at a time (see
/// `update_user`), so this comes first in every guarded change.
async fn lock_organization(tx: &mut sqlx::PgConnection, org_id: Uuid) -> Result<(), PdmError> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM organizations WHERE id = $1 FOR UPDATE")
        .bind(org_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .ok_or_else(|| PdmError::NotFound(format!("organization {org_id}")))?;
    Ok(())
}

/// Like [`move_user_to_sso`], but refuses in the same transaction when the move would leave no
/// admin on a password. The org's active admin rows are locked first (one lock order), so two moves
/// at once cannot both pass the check.
pub async fn move_user_to_sso_guarded(pool: &PgPool, user_id: Uuid) -> Result<SsoMove, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let org_id: Uuid = sqlx::query_scalar("SELECT org_id FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .ok_or_else(|| PdmError::NotFound(format!("user {user_id}")))?;
    lock_organization(&mut tx, org_id).await?;
    let (org_admins, hosts) = lock_admin_capacity(&mut tx, org_id).await?;
    if let Some(message) = admin_change_refusal(&org_admins, &hosts, user_id, AdminChange::Move) {
        return Err(PdmError::Conflict(message.into()));
    }
    let moved = move_user_to_sso_in(&mut tx, user_id).await?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(moved)
}

/// Creates a web sign-in token only while the account still signs in the way the token says:
/// active, `sign_in` equal to `sign_in`, and, for a password, a password hash stored. The account
/// row is locked (`FOR SHARE`) in the same transaction as the insert, and a move to the company
/// sign-in takes the row lock too. So a move that commits first is seen here, and an insert that
/// commits first is seen by the move, which then ends it. `false` when nothing was inserted.
pub async fn create_web_session_token_if(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    token_hash: &str,
    sign_in: &str,
) -> Result<bool, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let still = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM users
          WHERE id = $1 AND org_id = $2 AND active AND sign_in = $3
            AND ($3 <> 'password' OR password_hash IS NOT NULL)
          FOR SHARE",
    )
    .bind(user_id)
    .bind(org_id)
    .bind(sign_in)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if still.is_none() {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO api_tokens (org_id, user_id, name, token_hash, scopes, kind)
         VALUES ($1, $2, 'web-login', $3, 'full', 'web')",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(token_hash)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(true)
}

/// The move itself, inside the caller's transaction: see [`move_user_to_sso`].
async fn move_user_to_sso_in(tx: &mut sqlx::PgConnection, user_id: Uuid) -> Result<SsoMove, PdmError> {
    // Lock the user row first, as `use_password_link` does, so both take locks in one order.
    let had_hash = sqlx::query_scalar::<_, bool>(
        "SELECT password_hash IS NOT NULL FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::NotFound(format!("user {user_id}")))?;
    // Runs on every call, also for an account already on the company sign-in, so a stale hash,
    // an open link or a web token left behind is always cleaned.
    sqlx::query("UPDATE users SET sign_in = 'sso', password_hash = NULL WHERE id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let links_used = sqlx::query("UPDATE password_links SET used_at = now() WHERE user_id = $1 AND used_at IS NULL")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .rows_affected();
    let sessions_ended = sqlx::query("DELETE FROM api_tokens WHERE user_id = $1 AND kind = 'web'")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .rows_affected();
    // The account's failed sign-ins and any wait or hold start again, as with a new password.
    let (org_id, email) = sqlx::query_as::<_, (Uuid, String)>("SELECT org_id, email FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let cleared = clear_sign_in_failures_in(tx, org_id, &email).await?;
    Ok(SsoMove {
        sessions_ended,
        changed: had_hash || links_used > 0 || sessions_ended > 0 || cleared,
    })
}

/// What [`move_user_to_sso`] cleared. `changed` is false when there was nothing to clear.
pub struct SsoMove {
    /// Web sign-in tokens deleted.
    pub sessions_ended: u64,
    /// The account had a password hash, a link was marked used, or a web token was deleted.
    pub changed: bool,
}

#[cfg(test)]
mod sso_move_tests {
    use super::*;

    fn row(id: u128, host: bool, can_sign_in: bool) -> AdminSignIn {
        AdminSignIn { id: Uuid::from_u128(id), is_host_admin: host, can_sign_in }
    }
    fn u(id: u128) -> Uuid {
        Uuid::from_u128(id)
    }

    #[test]
    fn the_last_admin_who_can_sign_in_cannot_move_to_the_company_sign_in() {
        let only = [row(1, true, true)];
        assert_eq!(admin_change_refusal(&only, &only, u(1), AdminChange::Move), Some(LAST_PASSWORD_ADMIN_MESSAGE));
        let two = [row(1, false, true), row(2, false, true)];
        assert_eq!(admin_change_refusal(&two, &[], u(1), AdminChange::Move), None, "another admin keeps a password");
    }

    #[test]
    fn an_invited_admin_with_no_password_does_not_count() {
        // Admin 2 is invited and has no password set, so admin 1 is still the last one who can sign in.
        let org = [row(1, false, true), row(2, false, false)];
        assert_eq!(admin_change_refusal(&org, &[], u(1), AdminChange::Demote), Some(LAST_PASSWORD_ADMIN_MESSAGE));
        assert_eq!(admin_change_refusal(&org, &[], u(1), AdminChange::Disable), Some(LAST_PASSWORD_ADMIN_MESSAGE));
    }

    #[test]
    fn the_last_host_admin_who_can_sign_in_cannot_be_revoked_or_moved() {
        // The host list holds active host admins only, so admin 3 is not in it.
        let hosts = [row(1, true, true), row(2, true, false)];
        assert_eq!(admin_change_refusal(&[], &hosts, u(1), AdminChange::RevokeHost), Some(LAST_PASSWORD_ADMIN_MESSAGE));
        let with_host = [row(1, true, true), row(2, true, true)];
        assert_eq!(admin_change_refusal(&[], &with_host, u(1), AdminChange::RevokeHost), None);
    }

    #[test]
    fn a_host_revoke_keeps_the_organization_admin() {
        // The target stays an org admin after a revoke, so the org check does not apply.
        let org = [row(1, true, true)];
        let hosts = [row(1, true, true), row(2, true, true)];
        assert_eq!(admin_change_refusal(&org, &hosts, u(1), AdminChange::RevokeHost), None);
    }

    #[test]
    fn a_host_admin_in_another_organization_counts_for_the_server() {
        // The server's host admins include one in another organization, so this one may move.
        let org_a = [row(1, true, true), row(2, false, true)];
        let hosts = [row(1, true, true), row(9, true, true)];
        assert_eq!(admin_change_refusal(&org_a, &hosts, u(1), AdminChange::Move), None);
    }

    #[test]
    fn an_account_that_is_not_a_password_admin_changes_freely() {
        let rows = [row(1, true, true), row(4, false, true)];
        assert_eq!(admin_change_refusal(&rows, &rows, u(4), AdminChange::Move), None, "not an admin");
        assert_eq!(admin_change_refusal(&rows, &rows, u(9), AdminChange::Disable), None, "not an active admin");
        let sso = [row(1, true, false)];
        assert_eq!(admin_change_refusal(&sso, &sso, u(1), AdminChange::Move), None, "already on the company sign-in");
    }
}

/// An account found by email at sign-in, with its sign-in method in the same row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LoginCandidate {
    #[sqlx(flatten)]
    pub user: User,
    /// `'password'` or `'sso'`.
    pub sign_in: String,
}

/// [`get_users_by_email`] with each account's sign-in method, in one query (sign-in only).
pub async fn get_login_candidates(pool: &PgPool, email: &str) -> Result<Vec<LoginCandidate>, PdmError> {
    sqlx::query_as::<_, LoginCandidate>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash, sign_in
             FROM users WHERE email = $1",
    )
    .bind(email)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// True when an admin's change turns a user off (leaver sync): the request asks for `active: false`,
/// or the user was active and is now off.
pub fn admin_turns_off(requested_active: Option<bool>, was_active: bool, active: bool) -> bool {
    requested_active == Some(false) || (was_active && !active)
}

#[cfg(test)]
mod admin_off_tests {
    use super::admin_turns_off;

    #[test]
    fn an_explicit_off_counts_even_when_the_user_is_already_off() {
        assert!(admin_turns_off(Some(false), false, false));
        assert!(admin_turns_off(Some(false), true, false));
    }

    #[test]
    fn an_on_or_no_request_does_not_count_as_off() {
        assert!(!admin_turns_off(Some(true), false, true));
        assert!(!admin_turns_off(None, false, false));
        assert!(!admin_turns_off(None, true, true));
        assert!(admin_turns_off(None, true, false));
    }
}

pub async fn update_user(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    display_name: &str,
    role: &str,
    active: bool,
    guard_password_admins: bool,
) -> Result<User, PdmError> {
    update_user_requested(pool, org_id, user_id, display_name, role, active, guard_password_admins, None).await
}

/// [`update_user`], with the active flag the request named (`requested_active`, None when it named
/// none). An admin's turn-off sets `disabled_by = 'admin'` even when SCIM already turned the user
/// off, so a later SCIM `active: true` cannot undo it. A turn-on clears the flag.
#[allow(clippy::too_many_arguments)]
pub async fn update_user_requested(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    display_name: &str,
    role: &str,
    active: bool,
    guard_password_admins: bool,
    requested_active: Option<bool>,
) -> Result<User, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // Serialize account changes within an org so concurrent requests cannot
    // disable/demote its last two administrators at the same time.
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM organizations WHERE id = $1 FOR UPDATE")
        .bind(org_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .ok_or_else(|| PdmError::NotFound(format!("organization {org_id}")))?;
    // With company sign-in on, the admins who can sign in with a password are read under the locks
    // first (see `lock_admin_capacity`), before the target row.
    let capacity = if guard_password_admins {
        Some(lock_admin_capacity(&mut tx, org_id).await?)
    } else {
        None
    };
    let target = sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
         FROM users WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(user_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::NotFound(format!("user {user_id}")))?;
    // A host admin stays an active admin until host admin is revoked, so the count of host
    // admins only changes through grant and revoke (which never remove the last one).
    if target.is_host_admin && (!active || role != "admin") {
        return Err(PdmError::Conflict(
            "this user is a host admin: revoke host admin before disabling or demoting them".into(),
        ));
    }
    if target.active && target.role == "admin" && (!active || role != "admin") {
        let other_admin = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM users
             WHERE org_id = $1 AND id <> $2 AND active AND role = 'admin')",
        )
        .bind(org_id)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        if !other_admin {
            return Err(PdmError::Conflict(
                "cannot disable or demote the last active administrator".into(),
            ));
        }
    }
    if let Some((org_admins, hosts)) = &capacity
        && target.active
        && target.role == "admin"
        && (!active || role != "admin")
    {
        let change = if !active { AdminChange::Disable } else { AdminChange::Demote };
        if let Some(message) = admin_change_refusal(org_admins, hosts, user_id, change) {
            return Err(PdmError::Conflict(message.into()));
        }
    }
    // A turn-off by an admin sets `disabled_by = 'admin'`, and a turn-on clears it. Both happen in
    // this statement.
    let turned_off = admin_turns_off(requested_active, target.active, active);
    let user = sqlx::query_as::<_, User>(
        "UPDATE users SET display_name = $2, role = $3, active = $4,
                disabled_by = CASE WHEN $4 THEN NULL WHEN $6 THEN 'admin' ELSE disabled_by END
          WHERE id = $1 AND org_id = $5
         RETURNING id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash",
    )
    .bind(user_id)
    .bind(display_name)
    .bind(role)
    .bind(active)
    .bind(org_id)
    .bind(turned_off)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(user)
}

/// All users in an organization, for the workspace UI (member lists, name
/// resolution, administration).
pub async fn list_users(pool: &PgPool, org_id: Uuid) -> Result<Vec<User>, PdmError> {
    sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
             FROM users WHERE org_id = $1 ORDER BY created_at",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// All users with this email across every organization (email is only unique per org).
pub async fn get_users_by_email(pool: &PgPool, email: &str) -> Result<Vec<User>, PdmError> {
    sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
             FROM users WHERE email = $1",
    )
    .bind(email)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Host admins ──────────────────────────────────────────────────────────

/// Serializes every change to the set of host admins across the server (they can sit in
/// different organizations, so the per-org row lock in `update_user` does not cover them).
const HOST_ADMIN_LOCK: i64 = 0x6864_6d6e; // "hdmn"

/// Grant (`true`) or revoke (`false`) host admin. Only an active admin can be granted it,
/// and the last active host admin cannot be revoked. Returns the user and whether the flag
/// changed (`false`: it already had that value).
pub async fn set_host_admin(
    pool: &PgPool,
    user_id: Uuid,
    grant: bool,
    guard_password_admins: bool,
) -> Result<(User, bool), PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(HOST_ADMIN_LOCK)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let target = sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
         FROM users WHERE id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::NotFound(format!("user {user_id}")))?;
    if target.is_host_admin == grant {
        return Ok((target, false));
    }
    if grant && !(target.active && target.role == "admin") {
        return Err(PdmError::Conflict(
            "only an active admin can be made a host admin".into(),
        ));
    }
    // An outside account is never a host admin. The row is locked above, so the kind cannot change
    // before the grant is written.
    if grant {
        let kind = sqlx::query_scalar::<_, String>("SELECT kind FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
        if kind != "staff" {
            return Err(PdmError::BadRequest(
                "an outside account can't be a host administrator".into(),
            ));
        }
    }
    // With company sign-in on, a revoke also refuses when it leaves no host admin who can sign in with
    // a password. The host lock is held already, so the read below sees every other change.
    if !grant && guard_password_admins {
        let (_, hosts) = lock_admin_capacity(&mut tx, target.org_id).await?;
        if let Some(message) = admin_change_refusal(&[], &hosts, user_id, AdminChange::RevokeHost) {
            return Err(PdmError::Conflict(message.into()));
        }
    }
    if !grant {
        let others: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM users WHERE is_host_admin AND active AND id <> $1)",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        if !others {
            return Err(PdmError::Conflict(
                "cannot revoke the last host admin: grant it to someone else first".into(),
            ));
        }
    }
    let user = sqlx::query_as::<_, User>(
        "UPDATE users SET is_host_admin = $2 WHERE id = $1
         RETURNING id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash",
    )
    .bind(user_id)
    .bind(grant)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok((user, true))
}

/// Make this user the first host admin when the server has none yet (`pdm-cli create-user
/// --role admin` on a new server). Returns whether it did.
pub async fn bootstrap_host_admin(pool: &PgPool, user_id: Uuid) -> Result<bool, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(HOST_ADMIN_LOCK)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let done = sqlx::query(
        "UPDATE users SET is_host_admin = true
         WHERE id = $1 AND active AND role = 'admin'
           AND NOT EXISTS (SELECT 1 FROM users WHERE is_host_admin AND active)",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .rows_affected()
        == 1;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(done)
}

/// Every host admin on the server with their organization's name, oldest first.
pub async fn list_host_admins(pool: &PgPool) -> Result<Vec<(User, String)>, PdmError> {
    let users = sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
         FROM users WHERE is_host_admin ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    let mut out = Vec::with_capacity(users.len());
    for u in users {
        let org = get_org_by_id(pool, u.org_id)
            .await?
            .map(|o| o.name)
            .unwrap_or_default();
        out.push((u, org));
    }
    Ok(out)
}

// ── API Tokens ───────────────────────────────────────────────────────────

/// Create an API token (`kind = 'api'`): never ends unless `expires_at` is set or it is deleted.
pub async fn create_token(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Option<Uuid>,
    name: &str,
    token_hash: &str,
    scopes: &str,
    expires_at: Option<DateTime<Utc>>,
) -> Result<ApiToken, PdmError> {
    sqlx::query_as::<_, ApiToken>(
        "INSERT INTO api_tokens (org_id, user_id, name, token_hash, scopes, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, org_id, user_id, name, scopes, expires_at, created_at",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(name)
    .bind(token_hash)
    .bind(scopes)
    .bind(expires_at)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Create a web sign-in token (`kind = 'web'`). Only these end on their own; see
/// [`session_expired`]. Every other token is made by [`create_token`] as `kind = 'api'`.
pub async fn create_session_token(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    token_hash: &str,
) -> Result<ApiToken, PdmError> {
    sqlx::query_as::<_, ApiToken>(
        "INSERT INTO api_tokens (org_id, user_id, name, token_hash, scopes, kind)
         VALUES ($1, $2, 'web-login', $3, 'full', 'web')
         RETURNING id, org_id, user_id, name, scopes, expires_at, created_at",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(token_hash)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Whether a token is a web sign-in that has ended, by going `idle_minutes` without a request
/// or by being older than `lifetime_minutes` (0 turns a limit off). Always `false` for an API
/// token. `None` when the token no longer exists (deleted since it was looked up).
pub async fn session_expired(
    pool: &PgPool,
    token_id: Uuid,
    idle_minutes: i32,
    lifetime_minutes: i32,
) -> Result<Option<bool>, PdmError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT kind = 'web'
                AND (($2::int > 0
                      AND COALESCE(last_used_at, created_at)
                          < now() - make_interval(mins => $2::int))
                  OR ($3::int > 0 AND created_at < now() - make_interval(mins => $3::int)))
           FROM api_tokens WHERE id = $1",
    )
    .bind(token_id)
    .bind(idle_minutes)
    .bind(lifetime_minutes)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_token_by_hash(
    pool: &PgPool,
    hash: &str,
) -> Result<Option<(ApiToken, Option<User>)>, PdmError> {
    let token: Option<ApiToken> = sqlx::query_as::<_, ApiToken>(
        "SELECT id, org_id, user_id, name, scopes, expires_at, created_at
         FROM api_tokens WHERE token_hash = $1",
    )
    .bind(hash)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;

    let Some(t) = token else { return Ok(None) };
    let user = if let Some(uid) = t.user_id {
        get_user_by_id(pool, uid).await?
    } else {
        None
    };
    Ok(Some((t, user)))
}

pub async fn delete_token(pool: &PgPool, id: Uuid) -> Result<(), PdmError> {
    sqlx::query("DELETE FROM api_tokens WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

pub async fn touch_token(pool: &PgPool, id: Uuid) -> Result<(), PdmError> {
    sqlx::query("UPDATE api_tokens SET last_used_at = now() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

// ── Device sign-in for desktop clients ─────────────────────────────────────

/// One of the caller's own tokens, for listing and revoking (no hash).
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct OwnToken {
    pub id: Uuid,
    pub name: String,
    /// `api` for an access token (a device sign-in makes one), `web` for a portal sign-in session.
    pub kind: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// The caller's tokens, oldest first. This includes the portal sign-in sessions the caller has
/// open (`kind` is `web`), so a user can also end a session on another computer.
/// Delete the account's web sign-ins (`kind = 'web'`), except the one `keep` names. API tokens and
/// device tokens stay. Returns how many were deleted.
pub async fn delete_web_sessions(pool: &PgPool, user_id: Uuid, keep: Option<Uuid>) -> Result<u64, PdmError> {
    let done = sqlx::query(
        "DELETE FROM api_tokens WHERE user_id = $1 AND kind = 'web' AND ($2::uuid IS NULL OR id <> $2)",
    )
    .bind(user_id)
    .bind(keep)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected())
}

pub async fn list_own_tokens(pool: &PgPool, user_id: Uuid) -> Result<Vec<OwnToken>, PdmError> {
    sqlx::query_as::<_, OwnToken>(
        "SELECT id, name, kind, created_at, last_used_at, expires_at FROM api_tokens
          WHERE user_id = $1 ORDER BY created_at",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Revoke one of the caller's own tokens. False when it is not theirs or does not exist.
pub async fn delete_own_token(pool: &PgPool, user_id: Uuid, token_id: Uuid) -> Result<bool, PdmError> {
    let r = sqlx::query("DELETE FROM api_tokens WHERE id = $1 AND user_id = $2")
        .bind(token_id)
        .bind(user_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(r.rows_affected() > 0)
}

// ── Service accounts ───────────────────────────────────────────────────────

/// An account for an outside system (an ERP, a CRM), not a person. Its tokens carry only the
/// integration scopes (see `pdm_api::scopes`); they cannot act as a user. One name per
/// organization.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ServiceAccount {
    pub id: Uuid,
    pub org_id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
    /// How many tokens the account holds.
    pub token_count: i64,
}

const SERVICE_ACCOUNT_COLS: &str = "sa.id, sa.org_id, sa.name, sa.created_at,
               (SELECT count(*) FROM api_tokens t WHERE t.service_account_id = sa.id) AS token_count";

/// Create a service account. `Conflict` when the organization already has one with this name.
pub async fn create_service_account(
    pool: &PgPool,
    org_id: Uuid,
    name: &str,
) -> Result<ServiceAccount, PdmError> {
    let sql = "WITH ins AS (INSERT INTO service_accounts (org_id, name) VALUES ($1, $2) RETURNING *)
         SELECT ins.id, ins.org_id, ins.name, ins.created_at,
                (SELECT count(*) FROM api_tokens t WHERE t.service_account_id = ins.id) AS token_count
           FROM ins";
    match sqlx::query_as::<_, ServiceAccount>(sql)
        .bind(org_id)
        .bind(name)
        .fetch_one(pool)
        .await
    {
        Ok(account) => Ok(account),
        Err(e) if is_unique_violation_of(&e, "service_accounts_org_id_name_key") => Err(PdmError::Conflict(
            "a service account with this name already exists".into(),
        )),
        Err(e) => Err(PdmError::Db(e)),
    }
}

/// The organization's service accounts, oldest first.
pub async fn list_service_accounts(pool: &PgPool, org_id: Uuid) -> Result<Vec<ServiceAccount>, PdmError> {
    let sql = format!(
        "SELECT {SERVICE_ACCOUNT_COLS} FROM service_accounts sa
          WHERE sa.org_id = $1 ORDER BY sa.created_at, sa.id"
    );
    sqlx::query_as::<_, ServiceAccount>(&sql)
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// The service account of the organization, or `None` when it does not exist or is another
/// organization's.
pub async fn get_service_account(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<ServiceAccount>, PdmError> {
    let sql = format!("SELECT {SERVICE_ACCOUNT_COLS} FROM service_accounts sa WHERE sa.org_id = $1 AND sa.id = $2");
    sqlx::query_as::<_, ServiceAccount>(&sql)
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Delete a service account and, with it, its tokens (the foreign key cascades). False when it
/// is not the organization's or does not exist.
pub async fn delete_service_account(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<bool, PdmError> {
    let r = sqlx::query("DELETE FROM service_accounts WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(r.rows_affected() > 0)
}

/// One of a service account's tokens, as its admin sees it: no hash, no token value.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ServiceToken {
    pub id: Uuid,
    pub name: String,
    pub scopes: String,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
}

/// Create a token of a service account: no user behind it, the given scopes. The caller makes
/// the token value, hashes it and shows the value once.
pub async fn create_service_token(
    pool: &PgPool,
    org_id: Uuid,
    service_account_id: Uuid,
    name: &str,
    token_hash: &str,
    scopes: &str,
    expires_at: Option<DateTime<Utc>>,
) -> Result<ServiceToken, PdmError> {
    sqlx::query_as::<_, ServiceToken>(
        "INSERT INTO api_tokens (org_id, user_id, service_account_id, name, token_hash, scopes,
                                 expires_at)
         VALUES ($1, NULL, $2, $3, $4, $5, $6)
         RETURNING id, name, scopes, created_at, last_used_at, expires_at",
    )
    .bind(org_id)
    .bind(service_account_id)
    .bind(name)
    .bind(token_hash)
    .bind(scopes)
    .bind(expires_at)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// A service account's tokens, oldest first.
pub async fn list_service_tokens(
    pool: &PgPool,
    org_id: Uuid,
    service_account_id: Uuid,
) -> Result<Vec<ServiceToken>, PdmError> {
    sqlx::query_as::<_, ServiceToken>(
        "SELECT id, name, scopes, created_at, last_used_at, expires_at FROM api_tokens
         WHERE org_id = $1 AND service_account_id = $2
         ORDER BY created_at, id",
    )
    .bind(org_id)
    .bind(service_account_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Revoke one of a service account's tokens. False when it is not the account's or does not
/// exist.
pub async fn delete_service_token(
    pool: &PgPool,
    org_id: Uuid,
    service_account_id: Uuid,
    token_id: Uuid,
) -> Result<bool, PdmError> {
    let r = sqlx::query(
        "DELETE FROM api_tokens WHERE id = $1 AND org_id = $2 AND service_account_id = $3",
    )
    .bind(token_id)
    .bind(org_id)
    .bind(service_account_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(r.rows_affected() > 0)
}

/// A device sign-in request that waits for approval, as the approving user sees it.
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct DeviceLogin {
    pub user_code: String,
    pub client: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Start a request. Expired requests are purged first. When `max_pending` requests are already
/// waiting, approved or refused but not yet collected, the new request is refused
/// (`too_many_pending`). A user-code clash is a unique violation. The caller retries with a new code.
pub async fn start_device_login(
    pool: &PgPool,
    device_code_hash: &str,
    user_code: &str,
    client: &str,
    lifetime_minutes: i64,
    max_pending: i64,
) -> Result<(), PdmError> {
    sqlx::query("DELETE FROM device_logins WHERE expires_at < now()")
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM device_logins WHERE collected_at IS NULL")
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)?;
    if pending >= max_pending {
        return Err(PdmError::conflict_because(
            "too_many_pending",
            "too many sign-in requests are waiting. Try again in a few minutes.",
        ));
    }
    sqlx::query(
        "INSERT INTO device_logins (device_code_hash, user_code, client, expires_at)
         VALUES ($1, $2, $3, now() + make_interval(mins => $4::int))",
    )
    .bind(device_code_hash)
    .bind(user_code)
    .bind(client)
    .bind(i32::try_from(lifetime_minutes).unwrap_or(10))
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// A request that still waits for a decision: not expired, approved, refused or collected.
pub async fn waiting_device_login(pool: &PgPool, user_code: &str) -> Result<Option<DeviceLogin>, PdmError> {
    sqlx::query_as::<_, DeviceLogin>(
        "SELECT user_code, client, created_at, expires_at FROM device_logins
          WHERE user_code = $1 AND expires_at > now()
            AND approved_at IS NULL AND denied_at IS NULL AND collected_at IS NULL",
    )
    .bind(user_code)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Approve (`approve = true`, for `user_id`) or refuse a waiting request. False when no request
/// waits with that code.
pub async fn decide_device_login(
    pool: &PgPool,
    user_code: &str,
    user_id: Uuid,
    approve: bool,
) -> Result<bool, PdmError> {
    let sql = if approve {
        "UPDATE device_logins SET approved_by = $2, approved_at = now()
          WHERE user_code = $1 AND expires_at > now()
            AND approved_at IS NULL AND denied_at IS NULL AND collected_at IS NULL"
    } else {
        "UPDATE device_logins SET denied_at = now()
          WHERE user_code = $1 AND expires_at > now() AND $2::uuid IS NOT NULL
            AND approved_at IS NULL AND denied_at IS NULL AND collected_at IS NULL"
    };
    let r = sqlx::query(sql)
        .bind(user_code)
        .bind(user_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(r.rows_affected() > 0)
}

/// A device sign-in row as the collect reads it: id, approver, refusal, collection, still live,
/// client.
type DeviceLoginRow = (Uuid, Option<Uuid>, Option<DateTime<Utc>>, Option<DateTime<Utc>>, bool, String);

/// What a collect found.
#[derive(Debug)]
pub enum DeviceCollect {
    /// A token was made for the approving user. `token_id` is its id. The caller made the value.
    Signed { org_id: Uuid, user: User, token_id: Uuid, expires_at: DateTime<Utc> },
    /// Still waits for the user's decision.
    Pending,
    /// Refused in the portal.
    Denied,
    /// No such request, or it expired, or it was already collected.
    Gone,
}

/// Collect an approved request, once. The request row is locked, marked collected and the token
/// made in one transaction, so parallel collects make exactly one token.
pub async fn collect_device_login(
    pool: &PgPool,
    device_code_hash: &str,
    token_hash: &str,
    token_days: i64,
) -> Result<DeviceCollect, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let row: Option<DeviceLoginRow> = sqlx::query_as(
        "SELECT id, approved_by, denied_at, collected_at, expires_at > now(), client
           FROM device_logins WHERE device_code_hash = $1 FOR UPDATE",
    )
    .bind(device_code_hash)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some((id, approved_by, denied_at, collected_at, live, client)) = row else {
        return Ok(DeviceCollect::Gone);
    };
    if collected_at.is_some() || !live {
        return Ok(DeviceCollect::Gone);
    }
    if denied_at.is_some() {
        return Ok(DeviceCollect::Denied);
    }
    let Some(user_id) = approved_by else {
        return Ok(DeviceCollect::Pending);
    };
    sqlx::query("UPDATE device_logins SET collected_at = now() WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let user = sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
         FROM users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if !user.active {
        tx.commit().await.map_err(PdmError::Db)?;
        return Ok(DeviceCollect::Denied);
    }
    let name = if client.is_empty() {
        "Device sign-in".to_string()
    } else {
        format!("Device sign-in: {client}")
    };
    let (token_id, expires_at): (Uuid, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO api_tokens (org_id, user_id, name, token_hash, scopes, expires_at)
         VALUES ($1, $2, $3, $4, 'full', now() + make_interval(days => $5::int))
         RETURNING id, expires_at",
    )
    .bind(user.org_id)
    .bind(user.id)
    .bind(&name)
    .bind(token_hash)
    .bind(i32::try_from(token_days).unwrap_or(90))
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(DeviceCollect::Signed { org_id: user.org_id, user, token_id, expires_at })
}

// ── Projects ─────────────────────────────────────────────────────────────

/// Columns for [`Project`]. `image_data` is selected as NULL so listing projects does not
/// read the cover (a fitted JPEG, still large enough to slow the page if every row sent it).
/// `cover_item_ids` is up to four live items whose head version has a thumbnail, newest
/// first, and only when the project has no main assembly and no uploaded cover. The
/// thumbnail bytes stay on `GET /items/{id}/thumbnail`.
const PROJECT_COLS: &str = "id, org_id, name, description, created_at, archived_at, \
     NULL::text AS image_data, (projects.image_data IS NOT NULL) AS has_image, main_assembly_id, \
     CASE WHEN projects.image_data IS NOT NULL OR projects.main_assembly_id IS NOT NULL \
          THEN '{}'::uuid[] \
          ELSE ARRAY( \
              SELECT i.id \
              FROM items i \
              JOIN files f ON f.item_id = i.id \
              JOIN LATERAL ( \
                  SELECT v.thumbnail_sha256 \
                  FROM file_versions v \
                  WHERE v.file_id = f.id \
                  ORDER BY v.seq DESC \
                  LIMIT 1 \
              ) hv ON hv.thumbnail_sha256 IS NOT NULL AND hv.thumbnail_sha256 <> '' \
              WHERE i.project_id = projects.id \
                AND i.org_id = projects.org_id \
                AND i.archived_at IS NULL \
              ORDER BY i.updated_at DESC, i.part_number \
              LIMIT 4 \
          ) \
     END AS cover_item_ids";

pub async fn create_project(
    pool: &PgPool,
    org_id: Uuid,
    name: &str,
    description: &str,
) -> Result<Project, PdmError> {
    let sql = format!(
        "INSERT INTO projects (org_id, name, description)
         VALUES ($1, $2, $3)
         RETURNING {PROJECT_COLS}"
    );
    sqlx::query_as::<_, Project>(&sql)
        .bind(org_id)
        .bind(name)
        .bind(description)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)
}

/// List a project for an org. Archived projects are hidden unless
/// `include_archived` is true.
pub async fn list_projects(
    pool: &PgPool,
    org_id: Uuid,
    include_archived: bool,
) -> Result<Vec<Project>, PdmError> {
    let archived = if include_archived {
        ""
    } else {
        "AND archived_at IS NULL"
    };
    let sql = format!(
        "SELECT {PROJECT_COLS}
             FROM projects WHERE org_id = $1 {archived} ORDER BY created_at"
    );
    sqlx::query_as::<_, Project>(&sql)
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

pub async fn get_project(
    pool: &PgPool,
    id: Uuid,
    org_id: Uuid,
) -> Result<Option<Project>, PdmError> {
    let sql = format!("SELECT {PROJECT_COLS} FROM projects WHERE id = $1 AND org_id = $2");
    sqlx::query_as::<_, Project>(&sql)
        .bind(id)
        .bind(org_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Backstop for a cover that skipped fitting. The API stores a much smaller JPEG.
const MAX_PROJECT_IMAGE: usize = 400_000;

fn check_project_image(image_data: Option<&str>) -> Result<(), PdmError> {
    let Some(img) = image_data else {
        return Ok(());
    };
    if img.is_empty() {
        return Ok(());
    }
    if !img.starts_with("data:image/") {
        return Err(PdmError::BadRequest(
            "image_data must be a data:image URL".into(),
        ));
    }
    if img.len() > MAX_PROJECT_IMAGE {
        return Err(PdmError::BadRequest("image is too large".into()));
    }
    Ok(())
}

/// Update a project's name, description and optional cover image.
/// `image_data` of `None` leaves the current image; `Some("")` clears it.
pub async fn update_project(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    name: &str,
    description: &str,
    image_data: Option<&str>,
) -> Result<Project, PdmError> {
    let name = name.trim();
    if name.is_empty() {
        return Err(PdmError::BadRequest("name is required".into()));
    }
    check_project_image(image_data)?;
    let res = if let Some(img) = image_data {
        let img = if img.is_empty() { None } else { Some(img) };
        sqlx::query("UPDATE projects SET name = $3, description = $4, image_data = $5 WHERE id = $1 AND org_id = $2")
            .bind(id)
            .bind(org_id)
            .bind(name)
            .bind(description)
            .bind(img)
            .execute(pool)
            .await
            .map_err(PdmError::Db)?
    } else {
        sqlx::query("UPDATE projects SET name = $3, description = $4 WHERE id = $1 AND org_id = $2")
            .bind(id)
            .bind(org_id)
            .bind(name)
            .bind(description)
            .execute(pool)
            .await
            .map_err(PdmError::Db)?
    };
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("project {id}")));
    }
    get_project(pool, id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("project {id}")))
}

/// The cover `data:` URL for one project.
/// `Ok(None)` means no such project. `Ok(Some(None))` means the project has no cover.
/// List and get leave the bytes out; this is the read that loads them.
pub async fn project_image_data(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<Option<String>>, PdmError> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT image_data FROM projects WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Store a cover that has already been fitted. Does not change the project's name.
pub async fn set_project_image(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    image_data: &str,
) -> Result<(), PdmError> {
    check_project_image(Some(image_data))?;
    let res = sqlx::query("UPDATE projects SET image_data = $3 WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .bind(image_data)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("project {id}")));
    }
    Ok(())
}

/// Set (or clear) a project's main assembly — the root item the bill of
/// materials is built off, and the source of the project's cover image.
/// An `item_id` of `None` clears it. The item must belong to the project.
pub async fn set_main_assembly(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    item_id: Option<Uuid>,
) -> Result<Project, PdmError> {
    get_project(pool, project_id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("project {project_id}")))?;
    if let Some(item_id) = item_id {
        let item = get_item(pool, item_id, org_id)
            .await?
            .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))?;
        if item.project_id != project_id {
            return Err(PdmError::BadRequest(
                "main assembly must belong to this project".into(),
            ));
        }
    }
    let res =
        sqlx::query("UPDATE projects SET main_assembly_id = $3 WHERE id = $1 AND org_id = $2")
            .bind(project_id)
            .bind(org_id)
            .bind(item_id)
            .execute(pool)
            .await
            .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("project {project_id}")));
    }
    get_project(pool, project_id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("project {project_id}")))
}

/// Soft-delete a project (archive): mark `archived_at = now()`.
pub async fn archive_project(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Project, PdmError> {
    let res = sqlx::query("UPDATE projects SET archived_at = now() WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("project {id}")));
    }
    get_project(pool, id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("project {id}")))
}

/// Undo a soft-delete (unarchive): clear `archived_at`.
pub async fn unarchive_project(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Project, PdmError> {
    let res = sqlx::query("UPDATE projects SET archived_at = NULL WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("project {id}")));
    }
    get_project(pool, id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("project {id}")))
}

/// Hard-delete a project. Child folders/items cascade via the foreign keys. It refuses
/// (`release_pdf_in_use`) when a release of an item outside the project has a PDF made from a
/// drawing of the project or of a document in it. A release of an item in the project goes with it.
/// It refuses (`project_version_in_use`) when an item outside the project uses a version of an item
/// in it, through a version reference, a BOM line or a release document. The release PDF check runs
/// first. An item in the project that uses another item in it goes with it.
pub async fn delete_project(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Project, PdmError> {
    let project = get_project(pool, id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("project {id}")))?;
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // The locks go in the order of the delete itself: the project, its items (a part before its
    // documents), their files and versions.
    sqlx::query("SELECT id FROM projects WHERE id = $1 AND org_id = $2 FOR UPDATE")
        .bind(id)
        .bind(org_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let gone: Vec<Uuid> = sqlx::query_scalar(
        "SELECT i.id FROM items i LEFT JOIN items p ON p.id = i.document_of
          WHERE i.org_id = $1 AND (i.project_id = $2 OR p.project_id = $2)
          ORDER BY i.document_of IS NOT NULL, i.id FOR UPDATE OF i",
    )
    .bind(org_id)
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    refuse_release_pdf_loss(&mut tx, &gone, HardDelete::Project(&project.name)).await?;
    refuse_versions_used_outside(&mut tx, &gone, &project.name).await?;
    let res = sqlx::query("DELETE FROM projects WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("project {id}")));
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(project)
}

// ── Project external IDs ─────────────────────────────────────────────────

/// The constraint that keeps one external ID on one project of an organization.
const EXTERNAL_ID_PAIR_KEY: &str = "project_external_ids_org_system_id_key";

/// Whether a database error is a unique violation of the named constraint.
fn is_unique_violation_of(e: &sqlx::Error, constraint: &str) -> bool {
    e.as_database_error()
        .is_some_and(|d| d.is_unique_violation() && d.constraint() == Some(constraint))
}

/// The project that holds `system` `external_id` in the organization, as (id, name).
async fn external_id_holder<'e, E>(
    executor: E,
    org_id: Uuid,
    system: &str,
    external_id: &str,
) -> Result<Option<(Uuid, String)>, PdmError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_as::<_, (Uuid, String)>(
        "SELECT p.id, p.name
           FROM project_external_ids e
           JOIN projects p ON p.id = e.project_id
          WHERE e.org_id = $1 AND e.system = $2 AND e.external_id = $3",
    )
    .bind(org_id)
    .bind(system)
    .bind(external_id)
    .fetch_optional(executor)
    .await
    .map_err(PdmError::Db)
}

/// The conflict for an external ID that another project of the organization already holds.
fn external_id_taken(system: &str, external_id: &str, project_name: &str) -> PdmError {
    PdmError::Conflict(format!(
        "the {system} ID {external_id} is already on the project {project_name}"
    ))
}

/// The external IDs of one project, ordered by system.
pub async fn list_project_external_ids(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
) -> Result<Vec<ProjectExternalId>, PdmError> {
    sqlx::query_as::<_, ProjectExternalId>(
        "SELECT project_id, system, external_id
           FROM project_external_ids
          WHERE org_id = $1 AND project_id = $2
          ORDER BY system",
    )
    .bind(org_id)
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The external IDs of every project of the organization, ordered by project and system.
pub async fn list_org_external_ids(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<ProjectExternalId>, PdmError> {
    sqlx::query_as::<_, ProjectExternalId>(
        "SELECT project_id, system, external_id
           FROM project_external_ids
          WHERE org_id = $1
          ORDER BY project_id, system",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The project that holds a system and external ID, archived projects included. The caller
/// passes a system and an ID that are already normalized.
pub async fn find_project_by_external_id(
    pool: &PgPool,
    org_id: Uuid,
    system: &str,
    external_id: &str,
) -> Result<Option<Project>, PdmError> {
    sqlx::query_as::<_, Project>(&format!(
        "SELECT {PROJECT_COLS} FROM projects
          WHERE projects.id = (SELECT e.project_id FROM project_external_ids e
                                WHERE e.org_id = $1 AND e.system = $2 AND e.external_id = $3)"
    ))
    .bind(org_id)
    .bind(system)
    .bind(external_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Add or replace the project's external ID for `system`. Returns the previous value, or `None`
/// when the project had no ID for that system.
///
/// Errors: `NotFound` when the project is not the organization's, `Conflict` when another
/// project of the organization already holds the same system and ID, and `Validation` when the
/// system is new and the project already has the most IDs allowed.
///
/// It takes the same organization lock as [`create_project_with_external_ids`].
pub async fn set_project_external_id(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    system: &str,
    external_id: &str,
    user_id: Option<Uuid>,
) -> Result<Option<String>, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('pdm-external-ids:' || $1::text, 0))",
    )
    .bind(org_id.to_string())
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    // The row lock makes two changes to one project run one after the other.
    let locked = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM projects WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(project_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if locked.is_none() {
        return Err(PdmError::NotFound(format!("project {project_id}")));
    }
    let holder = external_id_holder(&mut *tx, org_id, system, external_id).await?;
    if let Some((holder, name)) = holder {
        if holder != project_id {
            return Err(external_id_taken(system, external_id, &name));
        }
    }
    let previous = sqlx::query_scalar::<_, String>(
        "SELECT external_id FROM project_external_ids WHERE project_id = $1 AND system = $2",
    )
    .bind(project_id)
    .bind(system)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if previous.is_none() {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM project_external_ids WHERE project_id = $1")
                .bind(project_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(PdmError::Db)?;
        let limit = i64::try_from(MAX_EXTERNAL_IDS_PER_PROJECT).unwrap_or(i64::MAX);
        if count >= limit {
            return Err(PdmError::Validation(
                "a project can have at most 20 external IDs".into(),
            ));
        }
    }
    let written = sqlx::query(
        "INSERT INTO project_external_ids (org_id, project_id, system, external_id, created_by)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (project_id, system) DO UPDATE SET external_id = EXCLUDED.external_id",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(system)
    .bind(external_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await;
    if let Err(e) = written {
        if is_unique_violation_of(&e, EXTERNAL_ID_PAIR_KEY) {
            // Another request took the pair after the check above. Roll back, then name the
            // holder the same way the check does.
            drop(tx);
            return Err(
                match external_id_holder(pool, org_id, system, external_id).await? {
                    Some((_, name)) => external_id_taken(system, external_id, &name),
                    None => PdmError::Conflict(format!(
                        "the {system} ID {external_id} is already on another project"
                    )),
                },
            );
        }
        return Err(PdmError::Db(e));
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(previous)
}

/// Remove the project's external ID for `system`. Returns the removed value, or `None` when the
/// project had no ID for that system.
pub async fn remove_project_external_id(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    system: &str,
) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar::<_, String>(
        "DELETE FROM project_external_ids
          WHERE org_id = $1 AND project_id = $2 AND system = $3
         RETURNING external_id",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(system)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Item external IDs (issue #156 part 3) ──────────────────────────────────
//
// The same mapping records as the project external IDs, for items: the ERP finds its item by
// its own ID, and mapping records never use names. The functions mirror the project ones.

/// The constraint that keeps one external ID on one item of an organization.
const ITEM_EXTERNAL_ID_PAIR_KEY: &str = "item_external_ids_org_system_id_key";

/// The item that holds `system` `external_id` in the organization, as (id, part number).
async fn item_external_id_holder<'e, E>(
    executor: E,
    org_id: Uuid,
    system: &str,
    external_id: &str,
) -> Result<Option<(Uuid, String)>, PdmError>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    sqlx::query_as::<_, (Uuid, String)>(
        "SELECT i.id, i.part_number
           FROM item_external_ids e
           JOIN items i ON i.id = e.item_id
          WHERE e.org_id = $1 AND e.system = $2 AND e.external_id = $3",
    )
    .bind(org_id)
    .bind(system)
    .bind(external_id)
    .fetch_optional(executor)
    .await
    .map_err(PdmError::Db)
}

/// The conflict for an external ID that another item of the organization already holds.
fn item_external_id_taken(system: &str, external_id: &str, part_number: &str) -> PdmError {
    PdmError::Conflict(format!(
        "the {system} ID {external_id} is already on the item {part_number}"
    ))
}

/// The external IDs of one item, ordered by system.
pub async fn list_item_external_ids(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<ItemExternalId>, PdmError> {
    sqlx::query_as::<_, ItemExternalId>(
        "SELECT item_id, system, external_id
           FROM item_external_ids
          WHERE org_id = $1 AND item_id = $2
          ORDER BY system",
    )
    .bind(org_id)
    .bind(item_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Add or replace the item's external ID for `system`. Returns the previous value, or `None`
/// when the item had no ID for that system.
///
/// Errors: `NotFound` when the item is not the organization's, `Conflict` when another item of
/// the organization already holds the same system and ID, and `Validation` when the item already
/// has the most IDs allowed. It takes the same organization lock as the project external IDs, so
/// the two kinds of record race the same way.
pub async fn set_item_external_id(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    system: &str,
    external_id: &str,
    user_id: Option<Uuid>,
) -> Result<Option<String>, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('pdm-external-ids:' || $1::text, 0))",
    )
    .bind(org_id.to_string())
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    // The row lock makes two changes to one item run one after the other.
    let locked = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM items WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(item_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if locked.is_none() {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    }
    let holder = item_external_id_holder(&mut *tx, org_id, system, external_id).await?;
    if let Some((holder, part_number)) = holder {
        if holder != item_id {
            return Err(item_external_id_taken(system, external_id, &part_number));
        }
    }
    let previous = sqlx::query_scalar::<_, String>(
        "SELECT external_id FROM item_external_ids WHERE item_id = $1 AND system = $2",
    )
    .bind(item_id)
    .bind(system)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if previous.is_none() {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM item_external_ids WHERE item_id = $1")
                .bind(item_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(PdmError::Db)?;
        let limit = i64::try_from(MAX_EXTERNAL_IDS_PER_ITEM).unwrap_or(i64::MAX);
        if count >= limit {
            return Err(PdmError::Validation(
                "an item can have at most 20 external IDs".into(),
            ));
        }
    }
    let written = sqlx::query(
        "INSERT INTO item_external_ids (org_id, item_id, system, external_id, created_by)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (item_id, system) DO UPDATE SET external_id = EXCLUDED.external_id",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(system)
    .bind(external_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await;
    if let Err(e) = written {
        if is_unique_violation_of(&e, ITEM_EXTERNAL_ID_PAIR_KEY) {
            // Another request took the pair after the check above. Roll back, then name the
            // holder the same way the check does.
            drop(tx);
            return Err(
                match item_external_id_holder(pool, org_id, system, external_id).await? {
                    Some((_, part_number)) => {
                        item_external_id_taken(system, external_id, &part_number)
                    }
                    None => PdmError::Conflict(format!(
                        "the {system} ID {external_id} is already on another item"
                    )),
                },
            );
        }
        return Err(PdmError::Db(e));
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(previous)
}

/// Remove the item's external ID for `system`. Returns the removed value, or `None` when the item
/// had no ID for that system.
pub async fn remove_item_external_id(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    system: &str,
) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar::<_, String>(
        "DELETE FROM item_external_ids
          WHERE org_id = $1 AND item_id = $2 AND system = $3
         RETURNING external_id",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(system)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Release sync status (issue #156 part 3) ────────────────────────────────
//
// The sync status of one release in one outside system. The ERP writes it; the portal shows it
// on the release. One row per release and system.

/// The sync statuses a release has, ordered by system. Empty when none was recorded.
pub async fn list_release_sync_statuses(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Vec<ReleaseSyncStatus>, PdmError> {
    sqlx::query_as::<_, ReleaseSyncStatus>(
        "SELECT revision_id, system, status, erp_reference, reason, updated_by, updated_at
           FROM release_sync_status
          WHERE org_id = $1 AND revision_id = $2
          ORDER BY system",
    )
    .bind(org_id)
    .bind(revision_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Set the sync status of one release in one system. The revision must be the organization's
/// (`NotFound` otherwise). `synced` carries the ERP reference, `failed` the reason, `pending`
/// carries neither; the stored row keeps only what the status holds. Records
/// `release.sync_status_set` in the same transaction, with the previous status when there was
/// one. `actor_id` is the writing user, or `None` for an integration token.
#[allow(clippy::too_many_arguments)]
pub async fn set_release_sync_status(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
    system: &str,
    status: &str,
    erp_reference: Option<&str>,
    reason: Option<&str>,
    actor_id: Option<Uuid>,
) -> Result<ReleaseSyncStatus, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let owned: Option<Uuid> = sqlx::query_scalar(
        "SELECT r.id FROM file_revisions r
           JOIN items i ON i.id = r.item_id
          WHERE r.id = $1 AND i.org_id = $2",
    )
    .bind(revision_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if owned.is_none() {
        return Err(PdmError::NotFound(format!("release {revision_id}")));
    }
    let previous: Option<String> = sqlx::query_scalar(
        "SELECT status FROM release_sync_status WHERE revision_id = $1 AND system = $2",
    )
    .bind(revision_id)
    .bind(system)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    // Each status keeps only what it carries: a synced row has the reference and no reason, a
    // failed row has the reason and no reference, pending has neither.
    let (reference, reason_stored): (Option<String>, Option<String>) = match status {
        "synced" => (erp_reference.map(str::to_string), None),
        "failed" => (None, reason.map(str::to_string)),
        _ => (None, None),
    };
    let row = sqlx::query_as::<_, ReleaseSyncStatus>(
        "INSERT INTO release_sync_status
             (org_id, revision_id, system, status, erp_reference, reason, updated_by, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, now())
         ON CONFLICT (revision_id, system) DO UPDATE
            SET status = EXCLUDED.status,
                erp_reference = EXCLUDED.erp_reference,
                reason = EXCLUDED.reason,
                updated_by = EXCLUDED.updated_by,
                updated_at = now()
         RETURNING revision_id, system, status, erp_reference, reason, updated_by, updated_at",
    )
    .bind(org_id)
    .bind(revision_id)
    .bind(system)
    .bind(status)
    .bind(reference)
    .bind(reason_stored)
    .bind(actor_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    record_audit_in(
        &mut tx,
        org_id,
        actor_id,
        "",
        "release.sync_status_set",
        "revision",
        Some(revision_id),
        Some(serde_json::json!({
            "system": system,
            "status": status,
            "erp_reference": row.erp_reference,
            "reason": row.reason,
            "previous_status": previous,
        })),
    )
    .await?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(row)
}

/// Create a project that carries external IDs, in one transaction.
///
/// When one or more of the IDs already name one project of the organization, nothing is created
/// and that project comes back with `false`. When they name two or more projects, the result is
/// a `Conflict`. Otherwise the project is created and comes back with `true`. Creates and sets of
/// external IDs for one organization run one after the other.
pub async fn create_project_with_external_ids(
    pool: &PgPool,
    org_id: Uuid,
    name: &str,
    description: &str,
    ids: &[(String, String)],
    user_id: Option<Uuid>,
) -> Result<(Project, bool), PdmError> {
    if ids.len() > MAX_EXTERNAL_IDS_PER_PROJECT {
        return Err(PdmError::Validation(
            "a project can have at most 20 external IDs".into(),
        ));
    }
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('pdm-external-ids:' || $1::text, 0))",
    )
    .bind(org_id.to_string())
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let mut owners: Vec<(Uuid, String)> = Vec::new();
    for (system, external_id) in ids {
        if let Some(holder) = external_id_holder(&mut *tx, org_id, system, external_id).await? {
            if !owners.iter().any(|(id, _)| *id == holder.0) {
                owners.push(holder);
            }
        }
    }
    match owners.as_slice() {
        [] => {}
        [(existing, _)] => {
            let project = sqlx::query_as::<_, Project>(&format!(
                "SELECT {PROJECT_COLS} FROM projects WHERE id = $1 AND org_id = $2"
            ))
            .bind(*existing)
            .bind(org_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
            tx.commit().await.map_err(PdmError::Db)?;
            return Ok((project, false));
        }
        [(_, first), (_, second), ..] => {
            return Err(PdmError::Conflict(format!(
                "the external IDs name two projects: {first} and {second}"
            )));
        }
    }
    let project = sqlx::query_as::<_, Project>(&format!(
        "INSERT INTO projects (org_id, name, description)
         VALUES ($1, $2, $3)
         RETURNING {PROJECT_COLS}"
    ))
    .bind(org_id)
    .bind(name)
    .bind(description)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    for (system, external_id) in ids {
        sqlx::query(
            "INSERT INTO project_external_ids (org_id, project_id, system, external_id, created_by)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(org_id)
        .bind(project.id)
        .bind(system)
        .bind(external_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok((project, true))
}

// ── Project released files ───────────────────────────────────────────────

/// The latest released revision of one item of a project, with the file it points to.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ProjectRelease {
    pub item_id: Uuid,
    pub part_number: String,
    pub description: String,
    pub lifecycle_state: String,
    pub archived_at: Option<DateTime<Utc>>,
    pub revision_id: Uuid,
    pub label: String,
    pub released_at: DateTime<Utc>,
    pub release_note: String,
    pub released_by: Option<Uuid>,
    pub released_by_name: Option<String>,
    pub version_id: Uuid,
    pub version_seq: i32,
    pub version: i32,
    pub revision: i32,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub sha256: String,
}

/// The latest production release of each item of the project. Items without a production release
/// are left out, and so are archived items unless `include_archived` is true. A preliminary
/// release is not the item's released revision.
pub async fn list_project_releases(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    include_archived: bool,
) -> Result<Vec<ProjectRelease>, PdmError> {
    sqlx::query_as::<_, ProjectRelease>(
        "SELECT DISTINCT ON (i.part_number, i.id)
                i.id AS item_id, i.part_number, i.description, i.lifecycle_state, i.archived_at,
                r.id AS revision_id, r.label, r.released_at, r.release_note, r.released_by,
                COALESCE(NULLIF(u.display_name, ''), u.email) AS released_by_name,
                v.id AS version_id, v.seq AS version_seq, v.version, v.revision,
                f.filename, f.mime_type, b.size_bytes, b.sha256
           FROM items i
           JOIN file_revisions r ON r.item_id = i.id AND r.kind = 'production'
           JOIN file_versions v ON v.id = r.version_id
           JOIN files f ON f.id = v.file_id
           JOIN file_blobs b ON b.id = v.blob_id
           LEFT JOIN users u ON u.id = r.released_by
          WHERE i.org_id = $1 AND i.project_id = $2 AND i.document_of IS NULL
            AND ($3 OR i.archived_at IS NULL)
          ORDER BY i.part_number, i.id, r.released_at DESC, length(r.label) DESC, r.label DESC",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(include_archived)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Project jobs ─────────────────────────────────────────────────────────

/// One production job, print job or laser nest of a project.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ProjectJob {
    /// `production_job`, `print_job` or `laser_nest`.
    pub kind: String,
    pub id: Uuid,
    pub status: String,
    /// The item the job makes. `None` for a laser nest, which can hold many items.
    pub item_id: Option<Uuid>,
    pub part_number: Option<String>,
    /// The nest name. `None` for the other kinds.
    pub name: Option<String>,
    pub machine_id: Option<Uuid>,
    pub machine_name: Option<String>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// The jobs of a project: production jobs, print jobs and laser nests. Each kind is limited to
/// the newest `limit` rows. The result is newest first across the kinds.
pub async fn list_project_jobs(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    limit: i64,
) -> Result<Vec<ProjectJob>, PdmError> {
    sqlx::query_as::<_, ProjectJob>(
        "SELECT kind, id, status, item_id, part_number, name, machine_id, machine_name,
                created_at, completed_at
           FROM (
             (SELECT 'production_job' AS kind, pj.id, pj.status, i.id AS item_id,
                     i.part_number, NULL::text AS name, m.id AS machine_id,
                     m.name AS machine_name, pj.created_at, pj.completed_at
                FROM production_jobs pj
                JOIN nc_programs n ON n.id = pj.nc_program_id AND n.org_id = pj.org_id
                JOIN items i ON i.id = COALESCE(pj.item_id, n.item_id) AND i.org_id = pj.org_id
                LEFT JOIN machines m ON m.id = pj.machine_id
               WHERE pj.org_id = $1 AND i.project_id = $2
               ORDER BY pj.created_at DESC
               LIMIT $3)
             UNION ALL
             (SELECT 'print_job', pr.id, pr.status, i.id, i.part_number, NULL::text,
                     m.id, m.name, pr.created_at, NULL::timestamptz
                FROM print_jobs pr
                JOIN items i ON i.id = pr.item_id AND i.org_id = pr.org_id
                LEFT JOIN machines m ON m.id = pr.printer_id
               WHERE pr.org_id = $1 AND i.project_id = $2
               ORDER BY pr.created_at DESC
               LIMIT $3)
             UNION ALL
             (SELECT 'laser_nest', ln.id, ln.status, NULL::uuid, NULL::text, ln.name,
                     m.id, m.name, ln.created_at, ln.completed_at
                FROM laser_nests ln
                LEFT JOIN machines m ON m.id = ln.machine_id
               WHERE ln.org_id = $1 AND ln.project_id = $2
               ORDER BY ln.created_at DESC
               LIMIT $3)
           ) AS jobs
          ORDER BY created_at DESC",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The number of jobs of a project for each kind and status, as (kind, status, count).
pub async fn count_project_jobs(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
) -> Result<Vec<(String, String, i64)>, PdmError> {
    sqlx::query_as::<_, (String, String, i64)>(
        "SELECT kind, status, COUNT(*)
           FROM (
             SELECT 'production_job' AS kind, pj.status
               FROM production_jobs pj
               JOIN nc_programs n ON n.id = pj.nc_program_id AND n.org_id = pj.org_id
               JOIN items i ON i.id = COALESCE(pj.item_id, n.item_id) AND i.org_id = pj.org_id
              WHERE pj.org_id = $1 AND i.project_id = $2
             UNION ALL
             SELECT 'print_job', pr.status
               FROM print_jobs pr
               JOIN items i ON i.id = pr.item_id AND i.org_id = pr.org_id
              WHERE pr.org_id = $1 AND i.project_id = $2
             UNION ALL
             SELECT 'laser_nest', ln.status
               FROM laser_nests ln
              WHERE ln.org_id = $1 AND ln.project_id = $2
           ) AS jobs
          GROUP BY kind, status
          ORDER BY kind, status",
    )
    .bind(org_id)
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Folders ──────────────────────────────────────────────────────────────

pub async fn create_folder(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    parent_id: Option<Uuid>,
    name: &str,
) -> Result<Folder, PdmError> {
    sqlx::query_as::<_, Folder>(
        "INSERT INTO folders (org_id, project_id, parent_id, name)
         VALUES ($1, $2, $3, $4)
         RETURNING id, org_id, project_id, parent_id, name",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(parent_id)
    .bind(name)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Whether a folder is in the given project of the given organization.
pub async fn folder_in_project(
    pool: &PgPool,
    folder_id: Uuid,
    org_id: Uuid,
    project_id: Uuid,
) -> Result<bool, PdmError> {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM folders WHERE id = $1 AND org_id = $2 AND project_id = $3)",
    )
    .bind(folder_id)
    .bind(org_id)
    .bind(project_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Outside accounts and project members ────────────────────────────────
//
// Staff accounts see every project. An outside account sees only the projects it is a member of,
// and it may only view and download them. Outside accounts always have the viewer role, which the
// database enforces with `users_outside_are_viewers`.

/// An account's kind, `"staff"` or `"outside"`. `None` when there is no such user.
pub async fn user_kind(pool: &PgPool, user_id: Uuid) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar::<_, String>("SELECT kind FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// The kind of every account in an organization, by user id.
pub async fn user_kinds(pool: &PgPool, org_id: Uuid) -> Result<Vec<(Uuid, String)>, PdmError> {
    sqlx::query_as::<_, (Uuid, String)>("SELECT id, kind FROM users WHERE org_id = $1")
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// [`create_user`] with the account's kind and sign-in method (`'password'` or `'sso'`). An outside
/// account with a role other than viewer is refused by the database, and so is an outside account
/// on the company sign-in. A company sign-in account never gets a password hash: the SQL writes
/// NULL for it, whatever `password_hash` holds.
#[allow(clippy::too_many_arguments)]
pub async fn create_user_of_kind(
    pool: &PgPool,
    org_id: Uuid,
    email: &str,
    display_name: &str,
    role: &str,
    password_hash: Option<&str>,
    kind: &str,
    sign_in: &str,
) -> Result<User, PdmError> {
    sqlx::query_as::<_, User>(
        "INSERT INTO users (org_id, email, display_name, role, password_hash, kind, sign_in)
         VALUES ($1, $2, $3, $4,
                 CASE WHEN $7::text = 'sso' THEN NULL ELSE $5::text END,
                 $6, $7)
         RETURNING id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash",
    )
    .bind(org_id)
    .bind(email)
    .bind(display_name)
    .bind(role)
    .bind(password_hash)
    .bind(kind)
    .bind(sign_in)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Change an account's kind. An account that becomes outside gets the viewer role. The change is
/// refused while the account holds check-outs, and for the last active administrator. An account
/// that becomes staff loses its project memberships, because staff see every project.
pub async fn set_user_kind(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    kind: &str,
    guard_password_admins: bool,
) -> Result<User, PdmError> {
    if !matches!(kind, "staff" | "outside") {
        return Err(PdmError::Validation(format!("invalid account kind '{kind}'")));
    }
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // The same lock as `update_user`. Account changes in one organization run one at a time.
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM organizations WHERE id = $1 FOR UPDATE")
        .bind(org_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .ok_or_else(|| PdmError::NotFound(format!("organization {org_id}")))?;
    // With company sign-in on, the capacity locks come before the target row (see `update_user`).
    let capacity = if guard_password_admins {
        Some(lock_admin_capacity(&mut tx, org_id).await?)
    } else {
        None
    };
    let target = sqlx::query_as::<_, User>(
        "SELECT id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash
         FROM users WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(user_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::NotFound(format!("user {user_id}")))?;
    // An outside account can't check in or release. It may not keep check-outs.
    if kind == "outside" {
        let held = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM file_locks WHERE user_id = $1 AND lease_expires_at > now()",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        if held > 0 {
            return Err(PdmError::Conflict(format!(
                "the account holds {held} check-out(s). Release them before making it an outside account."
            )));
        }
    }
    if kind == "outside" && target.active && target.role == "admin" {
        let other_admin = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM users
             WHERE org_id = $1 AND id <> $2 AND active AND role = 'admin' AND kind = 'staff')",
        )
        .bind(org_id)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        if !other_admin {
            return Err(PdmError::Conflict(
                "cannot make the last active administrator an outside account".into(),
            ));
        }
    }
    if let Some((org_admins, hosts)) = &capacity
        && kind == "outside"
        && target.active
        && target.role == "admin"
        && let Some(message) = admin_change_refusal(org_admins, hosts, user_id, AdminChange::Demote)
    {
        return Err(PdmError::Conflict(message.into()));
    }
    let user = sqlx::query_as::<_, User>(
        "UPDATE users SET kind = $2, role = CASE WHEN $2 = 'outside' THEN 'viewer' ELSE role END
         WHERE id = $1 AND org_id = $3
         RETURNING id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash",
    )
    .bind(user_id)
    .bind(kind)
    .bind(org_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if kind == "staff" {
        sqlx::query("DELETE FROM project_members WHERE user_id = $1")
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    }
    // Leaver sync (SCIM) links only staff. An account that becomes outside loses its link, in this
    // transaction (see `scim`).
    if kind == "outside" {
        crate::scim::clear_links_to_user(&mut tx, user_id).await?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(user)
}

/// Something an outside account asks for by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutsideTarget {
    Project(Uuid),
    Item(Uuid),
    Version(Uuid),
}

/// The project of `target`, when the outside account `user_id` may see it. The project must be
/// in the organization, live (not archived), and the account must be one of its members. The
/// item and the version must also be live. `None` otherwise, whether the id does not exist or
/// the account may not see it.
pub async fn outside_project_of(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    target: OutsideTarget,
) -> Result<Option<Uuid>, PdmError> {
    let (sql, id) = match target {
        OutsideTarget::Project(id) => (
            "SELECT p.id FROM projects p
             JOIN project_members m ON m.project_id = p.id AND m.user_id = $3
             WHERE p.id = $1 AND p.org_id = $2 AND p.archived_at IS NULL",
            id,
        ),
        OutsideTarget::Item(id) => (
            "SELECT p.id FROM items i
             JOIN projects p ON p.id = i.project_id
             JOIN project_members m ON m.project_id = p.id AND m.user_id = $3
             WHERE i.id = $1 AND i.org_id = $2 AND p.org_id = $2
               AND i.archived_at IS NULL AND p.archived_at IS NULL",
            id,
        ),
        OutsideTarget::Version(id) => (
            "SELECT p.id FROM file_versions v
             JOIN files f ON f.id = v.file_id
             JOIN items i ON i.id = f.item_id
             JOIN projects p ON p.id = i.project_id
             JOIN project_members m ON m.project_id = p.id AND m.user_id = $3
             WHERE v.id = $1 AND i.org_id = $2 AND p.org_id = $2
               AND i.archived_at IS NULL AND p.archived_at IS NULL",
            id,
        ),
    };
    sqlx::query_scalar::<_, Uuid>(sql)
        .bind(id)
        .bind(org_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// The live projects an outside account is a member of, by name.
pub async fn outside_projects(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
) -> Result<Vec<Project>, PdmError> {
    sqlx::query_as::<_, Project>(&format!(
        "SELECT {PROJECT_COLS} FROM projects
         WHERE projects.org_id = $1 AND projects.archived_at IS NULL
           AND projects.id IN (SELECT m.project_id FROM project_members m WHERE m.user_id = $2)
         ORDER BY projects.name"
    ))
    .bind(org_id)
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The members of a project, which are outside accounts, by email. `None` when the project is not
/// in the organization.
pub async fn list_project_members(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
) -> Result<Option<Vec<ProjectMember>>, PdmError> {
    if get_project(pool, project_id, org_id).await?.is_none() {
        return Ok(None);
    }
    sqlx::query_as::<_, ProjectMember>(
        "SELECT u.id AS user_id, u.email, u.display_name, u.kind, u.active, m.granted_by,
                m.granted_at
         FROM project_members m JOIN users u ON u.id = m.user_id
         WHERE m.project_id = $1 AND u.org_id = $2
         ORDER BY u.email",
    )
    .bind(project_id)
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map(Some)
    .map_err(PdmError::Db)
}

/// Make an outside account a member of a project. Returns `Ok(false)` when it already was one.
/// Staff accounts are refused, because they see every project.
pub async fn add_project_member(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    user_id: Uuid,
    granted_by: Uuid,
) -> Result<bool, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM projects WHERE id = $1 AND org_id = $2")
        .bind(project_id)
        .bind(org_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .ok_or_else(|| PdmError::NotFound(format!("project {project_id}")))?;
    // Locked, so that a change of the account to staff cannot run between this check and the insert.
    let kind = sqlx::query_scalar::<_, String>(
        "SELECT kind FROM users WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(user_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::NotFound(format!("user {user_id}")))?;
    if kind != "outside" {
        return Err(PdmError::Validation(
            "staff accounts see every project. Project members are outside accounts.".into(),
        ));
    }
    let added = sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO project_members (project_id, user_id, granted_by) VALUES ($1, $2, $3)
         ON CONFLICT (project_id, user_id) DO NOTHING RETURNING user_id",
    )
    .bind(project_id)
    .bind(user_id)
    .bind(granted_by)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .is_some();
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(added)
}

/// Remove an account from the members of a project. Returns `Ok(false)` when it was not one.
pub async fn remove_project_member(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    user_id: Uuid,
) -> Result<bool, PdmError> {
    let done = sqlx::query(
        "DELETE FROM project_members m USING projects p
         WHERE m.project_id = p.id AND p.org_id = $1 AND m.project_id = $2 AND m.user_id = $3",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(user_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// A project whose name has no key (see migration 0051): the admin list of name problems.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NameProblemProject {
    pub id: Uuid,
    pub name: String,
}

/// A folder whose name has no key (see migration 0051).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NameProblemFolder {
    pub id: Uuid,
    pub project_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub name: String,
}

/// An item whose path has no key (see migration 0051). `file_name` is null when the item has no
/// file record. `folder_beside` is true when a folder with the file name sits in the item's place.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct NameProblemItem {
    pub id: Uuid,
    pub project_id: Uuid,
    pub folder_id: Option<Uuid>,
    pub file_name: Option<String>,
    pub folder_beside: bool,
}

/// The rows with no name key in one organization, for the admin list `GET /paths/problems`.
#[derive(Debug, Clone, Default)]
pub struct NameProblems {
    pub projects: Vec<NameProblemProject>,
    pub folders: Vec<NameProblemFolder>,
    pub items: Vec<NameProblemItem>,
}

pub async fn list_name_problems(pool: &PgPool, org_id: Uuid) -> Result<NameProblems, PdmError> {
    let projects = sqlx::query_as::<_, NameProblemProject>(
        "SELECT id, name FROM projects WHERE org_id = $1 AND name_key IS NULL ORDER BY name, id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    let folders = sqlx::query_as::<_, NameProblemFolder>(
        "SELECT id, project_id, parent_id, name FROM folders
          WHERE org_id = $1 AND name_key IS NULL ORDER BY project_id, name, id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    let items = sqlx::query_as::<_, NameProblemItem>(
        "SELECT i.id, i.project_id, i.folder_id, f.filename AS file_name,
                (f.filename IS NOT NULL AND f.filename <> '' AND EXISTS (
                    SELECT 1 FROM folders fo
                     WHERE fo.project_id = i.project_id
                       AND fo.parent_id IS NOT DISTINCT FROM i.folder_id
                       AND lower(fo.name) = lower(f.filename))) AS folder_beside
           FROM items i JOIN files f ON f.item_id = i.id
          WHERE i.org_id = $1 AND i.path_key IS NULL AND f.filename <> ''
          ORDER BY i.project_id, i.created_at, i.id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(NameProblems { projects, folders, items })
}

pub async fn list_folders(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
) -> Result<Vec<Folder>, PdmError> {
    sqlx::query_as::<_, Folder>(
        "SELECT id, org_id, project_id, parent_id, name
             FROM folders WHERE org_id = $1 AND project_id = $2 ORDER BY name",
    )
    .bind(org_id)
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Items ────────────────────────────────────────────────────────────────

// ── Pagination ───────────────────────────────────────────────────────────

/// Page/limit request params shared by the listing endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaginationParams {
    pub page: Option<u32>,
    pub limit: Option<u32>,
}

/// Normalize `page`/`limit` into sane defaults (page 1, limit 50, cap 200).
pub fn pagination(page: Option<u32>, limit: Option<u32>) -> (u32, u32) {
    let limit = limit.unwrap_or(50).clamp(1, 200);
    // Keeps (page - 1) * limit inside u32, so the offset never overflows.
    let page = page.unwrap_or(1).clamp(1, u32::MAX / limit);
    (page, limit)
}

/// Search-only filters that layer on top of the shared item-listing filters.
///
/// `prop_key` keeps only items that have a property of that key; with `prop_value`, the
/// property's value must match it — the value is read as a JSON literal when it parses
/// (`6061`, `true`), otherwise as text, and a stored value matches as JSON or as text, so
/// `material=6061` finds a number property as well as one stored as the string "6061".
/// `created_from`/`created_to` bound `items.created_at`; `modified_from`/`modified_to` bound
/// the head version's commit time (a summary's `modified_at`), so an item with no version is
/// outside every modified range; `modified_by` is the head version's author (a summary's
/// `modified_by`). `used_in` keeps only items that a version of the named item references
/// (the parts it uses); `uses` keeps only items that reference a version of the named item
/// (the assemblies that use it).
#[derive(Debug, Clone, Default)]
pub struct SearchFilters {
    pub prop_key: Option<String>,
    pub prop_value: Option<String>,
    pub created_from: Option<DateTime<Utc>>,
    pub created_to: Option<DateTime<Utc>>,
    pub modified_from: Option<DateTime<Utc>>,
    pub modified_to: Option<DateTime<Utc>>,
    pub modified_by: Option<Uuid>,
    pub used_in: Option<Uuid>,
    pub uses: Option<Uuid>,
}

/// A page of items with enough metadata for a load-more UI.
#[derive(Debug, Clone, Serialize)]
pub struct Paginated<T> {
    pub items: Vec<T>,
    pub page: u32,
    pub limit: u32,
    pub total: i64,
    pub has_more: bool,
}

/// Filename globs used by the `kind` filter, matched ILIKE against
/// `files.filename`. MIME type is less reliable since CAD check-ins are often
/// `application/octet-stream`.
fn kind_filename_patterns(kind: &str) -> Option<Vec<&'static str>> {
    Some(match kind {
        "cad" => vec![
            "%.step",
            "%.stp",
            "%.igs",
            "%.iges",
            "%.ipt",
            "%.iam",
            "%.fcstd",
            "%.3dm",
            "%.solvecraft",
            "%.solidcraft",
            "%.sldprt",
            "%.sldasm",
            "%.dwg",
            "%.x_t",
            "%.sat",
        ],
        "img" => vec![
            "%.png", "%.jpg", "%.jpeg", "%.gif", "%.webp", "%.bmp", "%.tiff", "%.svg",
        ],
        "pdf" => vec!["%.pdf"],
        "dxf" => vec!["%.dxf"],
        "txt" => vec!["%.txt", "%.md", "%.csv", "%.json", "%.xml"],
        _ => return None,
    })
}

/// A property-value filter read as a JSON literal when it parses (`6061` -> the number 6061,
/// `true` -> the boolean), otherwise as the given text. The SQL side also matches the stored
/// value as text, so a number-typed property answers a text filter for the same digits.
fn property_filter_json(value: &str) -> serde_json::Value {
    serde_json::from_str(value).unwrap_or_else(|_| serde_json::json!(value))
}

/// One extra parameter of the search filters, in the order the WHERE clauses bind them.
enum SearchFilterParam {
    Text(String),
    Json(serde_json::Value),
    Time(DateTime<Utc>),
    Uuid(Uuid),
}

/// The extra parameters of the search filters, in the order the WHERE clauses bind them.
fn search_filter_params(filters: &SearchFilters) -> Vec<SearchFilterParam> {
    let mut out = Vec::new();
    if let Some(key) = &filters.prop_key {
        out.push(SearchFilterParam::Text(key.clone()));
        if let Some(value) = &filters.prop_value {
            out.push(SearchFilterParam::Json(property_filter_json(value)));
            out.push(SearchFilterParam::Text(value.clone()));
        }
    }
    if let Some(t) = filters.created_from {
        out.push(SearchFilterParam::Time(t));
    }
    if let Some(t) = filters.created_to {
        out.push(SearchFilterParam::Time(t));
    }
    if let Some(t) = filters.modified_from {
        out.push(SearchFilterParam::Time(t));
    }
    if let Some(t) = filters.modified_to {
        out.push(SearchFilterParam::Time(t));
    }
    if let Some(u) = filters.modified_by {
        out.push(SearchFilterParam::Uuid(u));
    }
    if let Some(u) = filters.used_in {
        out.push(SearchFilterParam::Uuid(u));
    }
    if let Some(u) = filters.uses {
        out.push(SearchFilterParam::Uuid(u));
    }
    out
}

/// List an org's items with server-side filters and pagination.
/// `project_id: None` means org-wide (replaces the per-project fan-out).
///
/// Filters: `classification`, `state` (lifecycle_state), `kind` (filename
/// glob), `owner`, `folder`, `q` (full-text + part number + description),
/// `sheet_metal` (only items with a sheet-metal spec / all other items),
/// and the search-only `filters` (property value, created/modified date
/// ranges, modified by, where-used).
/// `sort` may be one of part_number/created_at/modified_at/classification;
/// `dir` is asc|desc.
#[allow(clippy::too_many_arguments)]
pub async fn list_items_paginated(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Option<Uuid>,
    include_archived: bool,
    classification: Option<&str>,
    state: Option<&str>,
    kind: Option<&str>,
    owner: Option<Uuid>,
    folder: Option<Uuid>,
    q: Option<&str>,
    sheet_metal: Option<bool>,
    sort: Option<&str>,
    dir: Option<&str>,
    filters: &SearchFilters,
    page: u32,
    limit: u32,
) -> Result<Paginated<ItemSummary>, PdmError> {
    let offset = page.saturating_sub(1).saturating_mul(limit);

    let sort_col = match sort.unwrap_or("part_number") {
        "created_at" => "i.created_at",
        "modified_at" => "hv.committed_at",
        "classification" => "i.classification",
        _ => "i.part_number",
    };
    let sort_dir = if dir.unwrap_or("asc").eq_ignore_ascii_case("desc") {
        "DESC"
    } else {
        "ASC"
    };

    // Build the WHERE clause, binding values in placeholder order ($1 = org_id).
    let mut where_clauses: Vec<String> = vec![
        "i.org_id = $1".to_string(),
        // Documents a part owns are browsed from the part's file list, not the item lists
        // (issue #83). They stay reachable by id.
        "AND i.document_of IS NULL".to_string(),
    ];
    let mut param: i32 = 2;

    if project_id.is_some() {
        where_clauses.push(format!("AND i.project_id = ${param}"));
        param += 1;
    }
    if !include_archived {
        where_clauses.push("AND i.archived_at IS NULL".to_string());
    }
    if classification.is_some() {
        where_clauses.push(format!("AND i.classification ILIKE ${param}"));
        param += 1;
    }
    if state.is_some() {
        where_clauses.push(format!("AND i.lifecycle_state = ${param}"));
        param += 1;
    }
    if owner.is_some() {
        where_clauses.push(format!("AND i.owner_id = ${param}"));
        param += 1;
    }
    if folder.is_some() {
        where_clauses.push(format!("AND i.folder_id = ${param}"));
        param += 1;
    }
    if let Some(patterns) = kind.and_then(kind_filename_patterns) {
        let mut preds: Vec<String> = Vec::with_capacity(patterns.len());
        for _ in patterns {
            preds.push(format!("f.filename ILIKE ${param}"));
            param += 1;
        }
        where_clauses.push(format!(
            "AND EXISTS (SELECT 1 FROM files f WHERE f.item_id = i.id AND {})",
            preds.join(" OR ")
        ));
    }
    if q.is_some() {
        where_clauses.push(format!(
            "AND (i.search_tsv @@ plainto_tsquery('english', ${param}) \
             OR i.part_number ILIKE '%' || ${param} || '%' \
             OR i.description ILIKE '%' || ${param} || '%')"
        ));
        param += 1;
    }
    if let Some(sm) = sheet_metal {
        where_clauses.push(if sm {
            "AND EXISTS (SELECT 1 FROM sheet_metal_specs s WHERE s.item_id = i.id AND s.org_id = i.org_id)".into()
        } else {
            "AND NOT EXISTS (SELECT 1 FROM sheet_metal_specs s WHERE s.item_id = i.id AND s.org_id = i.org_id)".into()
        });
    }

    // Search-only filters. The property value matches the stored jsonb as the parsed literal
    // or, failing that, as text; an item with no version misses every modified range.
    if filters.prop_key.is_some() {
        let mut prop = format!("SELECT 1 FROM properties p WHERE p.item_id = i.id AND p.prop_key = ${param}");
        param += 1;
        if filters.prop_value.is_some() {
            // $param is the parsed literal, the next one the value as text: "6061" stored as
            // text matches material=6061 as well as the number 6061 does.
            let text = param + 1;
            prop.push_str(&format!(" AND (p.value = ${param} OR p.value = to_jsonb(${text}::text))"));
            param += 2;
        }
        where_clauses.push(format!("AND EXISTS ({prop})"));
    }
    if filters.created_from.is_some() {
        where_clauses.push(format!("AND i.created_at >= ${param}"));
        param += 1;
    }
    if filters.created_to.is_some() {
        where_clauses.push(format!("AND i.created_at <= ${param}"));
        param += 1;
    }
    if filters.modified_from.is_some() {
        where_clauses.push(format!("AND hv.committed_at >= ${param}"));
        param += 1;
    }
    if filters.modified_to.is_some() {
        where_clauses.push(format!("AND hv.committed_at <= ${param}"));
        param += 1;
    }
    if filters.modified_by.is_some() {
        where_clauses.push(format!("AND hv.author_id = ${param}"));
        param += 1;
    }
    if filters.used_in.is_some() {
        // The named item's newest version references the kept item (any of its versions), as
        // the item page's where-used counts it.
        where_clauses.push(format!(
            "AND EXISTS (SELECT 1 FROM version_references vr
                WHERE vr.from_version_id = (SELECT v.id FROM file_versions v
                    WHERE v.file_id = (SELECT f.id FROM files f WHERE f.item_id = ${param} LIMIT 1)
                    ORDER BY v.seq DESC LIMIT 1)
                  AND vr.to_version_id IN (SELECT v.id FROM file_versions v
                    WHERE v.file_id = (SELECT f.id FROM files f WHERE f.item_id = i.id)))"
        ));
        param += 1;
    }
    if filters.uses.is_some() {
        // The kept item's newest version references the named one (any of its versions).
        where_clauses.push(format!(
            "AND EXISTS (SELECT 1 FROM version_references vr
                WHERE vr.to_version_id IN (SELECT v.id FROM file_versions v
                    WHERE v.file_id = (SELECT f.id FROM files f WHERE f.item_id = ${param}))
                  AND vr.from_version_id = (SELECT v.id FROM file_versions v
                    WHERE v.file_id = (SELECT f.id FROM files f WHERE f.item_id = i.id LIMIT 1)
                    ORDER BY v.seq DESC LIMIT 1))"
        ));
        param += 1;
    }

    let where_sql = where_clauses.join(" ");

    // FROM fragment reused for the count query (split at the first "\nFROM").
    let from_part = ITEM_SUMMARY_COLUMNS
        .split_once("FROM items i")
        .map(|(_, rest)| format!("FROM items i{rest}"))
        .unwrap_or_else(|| ITEM_SUMMARY_COLUMNS.to_string());

    let count_sql = format!("SELECT count(*)::bigint {from_part} WHERE {where_sql}");
    let mut total_q = sqlx::query_scalar::<_, i64>(&count_sql);
    total_q = total_q.bind(org_id);
    if let Some(pid) = project_id {
        total_q = total_q.bind(pid);
    }
    if let Some(classification) = classification {
        total_q = total_q.bind(classification);
    }
    if let Some(state) = state {
        total_q = total_q.bind(state);
    }
    if let Some(owner) = owner {
        total_q = total_q.bind(owner);
    }
    if let Some(folder) = folder {
        total_q = total_q.bind(folder);
    }
    if let Some(patterns) = kind.and_then(kind_filename_patterns) {
        for pat in patterns {
            total_q = total_q.bind(pat);
        }
    }
    if let Some(query_text) = q {
        total_q = total_q.bind(query_text);
    }
    for p in &search_filter_params(filters) {
        total_q = match p {
            SearchFilterParam::Text(s) => total_q.bind(s.clone()),
            SearchFilterParam::Json(v) => total_q.bind(v.clone()),
            SearchFilterParam::Time(t) => total_q.bind(*t),
            SearchFilterParam::Uuid(u) => total_q.bind(*u),
        };
    }
    let total: i64 = total_q.fetch_one(pool).await.map_err(PdmError::Db)?;

    let data_sql = format!(
        "{ITEM_SUMMARY_COLUMNS} WHERE {where_sql} ORDER BY {sort_col} {sort_dir} \
         LIMIT ${param} OFFSET ${next}",
        next = param + 1
    );
    let mut query = sqlx::query_as::<_, ItemSummary>(&data_sql);
    query = query.bind(org_id);
    if let Some(pid) = project_id {
        query = query.bind(pid);
    }
    if let Some(classification) = classification {
        query = query.bind(classification);
    }
    if let Some(state) = state {
        query = query.bind(state);
    }
    if let Some(owner) = owner {
        query = query.bind(owner);
    }
    if let Some(folder) = folder {
        query = query.bind(folder);
    }
    if let Some(patterns) = kind.and_then(kind_filename_patterns) {
        for pat in patterns {
            query = query.bind(pat);
        }
    }
    if let Some(query_text) = q {
        query = query.bind(query_text);
    }
    for p in &search_filter_params(filters) {
        query = match p {
            SearchFilterParam::Text(s) => query.bind(s.clone()),
            SearchFilterParam::Json(v) => query.bind(v.clone()),
            SearchFilterParam::Time(t) => query.bind(*t),
            SearchFilterParam::Uuid(u) => query.bind(*u),
        };
    }
    let items = query
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)?;
    let has_more = i64::from(offset) + i64::try_from(items.len()).unwrap_or(i64::MAX) < total;

    Ok(Paginated {
        items,
        page,
        limit,
        total,
        has_more,
    })
}

/// List an org's items for a project. Archived items are hidden unless
/// `include_archived` is true.
pub async fn list_items(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    include_archived: bool,
) -> Result<Vec<ItemSummary>, PdmError> {
    let paginated = list_items_paginated(
        pool,
        org_id,
        Some(project_id),
        include_archived,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        &SearchFilters::default(),
        1,
        500,
    )
    .await?;
    Ok(paginated.items)
}

/// Paginated search over items, reusing the listing's filters plus the optional
/// full-text `q` (an empty `query` runs the filters alone) and the search-only
/// `filters`.
#[allow(clippy::too_many_arguments)]
pub async fn search_items_paginated(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Option<Uuid>,
    query: &str,
    include_archived: bool,
    classification: Option<&str>,
    state: Option<&str>,
    kind: Option<&str>,
    owner: Option<Uuid>,
    folder: Option<Uuid>,
    sheet_metal: Option<bool>,
    sort: Option<&str>,
    dir: Option<&str>,
    filters: &SearchFilters,
    page: u32,
    limit: u32,
) -> Result<Paginated<ItemSummary>, PdmError> {
    let query = if query.is_empty() {
        None
    } else {
        Some(query)
    };
    list_items_paginated(
        pool,
        org_id,
        project_id,
        include_archived,
        classification,
        state,
        kind,
        owner,
        folder,
        query,
        sheet_metal,
        sort,
        dir,
        filters,
        page,
        limit,
    )
    .await
}

// ── Organization checks on the ids a write names ───────────────────────

/// A row that a new record points at. The foreign keys accept any organization's ids, so a
/// write checks each one against the writer's organization first.
#[derive(Debug, Clone, Copy)]
pub enum OrgRef {
    Project(Uuid),
    Item(Uuid),
    /// A version of this item.
    ItemVersion {
        item_id: Uuid,
        version_id: Uuid,
    },
    Machine(Uuid),
    PostProcessor(Uuid),
    Tool(Uuid),
    MfgSetup(Uuid),
    CamProject(Uuid),
    NcProgram(Uuid),
    ProductionJob(Uuid),
}

impl OrgRef {
    fn describe(&self) -> String {
        match self {
            OrgRef::Project(id) => format!("project {id}"),
            OrgRef::Item(id) => format!("item {id}"),
            OrgRef::ItemVersion {
                item_id,
                version_id,
            } => format!("version {version_id} of item {item_id}"),
            OrgRef::Machine(id) => format!("machine {id}"),
            OrgRef::PostProcessor(id) => format!("post-processor {id}"),
            OrgRef::Tool(id) => format!("tool {id}"),
            OrgRef::MfgSetup(id) => format!("manufacturing setup {id}"),
            OrgRef::CamProject(id) => format!("CAM project {id}"),
            OrgRef::NcProgram(id) => format!("NC program {id}"),
            OrgRef::ProductionJob(id) => format!("production job {id}"),
        }
    }
}

/// NotFound for the first reference that is not the organization's, so another organization's
/// ids look the same as ids that do not exist.
pub async fn require_org_refs(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    refs: &[OrgRef],
) -> Result<(), PdmError> {
    for r in refs {
        let (sql, id, item) = match *r {
            OrgRef::ItemVersion {
                item_id,
                version_id,
            } => (
                "SELECT EXISTS (SELECT 1 FROM file_versions v JOIN files f ON f.id = v.file_id
                   JOIN items i ON i.id = f.item_id
                  WHERE v.id = $1 AND i.org_id = $2 AND i.id = $3)",
                version_id,
                Some(item_id),
            ),
            OrgRef::Project(id) => (
                "SELECT EXISTS (SELECT 1 FROM projects WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
            OrgRef::Item(id) => (
                "SELECT EXISTS (SELECT 1 FROM items WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
            OrgRef::Machine(id) => (
                "SELECT EXISTS (SELECT 1 FROM machines WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
            OrgRef::PostProcessor(id) => (
                "SELECT EXISTS (SELECT 1 FROM post_processors WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
            OrgRef::Tool(id) => (
                "SELECT EXISTS (SELECT 1 FROM tools WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
            OrgRef::MfgSetup(id) => (
                "SELECT EXISTS (SELECT 1 FROM mfg_setups WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
            OrgRef::CamProject(id) => (
                "SELECT EXISTS (SELECT 1 FROM cam_projects WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
            OrgRef::NcProgram(id) => (
                "SELECT EXISTS (SELECT 1 FROM nc_programs WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
            OrgRef::ProductionJob(id) => (
                "SELECT EXISTS (SELECT 1 FROM production_jobs WHERE id = $1 AND org_id = $2)",
                id,
                None,
            ),
        };
        let mut q = sqlx::query_scalar::<_, bool>(sql).bind(id).bind(org_id);
        if let Some(item_id) = item {
            q = q.bind(item_id);
        }
        if !q.fetch_one(&mut *conn).await.map_err(PdmError::Db)? {
            return Err(PdmError::NotFound(r.describe()));
        }
    }
    Ok(())
}

// ── Items (continued) ──────────────────────────────────────────────────

/// Create an item. NotFound unless the project is the organization's and, when one is given,
/// the folder is in that project.
#[allow(clippy::too_many_arguments)]
pub async fn create_item(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    folder_id: Option<Uuid>,
    part_number: &str,
    description: &str,
    classification: &str,
    owner_id: Option<Uuid>,
) -> Result<Item, PdmError> {
    sqlx::query_as::<_, Item>(
        "INSERT INTO items (org_id, project_id, folder_id, part_number, description, classification, owner_id)
         SELECT $1, $2, $3, $4, $5, $6, $7
          WHERE EXISTS (SELECT 1 FROM projects WHERE id = $2 AND org_id = $1)
            AND ($3::uuid IS NULL
                 OR EXISTS (SELECT 1 FROM folders WHERE id = $3 AND org_id = $1 AND project_id = $2))
         RETURNING id, org_id, project_id, folder_id, part_number, description, classification, doc_id,
                   lifecycle_state, owner_id, created_at, updated_at, archived_at",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(folder_id)
    .bind(part_number)
    .bind(description)
    .bind(classification)
    .bind(owner_id)
    .fetch_optional(pool)
    .await
    .map_err(|e| {
        if e.to_string().contains("duplicate key") {
            PdmError::Conflict(format!("part number {part_number} already exists"))
        } else {
            PdmError::Db(e)
        }
    })?
    .ok_or_else(|| match folder_id {
        Some(f) => PdmError::NotFound(format!("folder {f} in project {project_id}")),
        None => PdmError::NotFound(format!("project {project_id}")),
    })
}

/// The PDM item last sent from this Onshape document + tab, if any.
pub async fn find_item_by_onshape(
    pool: &PgPool,
    org_id: Uuid,
    document_id: &str,
    element_id: &str,
    part_id: Option<&str>,
) -> Result<Option<Item>, PdmError> {
    if let Some(pid) = part_id.map(str::trim).filter(|s| !s.is_empty()) {
        return sqlx::query_as::<_, Item>(
            "SELECT i.id, i.org_id, i.project_id, i.folder_id, i.part_number, i.description,
                    i.classification, i.doc_id, i.lifecycle_state, i.owner_id, i.created_at,
                    i.updated_at, i.archived_at
             FROM items i
             INNER JOIN properties p1 ON p1.item_id = i.id AND p1.prop_key = 'onshape.document_id'
             INNER JOIN properties p2 ON p2.item_id = i.id AND p2.prop_key = 'onshape.element_id'
             INNER JOIN properties p3 ON p3.item_id = i.id AND p3.prop_key = 'onshape.part_id'
             WHERE i.org_id = $1 AND i.archived_at IS NULL
               AND p1.value #>> '{}' = $2
               AND p2.value #>> '{}' = $3
               AND p3.value #>> '{}' = $4
             ORDER BY i.updated_at DESC
             LIMIT 1",
        )
        .bind(org_id)
        .bind(document_id)
        .bind(element_id)
        .bind(pid)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db);
    }
    sqlx::query_as::<_, Item>(
        "SELECT i.id, i.org_id, i.project_id, i.folder_id, i.part_number, i.description,
                i.classification, i.doc_id, i.lifecycle_state, i.owner_id, i.created_at,
                i.updated_at, i.archived_at
         FROM items i
         INNER JOIN properties p1 ON p1.item_id = i.id AND p1.prop_key = 'onshape.document_id'
         INNER JOIN properties p2 ON p2.item_id = i.id AND p2.prop_key = 'onshape.element_id'
         LEFT JOIN properties p3 ON p3.item_id = i.id AND p3.prop_key = 'onshape.part_id'
         WHERE i.org_id = $1 AND i.archived_at IS NULL
           AND p1.value #>> '{}' = $2
           AND p2.value #>> '{}' = $3
           AND COALESCE(p3.value #>> '{}', '') = ''
         ORDER BY i.updated_at DESC
         LIMIT 1",
    )
    .bind(org_id)
    .bind(document_id)
    .bind(element_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_item(pool: &PgPool, id: Uuid, org_id: Uuid) -> Result<Option<Item>, PdmError> {
    sqlx::query_as::<_, Item>(
        "SELECT id, org_id, project_id, folder_id, part_number, description, classification,
                    doc_id, lifecycle_state, owner_id, created_at, updated_at, archived_at
             FROM items WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Summary SELECT shared by the item listing endpoints: item columns plus the
/// owner's name, the head version's commit time/author, the latest production revision
/// label (preliminary releases are left out), the live lock holder, and the head version
/// seq / version / revision.
const ITEM_SUMMARY_COLUMNS: &str = "SELECT i.id, i.org_id, i.project_id, i.folder_id, i.part_number,
               i.description, i.classification, i.doc_id, i.lifecycle_state, i.owner_id,
               i.created_at, i.updated_at, i.archived_at,
               COALESCE(NULLIF(ou.display_name, ''), ou.email) AS owner_name,
               hv.committed_at AS modified_at,
               COALESCE(NULLIF(mu.display_name, ''), mu.email) AS modified_by,
               (SELECT fr.label FROM file_revisions fr WHERE fr.item_id = i.id AND fr.kind = 'production'
                 ORDER BY fr.released_at DESC, length(fr.label) DESC, fr.label DESC LIMIT 1) AS latest_revision,
                COALESCE(NULLIF(lk.display_name, ''), lk.email) AS locked_by,
                hv.seq AS head_version_seq,
                hv.version AS head_version,
                hv.revision AS head_revision,
                (SELECT f.filename FROM files f WHERE f.item_id = i.id LIMIT 1) AS filename,
                (SELECT f.mime_type FROM files f WHERE f.item_id = i.id LIMIT 1) AS mime_type,
                (SELECT EXISTS (SELECT 1 FROM sheet_metal_specs sm WHERE sm.item_id = i.id AND sm.org_id = i.org_id)) AS sheet_metal,
                (SELECT sm.material FROM sheet_metal_specs sm WHERE sm.item_id = i.id AND sm.org_id = i.org_id
                 ORDER BY sm.created_at DESC LIMIT 1) AS sheet_metal_material,
                (SELECT sm.thickness_mm FROM sheet_metal_specs sm WHERE sm.item_id = i.id AND sm.org_id = i.org_id
                 ORDER BY sm.created_at DESC LIMIT 1) AS sheet_metal_thickness_mm,
                (SELECT sm.flat_pattern_sha IS NOT NULL FROM sheet_metal_specs sm
                 WHERE sm.item_id = i.id AND sm.org_id = i.org_id ORDER BY sm.created_at DESC LIMIT 1) AS sheet_metal_flat_pattern
         FROM items i
        LEFT JOIN users ou ON ou.id = i.owner_id
         LEFT JOIN LATERAL (
             SELECT v.seq, v.version, v.revision, v.committed_at, v.author_id
             FROM file_versions v
            WHERE v.file_id = (SELECT f.id FROM files f WHERE f.item_id = i.id LIMIT 1)
            ORDER BY v.seq DESC
            LIMIT 1
        ) hv ON TRUE
        LEFT JOIN users mu ON mu.id = hv.author_id
        LEFT JOIN file_locks fl ON fl.item_id = i.id AND fl.lease_expires_at > now()
        LEFT JOIN users lk ON lk.id = fl.user_id";

pub async fn get_item_summary(
    pool: &PgPool,
    id: Uuid,
    org_id: Uuid,
) -> Result<Option<ItemSummary>, PdmError> {
    let sql = format!("{ITEM_SUMMARY_COLUMNS} WHERE i.id = $1 AND i.org_id = $2");
    sqlx::query_as::<_, ItemSummary>(&sql)
        .bind(id)
        .bind(org_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// The summaries of the given items of an organization, archived items included, in part
/// number order. Ids that name no item of this organization are left out.
pub async fn items_by_ids(
    pool: &PgPool,
    org_id: Uuid,
    ids: &[Uuid],
) -> Result<Vec<ItemSummary>, PdmError> {
    let sql = format!(
        "{ITEM_SUMMARY_COLUMNS} WHERE i.org_id = $1 AND i.id = ANY($2) ORDER BY i.part_number"
    );
    sqlx::query_as::<_, ItemSummary>(&sql)
        .bind(org_id)
        .bind(ids)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// The item count of every project of an organization, archived projects and archived
/// items included. A project with no items has the count 0.
pub async fn project_item_counts(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<(Uuid, i64)>, PdmError> {
    sqlx::query_as::<_, (Uuid, i64)>(
        "SELECT p.id, count(i.id)::bigint FROM projects p
         LEFT JOIN items i ON i.project_id = p.id AND i.org_id = p.org_id
         WHERE p.org_id = $1
         GROUP BY p.id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn search_items(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Option<Uuid>,
    query: &str,
    include_archived: bool,
) -> Result<Vec<ItemSummary>, PdmError> {
    let archived = if include_archived {
        ""
    } else {
        "AND i.archived_at IS NULL"
    };
    let sql = format!(
        "{ITEM_SUMMARY_COLUMNS}
         WHERE i.org_id = $1 AND i.document_of IS NULL AND (
             i.search_tsv @@ plainto_tsquery('english', $2)
             OR i.part_number ILIKE '%' || $2 || '%'
             OR i.description ILIKE '%' || $2 || '%'
         )
         {archived}
         {}
         ORDER BY i.part_number
         LIMIT 100",
        if project_id.is_some() {
            "AND i.project_id = $3"
        } else {
            ""
        }
    );

    let mut q = sqlx::query_as::<_, ItemSummary>(&sql)
        .bind(org_id)
        .bind(query);
    if let Some(pid) = project_id {
        q = q.bind(pid);
    }
    q.fetch_all(pool).await.map_err(PdmError::Db)
}

/// Atomically get and increment the next part-number sequence for a prefix.
pub async fn next_part_number(pool: &PgPool, org_id: Uuid, prefix: &str) -> Result<i64, PdmError> {
    let seq = sqlx::query_scalar::<_, i64>(
        "INSERT INTO number_sequences (org_id, prefix, next_value)
         VALUES ($1, $2, 1)
         ON CONFLICT (org_id, prefix)
         DO UPDATE SET next_value = number_sequences.next_value + 1
         RETURNING next_value",
    )
    .bind(org_id)
    .bind(prefix)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(seq)
}

/// Soft-delete an item (archive): mark `archived_at = now()`.
pub async fn archive_item(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Item, PdmError> {
    let res = sqlx::query("UPDATE items SET archived_at = now() WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("item {id}")));
    }
    get_item(pool, id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {id}")))
}

/// Undo a soft-delete (unarchive): clear `archived_at`.
pub async fn unarchive_item(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Item, PdmError> {
    let res = sqlx::query("UPDATE items SET archived_at = NULL WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("item {id}")));
    }
    get_item(pool, id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {id}")))
}

/// Hard-delete an item. Child files/versions/locks/etc. cascade via the foreign
/// keys. Refuses (Conflict) when the item still holds a live checkout lock, and when one of
/// the documents it owns does: the cascade would delete that document's checkout with it.
/// It also refuses (`release_pdf_in_use`) when a release of another item has a PDF made from
/// a drawing version of this item or of a document it owns. The item's own releases and their
/// PDFs go with it.
pub async fn delete_item(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Item, PdmError> {
    let locked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM file_locks WHERE item_id = $1 AND lease_expires_at > now())",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    if locked {
        return Err(PdmError::Conflict(
            "item has an active checkout lock".into(),
        ));
    }
    // A document of the part goes with it (issue #83), so a live checkout of one refuses the
    // delete too, as it refuses deleting the document alone.
    let doc_locked: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM file_locks fl
                         JOIN items d ON d.document_of = $1
                        WHERE fl.item_id = d.id AND fl.lease_expires_at > now())",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    if doc_locked {
        return Err(PdmError::Conflict(
            "a document of this item has an active checkout lock; end its checkout first".into(),
        ));
    }
    let item = get_item(pool, id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {id}")))?;
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // The item's row is locked before its files and versions, as a release of the item does.
    // Its documents are read in a second statement: a document that is being stored holds a key
    // lock on the item, and a statement that waits for that lock does not see the document it
    // waited for. Once the item is locked, no document can be added to it.
    let mut gone: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM items WHERE org_id = $1 AND id = $2 FOR UPDATE")
            .bind(org_id)
            .bind(id)
            .fetch_all(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    let documents: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM items WHERE org_id = $1 AND document_of = $2 ORDER BY id FOR UPDATE",
    )
    .bind(org_id)
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    gone.extend(documents);
    let what = if gone.len() > 1 {
        HardDelete::ItemWithDocuments(&item.part_number)
    } else {
        HardDelete::Item(&item.part_number)
    };
    refuse_release_pdf_loss(&mut tx, &gone, what).await?;
    let res = sqlx::query("DELETE FROM items WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(&mut *tx)
        .await
        .map_err(delete_item_error)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("item {id}")));
    }
    tx.commit().await.map_err(delete_item_error)?;
    Ok(item)
}

/// The error of a hard delete of an item. The version checks are deferred, so the refusal can
/// come from the `DELETE` or from the commit of its transaction.
fn delete_item_error(e: sqlx::Error) -> PdmError {
    if is_version_reference_violation(&e) {
        PdmError::conflict_because(
            "version_in_use",
            "a version of this item is used by another item: delete that item first",
        )
    } else if is_release_document_violation(&e) {
        PdmError::conflict_because(
            "version_in_use",
            "a version of this item is pinned by a release; the release keeps it",
        )
    } else {
        PdmError::Db(e)
    }
}

/// What a hard delete removes, by its part number or its project name.
enum HardDelete<'a> {
    Item(&'a str),
    ItemWithDocuments(&'a str),
    Project(&'a str),
}

/// Refuse a hard delete that would take a release PDF from an item that stays. A release PDF
/// belongs to the released item, but it goes with the drawing version it was made from, and the
/// drawing can be another item. `gone` is every item that the delete removes, and the caller has
/// locked them. The files and then the versions are locked first, in the order of the delete and of
/// a new version. So a PDF that is stored at the same moment is seen here, or is refused itself.
async fn refuse_release_pdf_loss(
    conn: &mut sqlx::PgConnection,
    gone: &[Uuid],
    what: HardDelete<'_>,
) -> Result<(), PdmError> {
    sqlx::query("SELECT id FROM files WHERE item_id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(gone)
        .execute(&mut *conn)
        .await
        .map_err(PdmError::Db)?;
    sqlx::query(
        "SELECT v.id FROM file_versions v JOIN files f ON f.id = v.file_id
          WHERE f.item_id = ANY($1) ORDER BY v.id FOR UPDATE OF v",
    )
    .bind(gone)
    .execute(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    let rows: Vec<(String, String, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT ri.part_number, r.label, r.id
           FROM files f
           JOIN file_versions v ON v.file_id = f.id
           JOIN item_outputs o ON o.source_version_id = v.id
           JOIN file_revisions r ON r.id = o.revision_id
           JOIN items ri ON ri.id = r.item_id
          WHERE f.item_id = ANY($1) AND r.item_id <> ALL($1)
          ORDER BY ri.part_number, r.label, r.id",
    )
    .bind(gone)
    .fetch_all(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    if rows.is_empty() {
        return Ok(());
    }
    let releases: Vec<(String, String)> = rows
        .into_iter()
        .map(|(part_number, label, _)| (part_number, label))
        .collect();
    Err(PdmError::conflict_because(
        "release_pdf_in_use",
        release_pdf_message(&what, &releases),
    ))
}

/// The text of a refused hard delete. It names at most two releases and the number of the
/// others. The portal replaces a server text over 300 characters with a general one, so each name
/// is cut and the whole text stays within 280 characters.
fn release_pdf_message(what: &HardDelete<'_>, releases: &[(String, String)]) -> String {
    const NAME_CHARS: usize = 27;
    const PART_CHARS: usize = 30;
    const LABEL_CHARS: usize = 12;
    const NAMED: usize = 2;
    let mut list = releases
        .iter()
        .take(NAMED)
        .map(|(part_number, label)| {
            format!("{} release {}", cut_text(part_number, PART_CHARS), cut_text(label, LABEL_CHARS))
        })
        .collect::<Vec<_>>()
        .join(", ");
    if releases.len() > NAMED {
        list.push_str(&format!(" and {} more", releases.len() - NAMED));
    }
    let (name, before, after) = match what {
        HardDelete::Item(name) => (name, "", ""),
        HardDelete::ItemWithDocuments(name) => (name, "", " or its documents"),
        HardDelete::Project(name) => (name, "drawings of ", ""),
    };
    let name = cut_text(name, NAME_CHARS);
    format!(
        "other items have release PDFs made from {before}{name}{after}: {list}. \
         Archive {name} instead to hide it and keep the PDFs."
    )
}

/// Refuse a project delete that an item outside the project blocks. An item that stays uses a
/// version of an item in `gone`: through a version reference, a BOM line or a release document.
/// `gone` is every item that the delete removes. The caller has locked their versions (through
/// `refuse_release_pdf_loss`), so a reference that is stored at the same moment is seen here, or
/// its own commit fails. The deferred foreign keys then have nothing left to refuse. A document is
/// named by the part that owns it, because the item lists hide documents. The query gives one row
/// for each outside item, with the first part it uses by part number.
async fn refuse_versions_used_outside(
    conn: &mut sqlx::PgConnection,
    gone: &[Uuid],
    project_name: &str,
) -> Result<(), PdmError> {
    let rows: Vec<(String, Uuid, String)> = sqlx::query_as(
        "WITH gone_versions AS (
            SELECT v.id AS version_id, f.item_id
              FROM file_versions v JOIN files f ON f.id = v.file_id
             WHERE f.item_id = ANY($1)
         ),
         uses AS (
            SELECT f.item_id AS user_item, g.item_id AS used_item
              FROM version_references r
              JOIN gone_versions g ON g.version_id = r.to_version_id
              JOIN file_versions v ON v.id = r.from_version_id
              JOIN files f ON f.id = v.file_id
            UNION
            SELECT rv.item_id, g.item_id
              FROM release_bom_lines b
              JOIN gone_versions g ON g.version_id = b.child_version_id
              JOIN file_revisions rv ON rv.id = b.revision_id
            UNION
            SELECT rv.item_id, g.item_id
              FROM release_documents d
              JOIN gone_versions g ON g.version_id = d.version_id
              JOIN file_revisions rv ON rv.id = d.revision_id
         ),
         outside AS (
            SELECT COALESCE(ui.document_of, ui.id) AS owner_id,
                   COALESCE(ud.document_of, ud.id) AS used_id
              FROM uses u
              JOIN items ui ON ui.id = u.user_item
              JOIN items ud ON ud.id = u.used_item
             WHERE u.user_item <> ALL($1)
         )
         SELECT owner_number, owner_id, used_number FROM (
            SELECT DISTINCT ON (o.owner_id) ow.part_number AS owner_number, o.owner_id,
                   uo.part_number AS used_number
              FROM outside o
              JOIN items ow ON ow.id = o.owner_id
              JOIN items uo ON uo.id = o.used_id
             ORDER BY o.owner_id, uo.part_number, uo.id
         ) first_used
         ORDER BY owner_number, owner_id",
    )
    .bind(gone)
    .fetch_all(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    if rows.is_empty() {
        return Ok(());
    }
    let uses: Vec<(String, String)> = rows
        .into_iter()
        .map(|(owner_number, _, used_number)| (owner_number, used_number))
        .collect();
    Err(PdmError::conflict_because(
        "project_version_in_use",
        project_version_message(project_name, &uses),
    ))
}

/// The text of a refused project delete. Each pair is an outside item and the part it uses. It
/// names at most two pairs and the number of the others. As in `release_pdf_message`, each name is
/// cut and the whole text stays within 280 characters.
fn project_version_message(project_name: &str, uses: &[(String, String)]) -> String {
    const NAME_CHARS: usize = 24;
    const PART_CHARS: usize = 20;
    const NAMED: usize = 2;
    let name = cut_text(project_name, NAME_CHARS);
    let mut list = uses
        .iter()
        .take(NAMED)
        .map(|(outside, used)| {
            format!("{} uses {}", cut_text(outside, PART_CHARS), cut_text(used, PART_CHARS))
        })
        .collect::<Vec<_>>()
        .join(", ");
    if uses.len() > NAMED {
        list.push_str(&format!(" and {} more", uses.len() - NAMED));
    }
    format!(
        "items outside {name} use its items in a version or a release: {list}. \
         Archive {name} instead to hide it, or delete the outside items first."
    )
}

/// `text` as it is when it has `max_chars` characters or fewer. A longer text keeps its first
/// `max_chars - 1` characters and ends with `…`. The cut counts characters, not bytes.
fn cut_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut cut: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Is `err` the refusal to delete a version that another version uses? The check is deferred, so
/// it can fail at commit, and the constraint name tells it apart from the other foreign keys. A
/// release's BOM line (issue #220) pins the version that the released version uses, so its key
/// gives the same refusal. Which of the two keys fails first is not fixed.
fn is_version_reference_violation(err: &sqlx::Error) -> bool {
    matches!(
        err.as_database_error().and_then(|db| db.constraint()),
        Some("version_references_to_version_id_fkey" | "release_bom_lines_child_version_id_fkey")
    )
}

/// Is `err` the refusal to delete a version that a release pinned (issue #83)? Like the version
/// reference check it is deferred, so it fails at commit; the constraint name tells it apart.
fn is_release_document_violation(err: &sqlx::Error) -> bool {
    err.as_database_error().and_then(|db| db.constraint())
        == Some("release_documents_version_id_fkey")
}

#[cfg(test)]
mod project_version_message_tests {
    use super::*;

    fn outside(item: &str, used: &str) -> (String, String) {
        (item.to_string(), used.to_string())
    }

    #[test]
    fn one_use_gives_the_exact_text() {
        let text = project_version_message("Jigs", &[outside("BE-7", "BE-1")]);
        assert_eq!(
            text,
            "items outside Jigs use its items in a version or a release: BE-7 uses BE-1. Archive Jigs instead to hide it, or delete the outside items first."
        );
    }

    #[test]
    fn two_uses_are_both_named() {
        let text = project_version_message(
            "Jigs",
            &[outside("BE-7", "BE-1"), outside("BE-8", "BE-2")],
        );
        assert_eq!(
            text,
            "items outside Jigs use its items in a version or a release: BE-7 uses BE-1, BE-8 uses BE-2. Archive Jigs instead to hide it, or delete the outside items first."
        );
    }

    #[test]
    fn more_than_two_uses_name_the_rest_by_count() {
        let uses = [
            outside("BE-7", "BE-1"),
            outside("BE-8", "BE-1"),
            outside("BE-9", "BE-1"),
            outside("BE-10", "BE-1"),
            outside("BE-11", "BE-1"),
        ];
        let text = project_version_message("Jigs", &uses);
        assert_eq!(
            text,
            "items outside Jigs use its items in a version or a release: BE-7 uses BE-1, BE-8 uses BE-1 and 3 more. Archive Jigs instead to hide it, or delete the outside items first."
        );
    }

    #[test]
    fn worst_case_stays_within_280_characters() {
        // Long names with characters outside ASCII, and a count of five digits.
        let long = "Ä".repeat(80);
        let uses: Vec<(String, String)> = (0..12346)
            .map(|i| (format!("{long}{i}"), long.clone()))
            .collect();
        let text = project_version_message(&long, &uses);
        assert!(text.chars().count() <= 280, "{} characters", text.chars().count());
        let cut_name = format!("{}…", "Ä".repeat(23));
        assert!(
            text.ends_with(&format!(
                "Archive {cut_name} instead to hide it, or delete the outside items first."
            )),
            "{text}"
        );
        assert!(text.contains(" and 12344 more. "), "{text}");
    }
}

#[cfg(test)]
mod release_pdf_message_tests {
    use super::*;

    fn release(part: &str, label: &str) -> (String, String) {
        (part.to_string(), label.to_string())
    }

    #[test]
    fn one_release_gives_the_exact_text() {
        let text = release_pdf_message(&HardDelete::Item("BE-1"), &[release("BE-7", "A")]);
        assert_eq!(
            text,
            "other items have release PDFs made from BE-1: BE-7 release A. Archive BE-1 instead to hide it and keep the PDFs."
        );
    }

    #[test]
    fn two_releases_are_both_named() {
        let text = release_pdf_message(
            &HardDelete::Item("BE-1"),
            &[release("BE-7", "A"), release("BE-8", "B")],
        );
        assert_eq!(
            text,
            "other items have release PDFs made from BE-1: BE-7 release A, BE-8 release B. Archive BE-1 instead to hide it and keep the PDFs."
        );
    }

    #[test]
    fn more_than_two_releases_name_the_rest_by_count() {
        let releases = [
            release("BE-7", "A"),
            release("BE-8", "A"),
            release("BE-9", "A"),
            release("BE-10", "A"),
            release("BE-11", "A"),
        ];
        let text = release_pdf_message(&HardDelete::Item("BE-1"), &releases);
        assert_eq!(
            text,
            "other items have release PDFs made from BE-1: BE-7 release A, BE-8 release A and 3 more. Archive BE-1 instead to hide it and keep the PDFs."
        );
    }

    #[test]
    fn worst_case_stays_within_280_characters() {
        // Long names with characters outside ASCII, and a count of five digits.
        let long = "Ä".repeat(80);
        let releases: Vec<(String, String)> = (0..12346)
            .map(|i| (format!("{long}{i}"), long.clone()))
            .collect();
        for what in [
            HardDelete::Item(&long),
            HardDelete::ItemWithDocuments(&long),
            HardDelete::Project(&long),
        ] {
            let text = release_pdf_message(&what, &releases);
            assert!(text.chars().count() <= 280, "{} characters", text.chars().count());
            assert!(text.contains(" and 12344 more. Archive "));
            assert!(text.contains('…'));
        }
    }

    #[test]
    fn a_long_part_number_keeps_the_release_label() {
        let part = "Long part number from an import of a part name";
        let text = release_pdf_message(&HardDelete::Item("BE-1"), &[release(part, "A"), release(part, "B")]);
        assert!(
            text.contains("Long part number from an impo… release A, Long part number from an impo… release B."),
            "{text}"
        );
    }

    #[test]
    fn the_text_names_the_documents_and_the_project() {
        let releases = [release("BE-7", "A")];
        let text = release_pdf_message(&HardDelete::ItemWithDocuments("BE-1"), &releases);
        assert!(text.contains("made from BE-1 or its documents: BE-7 release A. Archive BE-1 "), "{text}");
        let text = release_pdf_message(&HardDelete::Project("Jigs"), &releases);
        assert!(text.contains("made from drawings of Jigs: BE-7 release A. Archive Jigs "), "{text}");
    }

    #[test]
    fn cut_text_counts_characters_and_ends_with_an_ellipsis() {
        assert_eq!(cut_text("abcde", 5), "abcde");
        assert_eq!(cut_text("abcdef", 5), "abcd…");
        assert_eq!(cut_text("ééééé", 3), "éé…");
    }
}

// ── Lifecycle state machine ──────────────────────────────────────────────

pub async fn list_lifecycle_definitions(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<pdm_core::LifecycleDefinition>, PdmError> {
    sqlx::query_as::<_, pdm_core::LifecycleDefinition>(
        "SELECT id, org_id, name FROM lifecycle_definitions WHERE org_id = $1 ORDER BY name",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_lifecycle_states(
    pool: &PgPool,
    definition_id: Uuid,
) -> Result<Vec<pdm_core::LifecycleState>, PdmError> {
    sqlx::query_as::<_, pdm_core::LifecycleState>(
        "SELECT id, definition_id, name, is_released, is_terminal
             FROM lifecycle_states WHERE definition_id = $1 ORDER BY name",
    )
    .bind(definition_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_lifecycle_transitions(
    pool: &PgPool,
    definition_id: Uuid,
) -> Result<Vec<pdm_core::LifecycleTransition>, PdmError> {
    sqlx::query_as::<_, pdm_core::LifecycleTransition>(
        "SELECT id, definition_id, from_state, to_state
             FROM lifecycle_transitions WHERE definition_id = $1 ORDER BY id",
    )
    .bind(definition_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// True when `from_state -> to_state` is a defined transition of the org's
/// lifecycle definition. State names are matched literally (items carry their
/// denormalized state name in `items.lifecycle_state`).
pub async fn lifecycle_transition_exists(
    pool: &PgPool,
    org_id: Uuid,
    from_state: &str,
    to_state: &str,
) -> Result<bool, PdmError> {
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM lifecycle_transitions t
             JOIN lifecycle_states fs ON fs.id = t.from_state AND fs.name = $2
             JOIN lifecycle_states ts ON ts.id = t.to_state AND ts.name = $3
             JOIN lifecycle_definitions d ON d.id = t.definition_id
             WHERE d.org_id = $1
         )",
    )
    .bind(org_id)
    .bind(from_state)
    .bind(to_state)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(ok)
}

/// Flip an item's lifecycle state. Caller must have validated the transition
/// (or be performing an authorized approval/rejection side effect).
pub async fn set_item_lifecycle_state(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    state: &str,
) -> Result<Item, PdmError> {
    let _item = get_item(pool, item_id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))?;
    let res = sqlx::query(
        "UPDATE items SET lifecycle_state = $1, updated_at = now() WHERE id = $2 AND org_id = $3",
    )
    .bind(state)
    .bind(item_id)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    }
    get_item(pool, item_id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))
}

// ── Files & Blobs ────────────────────────────────────────────────────────

pub async fn ensure_file(
    pool: &PgPool,
    item_id: Uuid,
    filename: &str,
    mime: &str,
) -> Result<FileRecord, PdmError> {
    // Try to find existing
    let existing: Option<FileRecord> = sqlx::query_as::<_, FileRecord>(
        "SELECT id, item_id, filename, mime_type, created_at FROM files WHERE item_id = $1",
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;

    if let Some(f) = existing {
        return Ok(f);
    }

    sqlx::query_as::<_, FileRecord>(
        "INSERT INTO files (item_id, filename, mime_type)
         VALUES ($1, $2, $3)
         RETURNING id, item_id, filename, mime_type, created_at",
    )
    .bind(item_id)
    .bind(filename)
    .bind(mime)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_file(pool: &PgPool, item_id: Uuid) -> Result<Option<FileRecord>, PdmError> {
    sqlx::query_as::<_, FileRecord>(
        "SELECT id, item_id, filename, mime_type, created_at FROM files WHERE item_id = $1",
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_file_by_id(
    pool: &PgPool,
    id: Uuid,
) -> Result<Option<pdm_core::FileRecord>, PdmError> {
    sqlx::query_as::<_, pdm_core::FileRecord>(
        "SELECT id, item_id, filename, mime_type, created_at FROM files WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn upload_blob(
    pool: &PgPool,
    org_id: Uuid,
    sha256: &str,
    size_bytes: i64,
    storage_key: &str,
) -> Result<Blob, PdmError> {
    // Dedup: check if blob already exists
    let existing: Option<Blob> = sqlx::query_as::<_, Blob>(
        "SELECT id, org_id, sha256, size_bytes, storage_key, created_at
         FROM file_blobs WHERE org_id = $1 AND sha256 = $2",
    )
    .bind(org_id)
    .bind(sha256)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;

    if let Some(b) = existing {
        return Ok(b);
    }

    // Two uploads of the same bytes at once can both miss the look-up above; the second insert
    // then failed the (org_id, sha256) unique constraint (a 500). It now inserts nothing and takes
    // the row the first one stored.
    let inserted = sqlx::query_as::<_, Blob>(
        "INSERT INTO file_blobs (org_id, sha256, size_bytes, storage_key)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id, sha256) DO NOTHING
         RETURNING id, org_id, sha256, size_bytes, storage_key, created_at",
    )
    .bind(org_id)
    .bind(sha256)
    .bind(size_bytes)
    .bind(storage_key)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    if let Some(b) = inserted {
        return Ok(b);
    }
    sqlx::query_as::<_, Blob>(
        "SELECT id, org_id, sha256, size_bytes, storage_key, created_at
         FROM file_blobs WHERE org_id = $1 AND sha256 = $2",
    )
    .bind(org_id)
    .bind(sha256)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// True when any organization still has a `file_blobs` row for this SHA-256.
/// The object store is global, so a prune must not delete the bytes while
/// another organization's row still names them.
pub async fn blob_sha_still_stored(pool: &PgPool, sha256: &str) -> Result<bool, PdmError> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_blobs WHERE sha256 = $1")
        .bind(sha256)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(n > 0)
}

pub async fn get_blob_by_sha(
    pool: &PgPool,
    org_id: Uuid,
    sha256: &str,
) -> Result<Option<Blob>, PdmError> {
    sqlx::query_as::<_, Blob>(
        "SELECT id, org_id, sha256, size_bytes, storage_key, created_at
             FROM file_blobs WHERE org_id = $1 AND sha256 = $2",
    )
    .bind(org_id)
    .bind(sha256)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_blob_by_id(pool: &PgPool, id: Uuid) -> Result<Option<Blob>, PdmError> {
    sqlx::query_as::<_, Blob>(
        "SELECT id, org_id, sha256, size_bytes, storage_key, created_at
             FROM file_blobs WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

// ── File Versions ────────────────────────────────────────────────────────

/// Create the next version row for a file.
///
/// Every check-in advances `seq` (the global per-save order). With
/// `new_version = false` the save is a new *revision* of the current major
/// version; with `new_version = true` the major version is bumped and the
/// revision resets to 1.
#[allow(clippy::too_many_arguments)]
pub async fn create_version(
    pool: &PgPool,
    file_id: Uuid,
    blob_id: Uuid,
    author_id: Uuid,
    commit_message: &str,
    base_version_id: Option<Uuid>,
    native_format: &str,
    new_version: bool,
) -> Result<FileVersion, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    insert_version(
        &mut conn, file_id, blob_id, author_id, commit_message, base_version_id,
        native_format, new_version,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_version(
    conn: &mut sqlx::PgConnection,
    file_id: Uuid,
    blob_id: Uuid,
    author_id: Uuid,
    commit_message: &str,
    base_version_id: Option<Uuid>,
    native_format: &str,
    new_version: bool,
) -> Result<FileVersion, PdmError> {
    let head: Option<(i32, i32, i32)> = sqlx::query_as(
        "SELECT seq, version, revision FROM file_versions WHERE file_id = $1 ORDER BY seq DESC LIMIT 1",
    )
    .bind(file_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(PdmError::Db)?;

    let (next_seq, version, revision) = match head {
        None => (1, 1, 1),
        Some((s, v, _)) if new_version => (s + 1, v + 1, 1),
        Some((s, v, r)) => (s + 1, v, r + 1),
    };

    sqlx::query_as::<_, FileVersion>(
        "INSERT INTO file_versions (file_id, seq, version, revision, blob_id, author_id, commit_message, base_version_id, native_format, references_reported)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, false)
         RETURNING id, file_id, seq, version, revision, blob_id, author_id, committed_at, commit_message,
                   base_version_id, native_format, measurements,
                   thumbnail_sha256, thumbnail_size_bytes,
                   thumbnail_error,
                   model_sha256, model_size_bytes,
                   model_format, model_error",
    )
    .bind(file_id)
    .bind(next_seq)
    .bind(version)
    .bind(revision)
    .bind(blob_id)
    .bind(author_id)
    .bind(commit_message)
    .bind(base_version_id)
    .bind(native_format)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

/// What [`checkin_version`] made: the file record, the head before it, and the new version.
pub struct CheckedIn {
    pub file: FileRecord,
    pub previous_head: Option<FileVersion>,
    pub version: FileVersion,
    /// The renewed lease, when the check-in kept it. `None` when the lease was released.
    pub lock: Option<FileLock>,
}

/// Who checks in, and what happens to the lease afterwards.
pub struct CheckinLease<'a> {
    /// The holder's workstation. `None` checks the user only (an old client).
    pub workstation: Option<&'a str>,
    /// The holder's session id ("" when none).
    pub session: &'a str,
    /// Keep the lease, renewed, with the new version as its base.
    pub keep: bool,
    pub lease_hours: i64,
}

/// What a check-in found under the item's lease row lock.
pub enum CheckinResult {
    /// No live lease: nothing was written.
    NoActiveCheckout,
    /// A live lease that this check-in does not hold: nothing was written.
    HeldElsewhere(FileLock),
    Done(Box<CheckedIn>),
}

/// The four BOM type counts of each reference, as four columns for an unnest: phantom, reference,
/// purchased and inseparable.
fn bom_type_arrays(
    counts: impl Iterator<Item = pdm_core::BomTypeCounts>,
) -> (Vec<i32>, Vec<i32>, Vec<i32>, Vec<i32>) {
    let mut out = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for c in counts {
        out.0.push(c.phantom);
        out.1.push(c.reference);
        out.2.push(c.purchased);
        out.3.push(c.inseparable);
    }
    out
}

/// A check-in as one transaction. The item's lease row is locked first, so check-ins of one item
/// run one at a time. Inside it the lease must be live and held by the caller, the base must be the
/// head, and the version is written and the lease released (or kept) together. Parallel check-ins
/// now give one new version and "no active checkout" for the rest; before, they all passed the
/// lease check and then clashed on the version number (a 500).
#[allow(clippy::too_many_arguments)]
pub async fn checkin_version(
    pool: &PgPool,
    item_id: Uuid,
    user_id: Uuid,
    filename: &str,
    mime: &str,
    base_version: Option<i32>,
    blob_id: Uuid,
    commit_message: &str,
    native_format: &str,
    new_version: bool,
    lease: &CheckinLease<'_>,
    references: &[pdm_core::VersionReference],
    unresolved: &[pdm_core::UnresolvedReference],
    references_reported: bool,
    own_bodies: Option<bool>,
) -> Result<CheckinResult, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let lock = sqlx::query_as::<_, FileLock>(&format!(
        "SELECT {LOCK_COLUMNS} FROM file_locks WHERE item_id = $1 AND lease_expires_at > now() FOR UPDATE"
    ))
    .bind(item_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some(lock) = lock else {
        return Ok(CheckinResult::NoActiveCheckout);
    };
    if !pdm_core::checkin_allowed(&lock, user_id, lease.workstation, lease.session) {
        return Ok(CheckinResult::HeldElsewhere(lock));
    }
    // The file record is made on the first check-in.
    sqlx::query(
        "INSERT INTO files (item_id, filename, mime_type) VALUES ($1, $2, $3)
         ON CONFLICT (item_id) DO NOTHING",
    )
    .bind(item_id)
    .bind(filename)
    .bind(mime)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let file = sqlx::query_as::<_, FileRecord>(
        "SELECT id, item_id, filename, mime_type, created_at FROM files WHERE item_id = $1",
    )
    .bind(item_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let previous_head = sqlx::query_as::<_, FileVersion>(
        "SELECT id, file_id, seq, version, revision, blob_id, author_id, committed_at, commit_message,
                    base_version_id, native_format, measurements,
                    thumbnail_sha256, thumbnail_size_bytes,
                    thumbnail_error,
                    model_sha256, model_size_bytes,
                    model_format, model_error
             FROM file_versions WHERE file_id = $1 ORDER BY seq DESC LIMIT 1",
    )
    .bind(file.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    pdm_core::validate_checkin(base_version, previous_head.as_ref().map(|v| v.seq))?;
    let (next_seq, version_no, revision) = match &previous_head {
        None => (1, 1, 1),
        Some(h) if new_version => (h.seq + 1, h.version + 1, 1),
        Some(h) => (h.seq + 1, h.version, h.revision + 1),
    };
    let version = sqlx::query_as::<_, FileVersion>(
        "INSERT INTO file_versions (file_id, seq, version, revision, blob_id, author_id, commit_message, base_version_id, native_format, workstation, references_reported, own_bodies)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         RETURNING id, file_id, seq, version, revision, blob_id, author_id, committed_at, commit_message,
                    base_version_id, native_format, measurements,
                    thumbnail_sha256, thumbnail_size_bytes,
                    thumbnail_error,
                    model_sha256, model_size_bytes,
                    model_format, model_error",
    )
    .bind(file.id)
    .bind(next_seq)
    .bind(version_no)
    .bind(revision)
    .bind(blob_id)
    .bind(user_id)
    .bind(commit_message)
    .bind(previous_head.as_ref().map(|v| v.id))
    .bind(native_format)
    .bind(lease.workstation)
    .bind(references_reported)
    .bind(own_bodies)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        // A version landed between the head read and this insert — a re-link of a user of this
        // item (issue #184), or a writer that raced past the lease lock. The seq is taken, so
        // the base is stale: the check-in is refused as one, not as a server error.
        if e.to_string().contains("duplicate key") {
            return PdmError::conflict_because(
                "stale_base",
                "the version moved while this check-in ran; reload the item and try again",
            );
        }
        PdmError::Db(e)
    })?;
    // The references are written with the version, in the same transaction. Their versions were
    // checked to exist before this call.
    if !references.is_empty() {
        let to: Vec<Uuid> = references.iter().map(|r| r.version_id).collect();
        let kinds: Vec<String> = references.iter().map(|r| r.kind.clone()).collect();
        let occurrences: Vec<i32> = references.iter().map(|r| r.occurrences).collect();
        let (phantoms, refs, purchased, inseparable) = bom_type_arrays(references.iter().map(|r| r.bom_types));
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences,
                                             phantom_count, reference_count, purchased_count, inseparable_count)
             SELECT $1, t.id, t.k, t.n, t.p, t.r, t.pu, t.i
             FROM unnest($2::uuid[], $3::text[], $4::int4[], $5::int4[], $6::int4[], $7::int4[], $8::int4[])
                  AS t(id, k, n, p, r, pu, i)",
        )
        .bind(version.id)
        .bind(&to)
        .bind(&kinds)
        .bind(&occurrences)
        .bind(&phantoms)
        .bind(&refs)
        .bind(&purchased)
        .bind(&inseparable)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    // The unresolved references are written in the same transaction, as the references are.
    if !unresolved.is_empty() {
        let names: Vec<String> = unresolved.iter().map(|r| r.name.clone()).collect();
        let kinds: Vec<String> = unresolved.iter().map(|r| r.kind.clone()).collect();
        let occurrences: Vec<i32> = unresolved.iter().map(|r| r.occurrences).collect();
        let (phantoms, refs, purchased, inseparable) = bom_type_arrays(unresolved.iter().map(|r| r.bom_types));
        sqlx::query(
            "INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences,
                                                        phantom_count, reference_count, purchased_count, inseparable_count)
             SELECT $1, t.name, t.k, t.n, t.p, t.r, t.pu, t.i
             FROM unnest($2::text[], $3::text[], $4::int4[], $5::int4[], $6::int4[], $7::int4[], $8::int4[])
                  AS t(name, k, n, p, r, pu, i)",
        )
        .bind(version.id)
        .bind(&names)
        .bind(&kinds)
        .bind(&occurrences)
        .bind(&phantoms)
        .bind(&refs)
        .bind(&purchased)
        .bind(&inseparable)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    // The lease is the one this check-in read (by its row id), so a lease that someone else took
    // meanwhile is never touched.
    let kept = if lease.keep {
        Some(
            sqlx::query_as::<_, FileLock>(&format!(
                "UPDATE file_locks SET base_version_id = $2, lease_expires_at = now() + $3
                 WHERE id = $1 RETURNING {LOCK_COLUMNS}"
            ))
            .bind(lock.id)
            .bind(version.id)
            .bind(Duration::hours(lease.lease_hours))
            .fetch_one(&mut *tx)
            .await
            .map_err(PdmError::Db)?,
        )
    } else {
        sqlx::query("DELETE FROM file_locks WHERE id = $1")
            .bind(lock.id)
            .execute(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
        None
    };
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(CheckinResult::Done(Box::new(CheckedIn { file, previous_head, version, lock: kept })))
}

pub async fn get_head_version(
    pool: &PgPool,
    file_id: Uuid,
) -> Result<Option<FileVersion>, PdmError> {
    sqlx::query_as::<_, FileVersion>(
        "SELECT id, file_id, seq, version, revision, blob_id, author_id, committed_at, commit_message,
                    base_version_id, native_format, measurements,
                    thumbnail_sha256, thumbnail_size_bytes,
                    thumbnail_error,
                    model_sha256, model_size_bytes,
                    model_format, model_error
             FROM file_versions WHERE file_id = $1 ORDER BY seq DESC",
    )
    .bind(file_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_versions(pool: &PgPool, file_id: Uuid) -> Result<Vec<FileVersion>, PdmError> {
    sqlx::query_as::<_, FileVersion>(
        "SELECT id, file_id, seq, version, revision, blob_id, author_id, committed_at, commit_message,
                    base_version_id, native_format, measurements,
                    thumbnail_sha256, thumbnail_size_bytes,
                    thumbnail_error,
                    model_sha256, model_size_bytes,
                    model_format, model_error
             FROM file_versions WHERE file_id = $1 ORDER BY seq DESC",
    )
    .bind(file_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The columns of a [`pdm_core::VersionDetail`]. `v` is the version, `b` its blob, `f` its file and
/// `au` its author, as [`VERSION_DETAIL_JOINS`] names them.
/// It has no `measurements`: the per-item queries add `v.measurements`, and `GET /items/paths` stays small.
const VERSION_DETAIL_COLUMNS: &str = "v.id, v.file_id, v.seq, v.version, v.revision, v.blob_id, v.author_id,
                v.committed_at, v.commit_message, v.base_version_id, v.native_format,
                b.sha256, b.size_bytes, v.thumbnail_sha256,
                v.thumbnail_error,
                v.model_sha256, v.model_size_bytes,
                v.model_format, v.model_error,
                v.derived_step_sha256, v.derived_step_size_bytes,
                v.derived_solidcraft_sha256, v.derived_solidcraft_size_bytes,
                v.derived_solidcraft_error, v.derived_solidcraft_job_id,
                f.mime_type, f.filename, v.workstation, v.references_reported,
                (SELECT COUNT(DISTINCT uf.item_id) FROM version_references r
                   JOIN file_versions uv ON uv.id = r.to_version_id
                   JOIN files uf ON uf.id = uv.file_id
                  WHERE r.from_version_id = v.id) AS reference_items,
                (SELECT COUNT(*) FROM version_unresolved_references u
                  WHERE u.from_version_id = v.id) AS unresolved_references,
                COALESCE(NULLIF(au.display_name, ''), au.email) AS author_name";

/// The tables of [`VERSION_DETAIL_COLUMNS`].
const VERSION_DETAIL_JOINS: &str = "FROM file_versions v
         JOIN file_blobs b ON b.id = v.blob_id
         JOIN files f ON f.id = v.file_id
         LEFT JOIN users au ON au.id = v.author_id";

/// Version history joined with the blob's SHA-256 and size (for listing + the portal).
pub async fn list_version_details(
    pool: &PgPool,
    file_id: Uuid,
) -> Result<Vec<pdm_core::VersionDetail>, PdmError> {
    let mut versions = sqlx::query_as::<_, pdm_core::VersionDetail>(&format!(
        "SELECT {VERSION_DETAIL_COLUMNS}, v.measurements {VERSION_DETAIL_JOINS} WHERE v.file_id = $1 ORDER BY v.seq DESC"
    ))
    .bind(file_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    for version in &mut versions {
        version.filename = pdm_core::version_filename(&version.filename, &version.native_format);
    }
    Ok(versions)
}

/// One version in the detail shape of [`list_version_details`], if it exists in `org_id`.
pub async fn get_version_detail(
    pool: &PgPool,
    org_id: Uuid,
    version_id: Uuid,
) -> Result<Option<pdm_core::VersionDetail>, PdmError> {
    let found = sqlx::query_as::<_, pdm_core::VersionDetail>(&format!(
        "SELECT {VERSION_DETAIL_COLUMNS}, v.measurements {VERSION_DETAIL_JOINS}
         JOIN items i ON i.id = f.item_id
         WHERE v.id = $1 AND i.org_id = $2"
    ))
    .bind(version_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(found.map(|mut version| {
        version.filename = pdm_core::version_filename(&version.filename, &version.native_format);
        version
    }))
}

/// The ids of `version_ids` that are versions of `org_id` and exist. A missing version, and one of
/// another organization, is not in the answer.
pub async fn version_ids_in_org(
    pool: &PgPool,
    org_id: Uuid,
    version_ids: &[Uuid],
) -> Result<Vec<Uuid>, PdmError> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT v.id FROM file_versions v
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
          WHERE v.id = ANY($1) AND i.org_id = $2",
    )
    .bind(version_ids)
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// One reference of a version, seen from the other end: the item and version it names, and how it
/// is used. `version` is the version's `seq`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct VersionRefEnd {
    pub item_id: Uuid,
    pub item_number: String,
    pub version_id: Uuid,
    pub version: i32,
    pub kind: String,
    pub occurrences: i32,
    #[serde(skip)]
    pub phantom_count: i32,
    #[serde(skip)]
    pub reference_count: i32,
    #[serde(skip)]
    pub purchased_count: i32,
    #[serde(skip)]
    pub inseparable_count: i32,
    /// The uses of each BOM type with a count above 0, `normal` too. Set from the counts.
    #[sqlx(skip)]
    pub bom_types: std::collections::BTreeMap<String, i32>,
}

impl VersionRefEnd {
    /// Sets `bom_types` from the four counts and the occurrences.
    fn set_bom_types(&mut self) {
        let counts = pdm_core::BomTypeCounts {
            phantom: self.phantom_count,
            reference: self.reference_count,
            purchased: self.purchased_count,
            inseparable: self.inseparable_count,
        };
        self.bom_types = counts.to_map(self.occurrences);
    }
}

/// One page of the references of `version_id`, with the total. With `outgoing`, these are the
/// versions it uses. Otherwise they are the versions that use it. Every row keeps to `org_id`.
pub async fn version_reference_page(
    pool: &PgPool,
    org_id: Uuid,
    version_id: Uuid,
    outgoing: bool,
    offset: i64,
    limit: i64,
) -> Result<(Vec<VersionRefEnd>, i64), PdmError> {
    // The column names come from this list only, never from a request.
    let (own, other) = if outgoing {
        ("from_version_id", "to_version_id")
    } else {
        ("to_version_id", "from_version_id")
    };
    let total: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM version_references r
           JOIN file_versions v ON v.id = r.{other}
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
          WHERE r.{own} = $1 AND i.org_id = $2"
    ))
    .bind(version_id)
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    let rows = sqlx::query_as::<_, VersionRefEnd>(&format!(
        "SELECT i.id AS item_id, i.part_number AS item_number, r.{other} AS version_id,
                v.seq AS version, r.kind, r.occurrences,
                r.phantom_count, r.reference_count, r.purchased_count, r.inseparable_count
           FROM version_references r
           JOIN file_versions v ON v.id = r.{other}
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
          WHERE r.{own} = $1 AND i.org_id = $2
          ORDER BY i.part_number, i.id, v.seq, r.{other}
          OFFSET $3 LIMIT $4"
    ))
    .bind(version_id)
    .bind(org_id)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    let rows = rows
        .into_iter()
        .map(|mut row| {
            row.set_bom_types();
            row
        })
        .collect();
    Ok((rows, total))
}

/// One file that a version uses and the PDM does not hold, as a page of them returns it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct UnresolvedRefRow {
    pub name: String,
    pub kind: String,
    pub occurrences: i32,
    #[serde(skip)]
    pub phantom_count: i32,
    #[serde(skip)]
    pub reference_count: i32,
    #[serde(skip)]
    pub purchased_count: i32,
    #[serde(skip)]
    pub inseparable_count: i32,
    /// The uses of each BOM type with a count above 0, `normal` too. Set from the counts.
    #[sqlx(skip)]
    pub bom_types: std::collections::BTreeMap<String, i32>,
}

/// One page of the unresolved references of `version_id`, sorted by name, with the total. A
/// version of another organization gives no rows, so the route checks the version first.
pub async fn version_unresolved_page(
    pool: &PgPool,
    org_id: Uuid,
    version_id: Uuid,
    offset: i64,
    limit: i64,
) -> Result<(Vec<UnresolvedRefRow>, i64), PdmError> {
    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM version_unresolved_references u
           JOIN file_versions v ON v.id = u.from_version_id
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
          WHERE u.from_version_id = $1 AND i.org_id = $2",
    )
    .bind(version_id)
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    let rows = sqlx::query_as::<_, UnresolvedRefRow>(
        "SELECT u.name, u.kind, u.occurrences,
                u.phantom_count, u.reference_count, u.purchased_count, u.inseparable_count
           FROM version_unresolved_references u
           JOIN file_versions v ON v.id = u.from_version_id
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
          WHERE u.from_version_id = $1 AND i.org_id = $2
          ORDER BY u.name
          OFFSET $3 LIMIT $4",
    )
    .bind(version_id)
    .bind(org_id)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    let rows = rows
        .into_iter()
        .map(|mut row| {
            let counts = pdm_core::BomTypeCounts {
                phantom: row.phantom_count,
                reference: row.reference_count,
                purchased: row.purchased_count,
                inseparable: row.inseparable_count,
            };
            row.bom_types = counts.to_map(row.occurrences);
            row
        })
        .collect();
    Ok((rows, total))
}

pub async fn get_version(pool: &PgPool, id: Uuid) -> Result<Option<FileVersion>, PdmError> {
    sqlx::query_as::<_, FileVersion>(
        "SELECT id, file_id, seq, version, revision, blob_id, author_id, committed_at, commit_message,
                    base_version_id, native_format, measurements,
                    thumbnail_sha256, thumbnail_size_bytes,
                    thumbnail_error,
                    model_sha256, model_size_bytes,
                    model_format, model_error
             FROM file_versions WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_version_by_seq(
    pool: &PgPool,
    file_id: Uuid,
    seq: i32,
) -> Result<Option<FileVersion>, PdmError> {
    sqlx::query_as::<_, FileVersion>(
        "SELECT id, file_id, seq, version, revision, blob_id, author_id, committed_at, commit_message,
                    base_version_id, native_format, measurements,
                    thumbnail_sha256, thumbnail_size_bytes,
                    thumbnail_error,
                    model_sha256, model_size_bytes,
                    model_format, model_error
             FROM file_versions WHERE file_id = $1 AND seq = $2",
    )
    .bind(file_id)
    .bind(seq)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

// ── History: restore a project as of a date ──────────────────────────────

/// One item's part of a "restore as of a date" run.
#[derive(Debug, Clone, Serialize)]
pub struct RestoreItemOutcome {
    pub item_id: Uuid,
    pub part_number: String,
    /// `"restored"` or `"skipped"`.
    pub action: String,
    /// Why an item was skipped: `already_current`, `no_version_at_date` or `checked_out`. A
    /// restore that failed at the database says so here.
    pub reason: Option<String>,
    /// The version the item was at the date: the restore source.
    pub from_version_id: Option<Uuid>,
    pub from_seq: Option<i32>,
    /// The new version the restore checked in, when it restored.
    pub new_version_id: Option<Uuid>,
    pub new_seq: Option<i32>,
}

/// Puts a project (or one folder of it) back to the versions current at `as_of`, as new
/// check-ins: every item whose head is not the version it held at the date gets that version
/// checked in again, with its references, its preview and its derived files, by `actor_id`.
///
/// Items are restored one at a time, each in its own transaction, so one item that fails does
/// not stop the others and its failure is reported in its outcome. An item is skipped when it is
/// already at the date, when it has no version at the date (it was made after), or when someone
/// holds a live checkout of it. A dry run works out the same outcomes without writing anything.
pub async fn restore_project_as_of(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    folder_id: Option<Uuid>,
    as_of: DateTime<Utc>,
    actor_id: Uuid,
    commit_message: Option<&str>,
    dry_run: bool,
) -> Result<Vec<RestoreItemOutcome>, PdmError> {
    // The items in scope: the whole project, or one folder with its sub-folders.
    let items: Vec<(Uuid, String)> = match folder_id {
        Some(folder_id) => sqlx::query_as(
            "WITH subtree AS (
                 SELECT id FROM folders WHERE id = $1 AND org_id = $2 AND project_id = $3
                 UNION ALL
                 SELECT f.id FROM folders f JOIN subtree s ON f.parent_id = s.id
              )
              SELECT i.id, i.part_number FROM items i
               WHERE i.org_id = $2 AND i.project_id = $3
                 AND i.folder_id IN (SELECT id FROM subtree)
               ORDER BY i.part_number",
        )
        .bind(folder_id)
        .bind(org_id)
        .bind(project_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)?,
        None => sqlx::query_as(
            "SELECT id, part_number FROM items WHERE org_id = $1 AND project_id = $2
             ORDER BY part_number",
        )
        .bind(org_id)
        .bind(project_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)?,
    };
    let default_message =
        format!("Restored to {} (project restore)", as_of.format("%Y-%m-%d %H:%M UTC"));
    let message = commit_message.unwrap_or(&default_message);
    let mut outcomes = Vec::with_capacity(items.len());
    for (item_id, part_number) in items {
        // Takes the part number as an argument: the closure must not borrow it, because the
        // already-current branch below moves it.
        let skipped = |reason: &str, part: &str| RestoreItemOutcome {
            item_id,
            part_number: part.to_string(),
            action: "skipped".to_string(),
            reason: Some(reason.to_string()),
            from_version_id: None,
            from_seq: None,
            new_version_id: None,
            new_seq: None,
        };
        // The version current at the date, and the current head.
        let as_of_row: Option<(Uuid, i32, Uuid)> = sqlx::query_as(
            "SELECT v.id, v.seq, v.blob_id FROM file_versions v JOIN files f ON f.id = v.file_id
              WHERE f.item_id = $1 AND v.committed_at <= $2
              ORDER BY v.seq DESC LIMIT 1",
        )
        .bind(item_id)
        .bind(as_of)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)?;
        let Some((from_version_id, from_seq, from_blob)) = as_of_row else {
            outcomes.push(skipped("no_version_at_date", &part_number));
            continue;
        };
        let head: Option<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT v.id, v.blob_id FROM file_versions v JOIN files f ON f.id = v.file_id
              WHERE f.item_id = $1 ORDER BY v.seq DESC LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)?;
        // The head already holds the content of the date: skipping it makes a second run of the
        // same restore a no-op, which matters after a corruption left the project half-restored.
        let already_current = head.is_some_and(|(_, blob)| blob == from_blob);
        if already_current {
            outcomes.push(RestoreItemOutcome {
                item_id,
                part_number,
                action: "skipped".to_string(),
                reason: Some("already_current".to_string()),
                from_version_id: Some(from_version_id),
                from_seq: Some(from_seq),
                new_version_id: None,
                new_seq: None,
            });
            continue;
        }
        // A live checkout means someone is editing the item; the restore leaves it alone.
        let locked: Option<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM file_locks WHERE item_id = $1 AND lease_expires_at > now()",
        )
        .bind(item_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)?;
        if locked.is_some() {
            outcomes.push(skipped("checked_out", &part_number));
            continue;
        }
        if dry_run {
            outcomes.push(RestoreItemOutcome {
                item_id,
                part_number,
                action: "restored".to_string(),
                reason: None,
                from_version_id: Some(from_version_id),
                from_seq: Some(from_seq),
                new_version_id: None,
                new_seq: None,
            });
            continue;
        }
        match restore_item_as_of(pool, item_id, from_version_id, actor_id, message).await {
            Ok((new_version_id, new_seq)) => {
                outcomes.push(RestoreItemOutcome {
                    item_id,
                    part_number,
                    action: "restored".to_string(),
                    reason: None,
                    from_version_id: Some(from_version_id),
                    from_seq: Some(from_seq),
                    new_version_id: Some(new_version_id),
                    new_seq: Some(new_seq),
                });
                record_audit(
                    pool,
                    org_id,
                    Some(actor_id),
                    "",
                    "item.restored",
                    "item",
                    Some(item_id),
                    Some(serde_json::json!({
                        "as_of": as_of.to_rfc3339(),
                        "project_id": project_id,
                        "folder_id": folder_id,
                        "from_version_id": from_version_id,
                        "from_seq": from_seq,
                        "new_version_id": new_version_id,
                        "new_seq": new_seq,
                    })),
                )
                .await?;
            }
            Err(e) => {
                let reason = match &e {
                    PdmError::Conflict(msg) if msg == "checked_out" => "checked_out".to_string(),
                    other => format!("failed: {other}"),
                };
                outcomes.push(RestoreItemOutcome {
                    item_id,
                    part_number,
                    action: "skipped".to_string(),
                    reason: Some(reason),
                    from_version_id: Some(from_version_id),
                    from_seq: Some(from_seq),
                    new_version_id: None,
                    new_seq: None,
                });
            }
        }
    }
    Ok(outcomes)
}

/// Checks one version in again for a restore: the same blob, the same references, preview and
/// derived files, as the next revision of the item's head. A check-in that lands between reading
/// the head and the insert takes the seq; the next attempt reads the new head.
async fn restore_item_as_of(
    pool: &PgPool,
    item_id: Uuid,
    from_version_id: Uuid,
    actor_id: Uuid,
    commit_message: &str,
) -> Result<(Uuid, i32), PdmError> {
    for _ in 0..3 {
        let mut tx = pool.begin().await.map_err(PdmError::Db)?;
        // Serialize with checkout: acquire_lock takes this same row lock before
        // writing file_locks, so a lease taken after the caller's earlier read
        // is visible here and the restore leaves the item alone.
        sqlx::query("SELECT id FROM items WHERE id = $1 FOR UPDATE")
            .bind(item_id)
            .execute(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
        let locked: Option<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM file_locks WHERE item_id = $1 AND lease_expires_at > now()",
        )
        .bind(item_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        if locked.is_some() {
            return Err(PdmError::Conflict("checked_out".into()));
        }
        let head: Option<(i32, i32, i32)> = sqlx::query_as(
            "SELECT v.seq, v.version, v.revision FROM file_versions v
               JOIN files f ON f.id = v.file_id WHERE f.item_id = $1
              ORDER BY v.seq DESC LIMIT 1",
        )
        .bind(item_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        let (next_seq, version_no, revision) = match &head {
            Some((seq, version, revision)) => (seq + 1, *version, revision + 1),
            None => (1, 1, 1),
        };
        let inserted: Option<(Uuid, i32)> = sqlx::query_as(
            "INSERT INTO file_versions (file_id, seq, version, revision, blob_id, author_id,
                                         commit_message, base_version_id, native_format,
                                         measurements, thumbnail_sha256, thumbnail_size_bytes,
                                         thumbnail_error, model_sha256, model_size_bytes,
                                         model_format, model_error,
                                         derived_step_sha256, derived_step_size_bytes,
                                         derived_solidcraft_sha256, derived_solidcraft_size_bytes,
                                         derived_solidcraft_error, derived_solidcraft_job_id,
                                         references_reported, own_bodies)
             SELECT f.id, $2, $3, $4, v.blob_id, $5, $6, v.id, v.native_format,
                    v.measurements, v.thumbnail_sha256, v.thumbnail_size_bytes,
                    v.thumbnail_error, v.model_sha256, v.model_size_bytes,
                    v.model_format, v.model_error,
                    v.derived_step_sha256, v.derived_step_size_bytes,
                    v.derived_solidcraft_sha256, v.derived_solidcraft_size_bytes,
                    v.derived_solidcraft_error, v.derived_solidcraft_job_id,
                    v.references_reported, v.own_bodies
               FROM file_versions v JOIN files f ON f.id = v.file_id
              WHERE v.id = $1
             ON CONFLICT DO NOTHING
             RETURNING id, seq",
        )
        .bind(from_version_id)
        .bind(next_seq)
        .bind(version_no)
        .bind(revision)
        .bind(actor_id)
        .bind(commit_message)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        let Some((new_version_id, new_seq)) = inserted else {
            // A concurrent check-in took the seq: read the head again and try once more.
            continue;
        };
        // The references of the source version describe its content; they are copied so the
        // restored version uses the same versions.
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences,
                                             phantom_count, reference_count, purchased_count, inseparable_count)
             SELECT $1, to_version_id, kind, occurrences, phantom_count, reference_count,
                    purchased_count, inseparable_count
               FROM version_references WHERE from_version_id = $2",
        )
        .bind(new_version_id)
        .bind(from_version_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        sqlx::query(
            "INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences,
                                                        phantom_count, reference_count, purchased_count, inseparable_count)
             SELECT $1, name, kind, occurrences, phantom_count, reference_count,
                    purchased_count, inseparable_count
               FROM version_unresolved_references WHERE from_version_id = $2",
        )
        .bind(new_version_id)
        .bind(from_version_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        tx.commit().await.map_err(PdmError::Db)?;
        return Ok((new_version_id, new_seq));
    }
    Err(PdmError::Conflict(format!(
        "the item moved while it was being restored; try the restore again"
    )))
}

// ── History: compare two versions ────────────────────────────────────────

/// The properties of one item as they were at `at`, rebuilt from the audit log: the current
/// properties with every audited change newer than `at` undone, newest first. Property writes
/// that carry no audit row (an import's `upsert_property`) are not undone; the caller says so.
/// Keys come back sorted.
pub async fn properties_at(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    at: DateTime<Utc>,
) -> Result<Vec<(String, serde_json::Value)>, PdmError> {
    let mut state: std::collections::BTreeMap<String, serde_json::Value> = sqlx::query_as::<_, (String, serde_json::Value)>(
        "SELECT p.prop_key, p.value FROM properties p
           JOIN items i ON i.id = p.item_id
          WHERE p.item_id = $1 AND i.org_id = $2",
    )
    .bind(item_id)
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?
    .into_iter()
    .collect();
    let events: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT action, detail FROM audit_events
          WHERE org_id = $1 AND object_type = 'item' AND object_id = $2
            AND action IN ('item.property_set', 'item.property_deleted')
            AND at > $3
          ORDER BY at DESC, id DESC",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(at)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    for (action, detail) in events {
        let Some(key) = detail.get("key").and_then(|v| v.as_str()) else {
            continue;
        };
        let old = detail.get("old_value").filter(|v| !v.is_null());
        match action.as_str() {
            // A set newer than the date: before it the key held `old` (or did not exist).
            "item.property_set" => match old {
                Some(old) => {
                    state.insert(key.to_string(), old.clone());
                }
                None => {
                    state.remove(key);
                }
            },
            // A delete newer than the date: before it the key held `old` again.
            "item.property_deleted" => {
                if let Some(old) = old {
                    state.insert(key.to_string(), old.clone());
                }
            }
            _ => {}
        }
    }
    Ok(state.into_iter().collect())
}

// ── History: retention ───────────────────────────────────────────────────

/// Which versions an organization keeps. Pruning never removes a released version or one still
/// referenced, whatever the mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetentionMode {
    /// Every version stays.
    All,
    /// The last `keep` versions of every item, plus the protected ones.
    LastN,
    /// The released versions plus the last `keep` of every item, plus the protected ones.
    ReleasedPlusLastN,
}

impl RetentionMode {
    /// The mode a stored or asked-for name names, or `None` for any other value.
    pub fn parse(name: &str) -> Option<RetentionMode> {
        match name {
            "all" => Some(RetentionMode::All),
            "last_n" => Some(RetentionMode::LastN),
            "released_plus_last_n" => Some(RetentionMode::ReleasedPlusLastN),
            _ => None,
        }
    }

    /// The stored name of the mode.
    pub fn as_str(self) -> &'static str {
        match self {
            RetentionMode::All => "all",
            RetentionMode::LastN => "last_n",
            RetentionMode::ReleasedPlusLastN => "released_plus_last_n",
        }
    }

    /// Whether the mode keeps a count of versions per item (and so needs `keep`).
    pub fn needs_keep(self) -> bool {
        !matches!(self, RetentionMode::All)
    }
}

/// The most versions one item keeps, and the default when no count was saved.
pub const RETENTION_KEEP_MIN: i32 = 1;
pub const RETENTION_KEEP_MAX: i32 = 1000;
pub const RETENTION_KEEP_DEFAULT: i32 = 10;

/// An organization's version retention policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub mode: RetentionMode,
    pub keep: i32,
}

/// The saved retention policy of `org_id`, with the defaults (keep every version, last 10 when a
/// mode needs a count) for anything missing or not valid.
pub async fn get_retention_policy(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<RetentionPolicy, PdmError> {
    let saved: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT settings->'retention' FROM organizations WHERE id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?
    .flatten();
    let mut policy = RetentionPolicy {
        mode: RetentionMode::All,
        keep: RETENTION_KEEP_DEFAULT,
    };
    if let Some(saved) = saved {
        if let Some(mode) = saved
            .get("mode")
            .and_then(|m| m.as_str())
            .and_then(RetentionMode::parse)
        {
            policy.mode = mode;
        }
        if let Some(keep) = saved
            .get("keep")
            .and_then(|k| k.as_i64())
            .and_then(|k| i32::try_from(k).ok())
            && (RETENTION_KEEP_MIN..=RETENTION_KEEP_MAX).contains(&keep)
        {
            policy.keep = keep;
        }
    }
    Ok(policy)
}

/// Saves the retention policy of `org_id`. A mode that keeps a count needs one from
/// [`RETENTION_KEEP_MIN`] to [`RETENTION_KEEP_MAX`].
pub async fn set_retention_policy(
    pool: &PgPool,
    org_id: Uuid,
    policy: &RetentionPolicy,
) -> Result<(), PdmError> {
    if policy.mode.needs_keep()
        && !(RETENTION_KEEP_MIN..=RETENTION_KEEP_MAX).contains(&policy.keep)
    {
        return Err(PdmError::Validation(format!(
            "keep must be from {} to {}",
            RETENTION_KEEP_MIN, RETENTION_KEEP_MAX
        )));
    }
    let value = serde_json::json!({ "mode": policy.mode.as_str(), "keep": policy.keep });
    sqlx::query(
        "UPDATE organizations
            SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{retention}', $1, true)
          WHERE id = $2",
    )
    .bind(value)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// What an organization's vault holds, and how much of it nothing references anymore.
#[derive(Debug, Clone, Serialize)]
pub struct StorageUsage {
    /// Stored files (content-addressed blobs).
    pub blobs: i64,
    /// Their bytes.
    pub bytes: i64,
    /// Versions of all the organization's items.
    pub versions: i64,
    /// Blobs no version, preview, derived file or manufacturing record names anymore.
    pub unreferenced_blobs: i64,
    /// The bytes of those blobs: what a pruning frees.
    pub unreferenced_bytes: i64,
}

/// The SQL of the blobs of one organization that nothing references anymore: by blob id, or by
/// SHA-256 in any column that can name stored content. Every such column is checked, so a blob a
/// newer feature might name is never reported.
fn unreferenced_blobs_sql() -> &'static str {
    "SELECT b.id AS blob_id, b.sha256, b.storage_key, b.size_bytes
       FROM file_blobs b
      WHERE b.org_id = $1
        AND NOT EXISTS (SELECT 1 FROM file_versions v WHERE v.blob_id = b.id)
        AND NOT EXISTS (SELECT 1 FROM tool_documents d WHERE d.blob_id = b.id)
        AND NOT EXISTS (SELECT 1 FROM file_versions v
                         WHERE v.thumbnail_sha256 = b.sha256
                            OR v.model_sha256 = b.sha256
                            OR v.derived_step_sha256 = b.sha256
                            OR v.derived_solidcraft_sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM item_outputs o WHERE o.sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM release_documents d WHERE d.sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM print_jobs p WHERE p.machine_file_sha = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM nc_programs p WHERE p.gcode_sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM nc_program_pulls p WHERE p.sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM nc_program_inputs p WHERE p.sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM nc_program_floor_edits e
                         WHERE e.sha256_before = b.sha256 OR e.sha256_after = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM cam_project_events e WHERE e.sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM flat_pattern_artifacts a WHERE a.sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM laser_nests n WHERE n.manifest_sha = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM laser_nest_parts p WHERE p.dxf_sha = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM laser_nest_sheets s
                         WHERE s.dxf_sha = b.sha256 OR s.preview_sha = b.sha256
                            OR s.solver_input_sha = b.sha256 OR s.solver_output_sha = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM org_branding_assets a WHERE a.sha256 = b.sha256)
        AND NOT EXISTS (SELECT 1 FROM sheet_metal_specs s WHERE s.flat_pattern_sha = b.sha256)"
}

/// One blob a pruning would delete, with the storage key the object store holds it under.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct PrunedBlob {
    pub blob_id: Uuid,
    pub sha256: String,
    pub storage_key: String,
    pub size_bytes: i64,
}

/// What the vault holds, and how much of it nothing references anymore.
pub async fn storage_usage(pool: &PgPool, org_id: Uuid) -> Result<StorageUsage, PdmError> {
    let (blobs, bytes): (i64, Option<i64>) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(size_bytes), 0)::bigint FROM file_blobs WHERE org_id = $1",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    let versions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM file_versions v
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
          WHERE i.org_id = $1",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    let unreferenced: Vec<PrunedBlob> = sqlx::query_as(unreferenced_blobs_sql())
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(StorageUsage {
        blobs,
        bytes: bytes.unwrap_or(0),
        versions,
        unreferenced_blobs: unreferenced.len() as i64,
        unreferenced_bytes: unreferenced.iter().map(|b| b.size_bytes).sum(),
    })
}

/// One version a pruning removes, with its item.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct PrunedVersion {
    pub version_id: Uuid,
    pub item_id: Uuid,
    pub part_number: String,
    pub seq: i32,
    pub committed_at: DateTime<Utc>,
}

/// What a pruning run removed, or would remove (`dry_run`).
#[derive(Debug, Clone, Serialize)]
pub struct PruneOutcome {
    pub dry_run: bool,
    pub mode: RetentionMode,
    pub keep: i32,
    /// The versions the run removed, or would remove.
    pub versions: Vec<PrunedVersion>,
    /// The blobs the run deleted, or would delete: the unreferenced ones, the ones the version
    /// removal freed included.
    pub blobs: Vec<PrunedBlob>,
    /// The bytes of those blobs.
    pub bytes_freed: i64,
}

/// Prunes the organization's versions by its retention policy, then deletes the blobs nothing
/// references anymore.
///
/// Never removed: a released version, the head of an item, a version a surviving version uses,
/// one a manufacturing record pins (an NC program, a nest, a flat pattern, a CAM event, a sheet
/// metal spec) or one an open checkout points at. The version removal and the blob rows go in one
/// transaction; the deferred foreign keys of the references are the last net: a plan that would
/// break one fails the commit and removes nothing. A dry run works out the same plan and rolls
/// its transaction back. The storage objects of the deleted blobs are the caller's to delete.
pub async fn prune_retention(
    pool: &PgPool,
    org_id: Uuid,
    dry_run: bool,
) -> Result<PruneOutcome, PdmError> {
    let policy = get_retention_policy(pool, org_id).await?;
    let empty = || PruneOutcome {
        dry_run,
        mode: policy.mode,
        keep: policy.keep,
        versions: vec![],
        blobs: vec![],
        bytes_freed: 0,
    };
    if policy.mode == RetentionMode::All {
        return Ok(empty());
    }
    // Every version of the organization, newest first within each item.
    let versions: Vec<(Uuid, Uuid, String, i32, DateTime<Utc>)> = sqlx::query_as(
        "SELECT v.id, f.item_id, i.part_number, v.seq, v.committed_at
           FROM file_versions v
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
          WHERE i.org_id = $1
          ORDER BY f.item_id, v.seq DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    // The released versions: never removed.
    let released: std::collections::HashSet<Uuid> = sqlx::query_scalar(
        "SELECT r.version_id FROM file_revisions r
           JOIN items i ON i.id = r.item_id
          WHERE i.org_id = $1",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?
    .into_iter()
    .collect();
    // Keep: the released ones, and the last `keep` of every item (the head included).
    let mut keep: std::collections::HashSet<Uuid> = released.clone();
    let mut per_item = 0;
    let mut current_item: Option<Uuid> = None;
    for (version_id, item_id, _, _, _) in &versions {
        if current_item.as_ref() != Some(item_id) {
            current_item = Some(*item_id);
            per_item = 0;
        }
        per_item += 1;
        if per_item <= policy.keep.max(RETENTION_KEEP_MIN) as usize {
            keep.insert(*version_id);
        }
    }
    // Protected: what the kept versions use, what manufacturing pins, what an open checkout
    // points at.
    let keep_list: Vec<Uuid> = keep.iter().copied().collect();
    let mut protected: std::collections::HashSet<Uuid> = keep.clone();
    // Close the keep-set under version_references. One hop is not enough: a kept
    // assembly's child can itself use an older version, and that grandchild is
    // still named by a surviving row. The deferred foreign key would otherwise
    // reject the whole prune.
    let referenced: Vec<Uuid> = sqlx::query_scalar(
        "WITH RECURSIVE used AS (
             SELECT unnest($1::uuid[]) AS id
             UNION
             SELECT vr.to_version_id
               FROM version_references vr
               JOIN used ON vr.from_version_id = used.id
         )
         SELECT id FROM used",
    )
    .bind(&keep_list)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    protected.extend(referenced);
    // A release PDF keeps the drawing version it was made from.
    let pinned: Vec<Uuid> = sqlx::query_scalar(
        "SELECT file_version_id FROM nc_programs WHERE org_id = $1 AND file_version_id IS NOT NULL
         UNION
         SELECT file_version_id FROM flat_pattern_artifacts WHERE org_id = $1
         UNION
         SELECT file_version_id FROM laser_nest_parts WHERE org_id = $1
         UNION
         SELECT file_version_id FROM cam_project_events WHERE org_id = $1
         UNION
         SELECT file_version_id FROM sheet_metal_specs WHERE org_id = $1 AND file_version_id IS NOT NULL
         UNION
         SELECT i.file_version_id FROM nc_program_inputs i
           JOIN nc_programs p ON p.id = i.nc_program_id
          WHERE p.org_id = $1
         UNION
         SELECT release_version_id FROM approval_requests WHERE org_id = $1 AND release_version_id IS NOT NULL
         UNION
         SELECT version_id FROM release_documents WHERE org_id = $1
         UNION
         SELECT o.source_version_id FROM item_outputs o WHERE o.org_id = $1 AND o.revision_id IS NOT NULL
         UNION
         SELECT file_version_id FROM print_jobs WHERE org_id = $1 AND file_version_id IS NOT NULL
         UNION
         SELECT l.base_version_id FROM file_locks l
           JOIN items li ON li.id = l.item_id
          WHERE li.org_id = $1 AND l.base_version_id IS NOT NULL",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    protected.extend(pinned);
    let candidates: Vec<PrunedVersion> = versions
        .iter()
        .filter(|(version_id, _, _, _, _)| !keep.contains(version_id) && !protected.contains(version_id))
        .map(|(version_id, item_id, part_number, seq, committed_at)| PrunedVersion {
            version_id: *version_id,
            item_id: *item_id,
            part_number: part_number.clone(),
            seq: *seq,
            committed_at: *committed_at,
        })
        .collect();
    let candidate_ids: Vec<Uuid> = candidates.iter().map(|c| c.version_id).collect();
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    if !candidate_ids.is_empty() {
        // The chain links to the removed versions go with them: a surviving version keeps its
        // own identity, it just no longer names a parent that is gone (the foreign key would
        // otherwise refuse the delete).
        sqlx::query("UPDATE file_versions SET base_version_id = NULL WHERE base_version_id = ANY($1)")
            .bind(&candidate_ids)
            .execute(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
        sqlx::query("DELETE FROM file_versions WHERE id = ANY($1)")
            .bind(&candidate_ids)
            .execute(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    }
    // The blobs nothing references anymore, in the state the run leaves (or would leave).
    let blobs: Vec<PrunedBlob> = sqlx::query_as(unreferenced_blobs_sql())
        .bind(org_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    if dry_run {
        tx.rollback().await.map_err(PdmError::Db)?;
    } else {
        let blob_ids: Vec<Uuid> = blobs.iter().map(|b| b.blob_id).collect();
        if !blob_ids.is_empty() {
            sqlx::query("DELETE FROM file_blobs WHERE id = ANY($1)")
                .bind(&blob_ids)
                .execute(&mut *tx)
                .await
                .map_err(PdmError::Db)?;
        }
        tx.commit().await.map_err(PdmError::Db)?;
    }
    Ok(PruneOutcome {
        dry_run,
        mode: policy.mode,
        keep: policy.keep,
        versions: candidates,
        bytes_freed: blobs.iter().map(|b| b.size_bytes).sum(),
        blobs,
    })
}

/// The converted STEP of a version, if the `cad.convert` job stored one.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DerivedStep {
    pub sha256: String,
    pub size_bytes: i64,
}

pub async fn get_derived_step(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<Option<DerivedStep>, PdmError> {
    sqlx::query_as::<_, DerivedStep>(
        "SELECT derived_step_sha256 AS sha256, derived_step_size_bytes AS size_bytes FROM file_versions
          WHERE id = $1 AND derived_step_sha256 IS NOT NULL",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct VersionSource {
    pub item_id: Uuid,
    pub filename: String,
    pub seq: i32,
    pub native_format: String,
}

/// Tenant-scoped source lookup for artifact creation and download.
pub async fn version_source(
    pool: &PgPool,
    org: Uuid,
    version_id: Uuid,
) -> Result<Option<VersionSource>, PdmError> {
    let mut source: Option<VersionSource> = sqlx::query_as("SELECT f.item_id, f.filename, v.seq, v.native_format FROM file_versions v JOIN files f ON f.id = v.file_id JOIN items i ON i.id = f.item_id WHERE v.id = $1 AND i.org_id = $2")
        .bind(version_id).bind(org).fetch_optional(pool).await.map_err(PdmError::Db)?;
    if let Some(s) = &mut source {
        s.filename = pdm_core::version_filename(&s.filename, &s.native_format);
    }
    Ok(source)
}

#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct SolidcraftArtifact {
    pub sha256: Option<String>,
    pub size_bytes: Option<i64>,
    pub error: Option<String>,
    pub job_id: Option<Uuid>,
}

pub async fn get_solidcraft_artifact(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<SolidcraftArtifact, PdmError> {
    sqlx::query_as("SELECT derived_solidcraft_sha256 AS sha256, derived_solidcraft_size_bytes AS size_bytes, derived_solidcraft_error AS error, derived_solidcraft_job_id AS job_id FROM file_versions WHERE id = $1")
        .bind(version_id).fetch_one(pool).await.map_err(PdmError::Db)
}

/// Row locking makes repeated/concurrent clicks reuse the same active job.
pub async fn queue_solidcraft_conversion(
    pool: &PgPool,
    org: Uuid,
    version_id: Uuid,
    source: &VersionSource,
) -> Result<(), PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    enqueue_solidcraft_conversion(&mut tx, org, version_id, source, false).await?;
    tx.commit().await.map_err(PdmError::Db)
}

async fn enqueue_solidcraft_conversion(
    conn: &mut sqlx::PgConnection,
    org: Uuid,
    version_id: Uuid,
    source: &VersionSource,
    router: bool,
) -> Result<(), PdmError> {
    let ready: Option<String> = sqlx::query_scalar(
        "SELECT derived_solidcraft_sha256 FROM file_versions WHERE id = $1 FOR UPDATE",
    )
    .bind(version_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    let active: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM jobs WHERE org_id = $1 AND kind = 'cad.solidcraft' AND payload->>'version_id' = $2 AND status IN ('queued', 'running'))")
        .bind(org).bind(version_id.to_string()).fetch_one(&mut *conn).await.map_err(PdmError::Db)?;
    if ready.is_none() && !active {
        // The converter is recorded so the Tasks menu can name a Dutchman run as such.
        let converter = match pdm_core::sc_converter(&source.filename).filter(|_| !router) {
            Some(pdm_core::ScConverter::Dutchman) => "dutchman",
            _ => "solidcraft-cli",
        };
        let payload = serde_json::json!({"version_id":version_id,"item_id":source.item_id,"filename":source.filename,"converter":converter,"router":router});
        let job_id: Uuid = sqlx::query_scalar("INSERT INTO jobs (org_id, kind, payload, max_attempts) VALUES ($1, 'cad.solidcraft', $2, 2) RETURNING id")
            .bind(org).bind(payload).fetch_one(&mut *conn).await.map_err(PdmError::Db)?;
        sqlx::query("UPDATE file_versions SET derived_solidcraft_job_id = $2, derived_solidcraft_error = NULL WHERE id = $1")
            .bind(version_id).bind(job_id).execute(&mut *conn).await.map_err(PdmError::Db)?;
    }
    Ok(())
}

/// Check in the STEP and enqueue the first router job together, so a queue
/// failure cannot leave a committed revision that the caller would retry.
#[allow(clippy::too_many_arguments)]
pub async fn checkin_onshape_router(
    pool: &PgPool,
    org: Uuid,
    file: &FileRecord,
    blob_id: Uuid,
    author_id: Uuid,
    commit_message: &str,
    filename: &str,
) -> Result<FileVersion, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let changed = sqlx::query("UPDATE items SET onshape_router_part = true WHERE id = $1 AND org_id = $2")
        .bind(file.item_id).bind(org).execute(&mut *tx).await.map_err(PdmError::Db)?;
    if changed.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("item {}", file.item_id)));
    }
    let previous_head: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM file_versions WHERE file_id = $1 ORDER BY seq DESC LIMIT 1",
    )
    .bind(file.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let version = insert_version(
        &mut tx, file.id, blob_id, author_id, commit_message, previous_head, "step", false,
    )
    .await?;
    sqlx::query(
        "INSERT INTO sheet_metal_specs (org_id, item_id)
         SELECT $1, $2 WHERE NOT EXISTS (
             SELECT 1 FROM sheet_metal_specs WHERE org_id = $1 AND item_id = $2
         )",
    )
    .bind(org).bind(file.item_id).execute(&mut *tx).await.map_err(PdmError::Db)?;
    sqlx::query(
        "UPDATE sheet_metal_specs SET flat_pattern_sha = NULL, updated_at = now()
         WHERE org_id = $1 AND item_id = $2 AND flat_pattern_sha IS NOT NULL",
    )
    .bind(org).bind(file.item_id).execute(&mut *tx).await.map_err(PdmError::Db)?;
    if let Some(old_head) = previous_head {
        stale_nests_for_version(&mut tx, org, old_head, "a new Onshape version was checked in").await?;
    }
    let source = VersionSource {
        item_id: file.item_id,
        filename: filename.to_owned(),
        seq: version.seq,
        native_format: version.native_format.clone(),
    };
    enqueue_solidcraft_conversion(&mut tx, org, version.id, &source, true).await?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(version)
}

/// Mark (or unmark) an existing item as an Onshape router part. Marking
/// queues the head version's conversion (which chains the flat pattern) or,
/// when the design is already converted, the flat-pattern job itself.
/// Returns the flat-pattern job id when one was queued. Unmarking only
/// clears the flag; the item's flat pattern is left as it is.
pub async fn set_onshape_router_part(
    pool: &PgPool,
    org: Uuid,
    item_id: Uuid,
) -> Result<Option<Uuid>, PdmError> {
    // The head version's source, read before the lock: the conversion
    // enqueue needs the filename, and a refusal there must not leave the
    // flag set.
    let head_id = match get_file(pool, item_id).await? {
        Some(file) => get_head_version(pool, file.id)
            .await?
            .map(|v| v.id),
        None => None,
    };
    let source = match head_id {
        Some(id) => version_source(pool, org, id).await?,
        None => None,
    };
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let changed = sqlx::query("UPDATE items SET onshape_router_part = true WHERE id = $1 AND org_id = $2")
        .bind(item_id)
        .bind(org)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    if changed.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    }
    if let Some(source) = source
        && source.item_id == item_id
        && let Some(head_id) = head_id
    {
        let derived: Option<String> = sqlx::query_scalar(
            "SELECT derived_solidcraft_sha256 FROM file_versions WHERE id = $1",
        )
        .bind(head_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        if derived.is_some() {
            // The design is converted: queue the flat pattern, unless one
            // for this version is already under way.
            let active: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM jobs WHERE org_id = $1 AND kind = 'sheet.flat-pattern' \
                 AND payload->>'version_id' = $2 AND status IN ('queued', 'running') \
                 ORDER BY created_at LIMIT 1",
            )
            .bind(org)
            .bind(head_id.to_string())
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
            if active.is_none() {
                let job_id: Uuid = sqlx::query_scalar(
                    "INSERT INTO jobs (org_id, kind, payload) VALUES ($1, 'sheet.flat-pattern', $2) \
                     RETURNING id",
                )
                .bind(org)
                .bind(serde_json::json!({
                    "version_id": head_id,
                    "item_id": item_id,
                    "filename": source.filename,
                    "router": true,
                }))
                .fetch_one(&mut *tx)
                .await
                .map_err(PdmError::Db)?;
                tx.commit().await.map_err(PdmError::Db)?;
                return Ok(Some(job_id));
            }
            tx.commit().await.map_err(PdmError::Db)?;
            return Ok(active);
        }
        enqueue_solidcraft_conversion(&mut tx, org, head_id, &source, true).await?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(None)
}

/// Clear the Onshape router-part flag. The item's flat pattern is left as it
/// is; only the flag goes.
pub async fn clear_onshape_router_part(pool: &PgPool, org: Uuid, item_id: Uuid) -> Result<(), PdmError> {
    let changed = sqlx::query("UPDATE items SET onshape_router_part = false WHERE id = $1 AND org_id = $2")
        .bind(item_id)
        .bind(org)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if changed.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    }
    Ok(())
}

/// Router jobs can finish out of order. Keep the item attachment on the head
/// while each version retains its own artifact.
pub async fn attach_onshape_router_pattern(
    pool: &PgPool,
    org: Uuid,
    item: Uuid,
    version: Uuid,
    sha: &str,
) -> Result<(), PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query("SELECT id FROM items WHERE id = $1 AND org_id = $2 FOR UPDATE")
        .bind(item).bind(org).fetch_one(&mut *tx).await.map_err(PdmError::Db)?;
    sqlx::query(
        "UPDATE sheet_metal_specs SET flat_pattern_sha = $4, updated_at = now()
         WHERE id = (
             SELECT id FROM sheet_metal_specs WHERE org_id = $1 AND item_id = $2
             ORDER BY created_at DESC LIMIT 1
         ) AND $3 = (
             SELECT v.id FROM file_versions v JOIN files f ON f.id = v.file_id
             WHERE f.item_id = $2 ORDER BY v.seq DESC LIMIT 1
         )",
    )
    .bind(org).bind(item).bind(version).bind(sha)
    .execute(&mut *tx).await.map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)
}

pub async fn is_onshape_router_part(pool: &PgPool, org: Uuid, item_id: Uuid) -> Result<bool, PdmError> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM items WHERE id = $1 AND org_id = $2 AND onshape_router_part)")
        .bind(item_id).bind(org).fetch_one(pool).await.map_err(PdmError::Db)
}

pub async fn nest_includes_onshape_router_part(pool: &PgPool, org: Uuid, nest_id: Uuid) -> Result<bool, PdmError> {
    sqlx::query_scalar(
        "SELECT EXISTS (
            SELECT 1 FROM laser_nest_parts p JOIN items i ON i.id = p.item_id AND i.org_id = p.org_id
            WHERE p.nest_id = $1 AND p.org_id = $2 AND i.onshape_router_part
        )",
    )
    .bind(nest_id).bind(org).fetch_one(pool).await.map_err(PdmError::Db)
}

pub async fn store_solidcraft_artifact(
    pool: &PgPool,
    version_id: Uuid,
    job: &Job,
    sha: &str,
    size: i64,
    router_source: Option<&VersionSource>,
) -> Result<(), PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let changed = sqlx::query("UPDATE file_versions SET derived_solidcraft_sha256 = $3, derived_solidcraft_size_bytes = $4, derived_solidcraft_error = NULL WHERE id = $1 AND derived_solidcraft_job_id = $2")
        .bind(version_id).bind(job.id).bind(sha).bind(size).execute(&mut *tx).await.map_err(PdmError::Db)?;
    if changed.rows_affected() != 1 {
        return Err(PdmError::Conflict("conversion was superseded".into()));
    }
    if let Some(source) = router_source {
        let follow_up = serde_json::json!({
            "version_id": version_id,
            "item_id": source.item_id,
            "filename": source.filename,
            "router": true,
            "conversion_job_id": job.id,
        });
        // The version row above serializes retries of the same conversion.
        sqlx::query(
            "INSERT INTO jobs (org_id, kind, payload)
             SELECT $1, 'sheet.flat-pattern', $2 WHERE NOT EXISTS (
                 SELECT 1 FROM jobs WHERE org_id = $1 AND kind = 'sheet.flat-pattern'
                 AND payload->>'conversion_job_id' = $3
             )",
        )
        .bind(job.org_id).bind(follow_up).bind(job.id.to_string())
        .execute(&mut *tx).await.map_err(PdmError::Db)?;
    }
    tx.commit().await.map_err(PdmError::Db)
}

pub async fn queue_preview_render(
    pool: &PgPool,
    org: Uuid,
    version_id: Uuid,
    source: &VersionSource,
) -> Result<Job, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let _: Uuid = sqlx::query_scalar("SELECT id FROM file_versions WHERE id = $1 FOR UPDATE")
        .bind(version_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let pending: Option<Job> = sqlx::query_as(&format!("SELECT {JOB_COLS} FROM jobs WHERE org_id = $1 AND kind = 'preview.render' AND payload->>'version_id' = $2 AND status IN ('queued', 'running') ORDER BY created_at DESC LIMIT 1"))
        .bind(org).bind(version_id.to_string()).fetch_optional(&mut *tx).await.map_err(PdmError::Db)?;
    let job = match pending {
        Some(job) => job,
        None => {
            let payload = serde_json::json!({"version_id":version_id,"item_id":source.item_id,"filename":source.filename});
            sqlx::query_as(&format!("INSERT INTO jobs (org_id, kind, payload) VALUES ($1, 'preview.render', $2) RETURNING {JOB_COLS}"))
                .bind(org).bind(payload).fetch_one(&mut *tx).await.map_err(PdmError::Db)?
        }
    };
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(job)
}

/// Queue the `preview.model` job for a version (the interactive 3D model export),
/// reusing a queued or running one for the same version instead of stacking.
pub async fn queue_preview_model(
    pool: &PgPool,
    org: Uuid,
    version_id: Uuid,
    source: &VersionSource,
) -> Result<Job, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let _: Uuid = sqlx::query_scalar("SELECT id FROM file_versions WHERE id = $1 FOR UPDATE")
        .bind(version_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let pending: Option<Job> = sqlx::query_as(&format!("SELECT {JOB_COLS} FROM jobs WHERE org_id = $1 AND kind = 'preview.model' AND payload->>'version_id' = $2 AND status IN ('queued', 'running') ORDER BY created_at DESC LIMIT 1"))
        .bind(org).bind(version_id.to_string()).fetch_optional(&mut *tx).await.map_err(PdmError::Db)?;
    let job = match pending {
        Some(job) => job,
        None => {
            let payload = serde_json::json!({"version_id":version_id,"item_id":source.item_id,"filename":source.filename});
            sqlx::query_as(&format!("INSERT INTO jobs (org_id, kind, payload) VALUES ($1, 'preview.model', $2) RETURNING {JOB_COLS}"))
                .bind(org).bind(payload).fetch_one(&mut *tx).await.map_err(PdmError::Db)?
        }
    };
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(job)
}

/// Record a converted STEP (content-addressed blob) on a version.
pub async fn store_derived_step(
    pool: &PgPool,
    version_id: Uuid,
    sha256: &str,
    size_bytes: i64,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE file_versions SET derived_step_sha256 = $2, derived_step_size_bytes = $3 WHERE id = $1",
    )
    .bind(version_id)
    .bind(sha256)
    .bind(size_bytes)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Record why a version has no thumbnail (the CLI could not open or convert the
/// file), so the portal shows the reason instead of an indefinitely-pending state.
pub async fn store_thumbnail_error(
    pool: &PgPool,
    version_id: Uuid,
    error: &str,
) -> Result<(), PdmError> {
    sqlx::query("UPDATE file_versions SET thumbnail_error = $2 WHERE id = $1")
        .bind(version_id)
        .bind(error)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

/// Record a rendered thumbnail (content-addressed PNG blob) on a version.
pub async fn store_thumbnail(
    pool: &PgPool,
    version_id: Uuid,
    sha256: &str,
    size_bytes: i64,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE file_versions SET thumbnail_sha256 = $2, thumbnail_size_bytes = $3, thumbnail_error = NULL WHERE id = $1",
    )
    .bind(version_id)
    .bind(sha256)
    .bind(size_bytes)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Record an exported 3D model (content-addressed OBJ blob) on a version,
/// clearing any earlier `model_error`. The model and the thumbnail are separate
/// deliverables: this never touches the `thumbnail_*` columns.
pub async fn store_model(
    pool: &PgPool,
    version_id: Uuid,
    sha256: &str,
    size_bytes: i64,
    format: &str,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE file_versions SET model_sha256 = $2, model_size_bytes = $3, model_format = $4, model_error = NULL WHERE id = $1",
    )
    .bind(version_id)
    .bind(sha256)
    .bind(size_bytes)
    .bind(format)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Record why a version has no 3D model (the CLI could not open or export the
/// file), so the portal shows the reason instead of an indefinitely-pending
/// viewer.
pub async fn store_model_error(
    pool: &PgPool,
    version_id: Uuid,
    error: &str,
) -> Result<(), PdmError> {
    sqlx::query("UPDATE file_versions SET model_error = $2 WHERE id = $1")
        .bind(version_id)
        .bind(error)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

// ── Locks ────────────────────────────────────────────────────────────────

/// The lease columns, in the order `FileLock` reads them.
const LOCK_COLUMNS: &str =
    "id, item_id, user_id, workstation, session, base_version_id, acquired_at, lease_expires_at";

/// Take the item's lease for one holder (user, workstation and session), or renew it.
///
/// Returns `None` when another holder has the lease and it is live. The holder that has it renews
/// it: the end moves on, and `acquired_at` and the base stay. An ended lease goes to whoever asks
/// next, with a new start and `base_version_id` as its base. A new holder gets a new row id, so a
/// later release by row id cannot remove the lease of that holder.
pub async fn acquire_lock(
    pool: &PgPool,
    item_id: Uuid,
    user_id: Uuid,
    workstation: &str,
    session: &str,
    base_version_id: Option<Uuid>,
    lease_hours: i64,
) -> Result<Option<FileLock>, PdmError> {
    let lease = Duration::hours(lease_hours);
    // The item row lock is the same one a restore takes before it re-reads the
    // lease, so a checkout and a restore of one item cannot pass each other.
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query("SELECT id FROM items WHERE id = $1 FOR UPDATE")
        .bind(item_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    // `same` is true when the live row is this holder's. In ON CONFLICT ... DO UPDATE,
    // `file_locks.*` is the row as it was, and `EXCLUDED.*` is the row we tried to insert.
    let same = "file_locks.lease_expires_at > now()
                AND file_locks.user_id = EXCLUDED.user_id
                AND file_locks.workstation = EXCLUDED.workstation
                AND file_locks.session = EXCLUDED.session";
    let sql = format!(
        "INSERT INTO file_locks (item_id, user_id, workstation, session, base_version_id, lease_expires_at)
         VALUES ($1, $2, $3, $4, $5, now() + $6)
         ON CONFLICT (item_id) DO UPDATE
           SET id = CASE WHEN {same} THEN file_locks.id ELSE gen_random_uuid() END,
               acquired_at = CASE WHEN {same} THEN file_locks.acquired_at ELSE now() END,
               base_version_id = CASE WHEN {same} THEN file_locks.base_version_id
                                      ELSE EXCLUDED.base_version_id END,
               user_id = EXCLUDED.user_id,
               workstation = EXCLUDED.workstation,
               session = EXCLUDED.session,
               lease_expires_at = EXCLUDED.lease_expires_at
           WHERE file_locks.lease_expires_at <= now()
              OR (file_locks.user_id = EXCLUDED.user_id
                  AND file_locks.workstation = EXCLUDED.workstation
                  AND file_locks.session = EXCLUDED.session)
         RETURNING {LOCK_COLUMNS}"
    );
    let row = sqlx::query_as::<_, FileLock>(&sql)
        .bind(item_id)
        .bind(user_id)
        .bind(workstation)
        .bind(session)
        .bind(base_version_id)
        .bind(lease)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(row)
}

/// The live lease on the item, if any.
pub async fn get_lock(pool: &PgPool, item_id: Uuid) -> Result<Option<FileLock>, PdmError> {
    sqlx::query_as::<_, FileLock>(&format!(
        "SELECT {LOCK_COLUMNS} FROM file_locks WHERE item_id = $1 AND lease_expires_at > now()"
    ))
    .bind(item_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Who holds a live lease, for a refusal that names them.
#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct LeaseHolder {
    pub item_id: Uuid,
    pub user_id: Uuid,
    pub display_name: String,
    pub email: String,
    pub workstation: String,
    pub session: String,
    pub acquired_at: DateTime<Utc>,
    pub lease_expires_at: DateTime<Utc>,
}

pub async fn get_lease_holder(pool: &PgPool, item_id: Uuid) -> Result<Option<LeaseHolder>, PdmError> {
    sqlx::query_as::<_, LeaseHolder>(
        "SELECT l.item_id, l.user_id, u.display_name, u.email, l.workstation, l.session,
                l.acquired_at, l.lease_expires_at
             FROM file_locks l JOIN users u ON u.id = l.user_id
             WHERE l.item_id = $1 AND l.lease_expires_at > now()",
    )
    .bind(item_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Delete one lease row by its id. Returns false when the row is gone already. A lease that another
/// holder took meanwhile has a new row id, so it stays.
pub async fn delete_lock(pool: &PgPool, lock_id: Uuid) -> Result<bool, PdmError> {
    let result = sqlx::query("DELETE FROM file_locks WHERE id = $1")
        .bind(lock_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(result.rows_affected() > 0)
}

// ── Audit ────────────────────────────────────────────────────────────────

/// The item an audit event is about: its object for an `item` event, else the
/// detail's `item_id` (approval events name their item there). Background job
/// rows are left out: the activity feeds do not show them.
fn audit_item_id(
    object_type: &str,
    object_id: Option<Uuid>,
    detail: Option<&serde_json::Value>,
) -> Option<Uuid> {
    match object_type {
        "item" => object_id,
        "job" => None,
        _ => detail
            .and_then(|d| d.get("item_id"))
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok()),
    }
}

/// The UUID that an audit detail holds under `key`, when it holds a valid one.
fn audit_detail_uuid(detail: Option<&serde_json::Value>, key: &str) -> Option<Uuid> {
    detail
        .and_then(|d| d.get(key))
        .and_then(|v| v.as_str())
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// The item that a production job or a print job makes, read from its row.
async fn job_item(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    object_type: &str,
    object_id: Option<Uuid>,
) -> Result<Option<Uuid>, PdmError> {
    let Some(id) = object_id else {
        return Ok(None);
    };
    let sql = match object_type {
        "production_job" => {
            "SELECT n.item_id FROM production_jobs pj
               JOIN nc_programs n ON n.id = pj.nc_program_id
              WHERE pj.id = $1 AND pj.org_id = $2"
        }
        "print_job" => "SELECT item_id FROM print_jobs WHERE id = $1 AND org_id = $2",
        _ => return Ok(None),
    };
    let found = sqlx::query_scalar::<_, Option<Uuid>>(sql)
        .bind(id)
        .bind(org_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(PdmError::Db)?;
    Ok(found.flatten())
}

/// The project of one row, found by a query that takes the row id and the organization.
async fn project_of_row(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    sql: &str,
    id: Uuid,
) -> Result<Option<Uuid>, PdmError> {
    sqlx::query_scalar::<_, Uuid>(sql)
        .bind(id)
        .bind(org_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(PdmError::Db)
}

/// The item and project ids that an audit detail lacks, found from the event's object and
/// detail. Each id is returned under its detail key, and only when it is found.
async fn audit_item_and_project(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    object_type: &str,
    object_id: Option<Uuid>,
    detail: Option<&serde_json::Value>,
) -> Result<Vec<(&'static str, Uuid)>, PdmError> {
    let mut added = Vec::new();
    let mut item = audit_detail_uuid(detail, "item_id");
    if item.is_none() {
        item = job_item(&mut *conn, org_id, object_type, object_id).await?;
        if let Some(id) = item {
            added.push(("item_id", id));
        }
    }
    if audit_detail_uuid(detail, "project_id").is_none() {
        let project =
            if object_type == "project" {
                object_id
            } else {
                let item_candidate = if object_type == "item" {
                    object_id.or(item)
                } else {
                    item
                };
                let from_item = match item_candidate {
                    Some(id) => {
                        project_of_row(
                            &mut *conn,
                            org_id,
                            "SELECT project_id FROM items WHERE id = $1 AND org_id = $2",
                            id,
                        )
                        .await?
                    }
                    None => None,
                };
                match from_item {
                    Some(found) => Some(found),
                    None => {
                        let nest = if object_type == "laser_nest" {
                            object_id
                        } else {
                            audit_detail_uuid(detail, "nest_id")
                        };
                        match nest {
                            Some(id) => project_of_row(
                                &mut *conn,
                                org_id,
                                "SELECT project_id FROM laser_nests WHERE id = $1 AND org_id = $2",
                                id,
                            )
                            .await?,
                            None => None,
                        }
                    }
                }
            };
        if let Some(id) = project {
            added.push(("project_id", id));
        }
    }
    Ok(added)
}

/// Adds the item and the project to an audit detail that names neither, so the change feed can
/// filter by project. Job rows (object type `job`) are left out. A detail that is not a JSON
/// object is left as it is, and so is a detail whose lookup fails: outside a transaction the
/// event still records. Inside one, the failed lookup aborts it (see [`record_audit_in`]).
async fn with_item_and_project(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    object_type: &str,
    object_id: Option<Uuid>,
    detail: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    if object_type == "job" || !detail.as_ref().is_none_or(|d| d.is_object()) {
        return detail;
    }
    let lookup =
        audit_item_and_project(&mut *conn, org_id, object_type, object_id, detail.as_ref());
    let added = match lookup.await {
        Ok(added) => added,
        Err(e) => {
            tracing::warn!(
                error = %e,
                object_type,
                "audit event recorded without its item or project"
            );
            return detail;
        }
    };
    if added.is_empty() {
        return detail;
    }
    let mut map = match detail {
        Some(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    for (key, id) in added {
        map.insert(key.into(), serde_json::Value::String(id.to_string()));
    }
    Some(serde_json::Value::Object(map))
}

/// Adds the item's part number to an audit detail that names an item but not its part
/// number, so the activity feed can name the part. A detail that already has one, a
/// detail that is not an object, and an item that does not exist in `org_id` are left
/// as they are. A failed lookup leaves the detail as it is too: outside a transaction the event
/// still records. Inside one, the failed lookup aborts it (see [`record_audit_in`]).
async fn with_part_number(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    object_type: &str,
    object_id: Option<Uuid>,
    detail: Option<serde_json::Value>,
) -> Option<serde_json::Value> {
    let has_part_number = detail
        .as_ref()
        .and_then(|d| d.get("part_number"))
        .is_some_and(|v| !v.is_null());
    let is_object = detail.as_ref().is_none_or(|d| d.is_object());
    let Some(item_id) = audit_item_id(object_type, object_id, detail.as_ref()) else {
        return detail;
    };
    if has_part_number || !is_object {
        return detail;
    }
    let part_number: Option<String> = match sqlx::query_scalar(
        "SELECT part_number FROM items WHERE id = $1 AND org_id = $2",
    )
    .bind(item_id)
    .bind(org_id)
    .fetch_optional(&mut *conn)
    .await
    {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(error = %e, %item_id, "audit event recorded without its part number");
            return detail;
        }
    };
    let Some(part_number) = part_number else {
        return detail;
    };
    let mut map = match detail {
        Some(serde_json::Value::Object(m)) => m,
        _ => serde_json::Map::new(),
    };
    map.insert("part_number".into(), serde_json::Value::String(part_number));
    Some(serde_json::Value::Object(map))
}

/// Records an audit event. An event about an item also gets the item's part number in its
/// detail (see [`with_part_number`]).
#[allow(clippy::too_many_arguments)]
pub async fn record_audit(
    pool: &PgPool,
    org_id: Uuid,
    actor_id: Option<Uuid>,
    agent_id: &str,
    action: &str,
    object_type: &str,
    object_id: Option<Uuid>,
    detail: Option<serde_json::Value>,
) -> Result<AuditEvent, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let event = insert_audit_in(
        &mut conn,
        org_id,
        actor_id,
        agent_id,
        action,
        object_type,
        object_id,
        detail,
    )
    .await?;
    notify_audit(&mut conn, &event).await;
    Ok(event)
}

/// Records an audit event inside the caller's transaction `tx`, with its hint. Postgres sends
/// the hint at the commit, and drops the row and the hint on a rollback. Any failure returns an
/// error, so the caller's change rolls back with its event. A failed lookup of the item or the
/// project aborts the transaction too, so the insert then fails.
#[allow(clippy::too_many_arguments)]
async fn record_audit_in(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
    actor_id: Option<Uuid>,
    agent_id: &str,
    action: &str,
    object_type: &str,
    object_id: Option<Uuid>,
    detail: Option<serde_json::Value>,
) -> Result<AuditEvent, PdmError> {
    let event = insert_audit_in(
        &mut *tx,
        org_id,
        actor_id,
        agent_id,
        action,
        object_type,
        object_id,
        detail,
    )
    .await?;
    send_audit_hint(&mut *tx, &event).await?;
    Ok(event)
}

/// Writes an audit row on `conn`, without its hint. It adds the item, the project and the part
/// number to the detail, and it sets `at` with `clock_timestamp()`, because `now()` is the start
/// of the transaction, which can be before a lock wait. Then `at` follows the same order as `id`.
#[allow(clippy::too_many_arguments)]
async fn insert_audit_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    actor_id: Option<Uuid>,
    agent_id: &str,
    action: &str,
    object_type: &str,
    object_id: Option<Uuid>,
    detail: Option<serde_json::Value>,
) -> Result<AuditEvent, PdmError> {
    let detail = with_item_and_project(&mut *conn, org_id, object_type, object_id, detail).await;
    let detail = with_part_number(&mut *conn, org_id, object_type, object_id, detail).await;
    sqlx::query_as::<_, AuditEvent>(
        "INSERT INTO audit_events (org_id, actor_id, agent_id, action, object_type, object_id, detail, at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp())
         RETURNING id, org_id, actor_id, agent_id, action, object_type, object_id, detail, at",
    )
    .bind(org_id)
    .bind(actor_id)
    .bind(agent_id)
    .bind(action)
    .bind(object_type)
    .bind(object_id)
    .bind(detail)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

/// Postgres channel that carries an [`AuditHint`] for every new audit row. The API listens on it
/// and passes the hints to `GET /events/stream`, so rows written by a separate worker process
/// (`PDM_WORKER=0`) reach the browsers too.
pub const AUDIT_CHANNEL: &str = "pdm_events";

/// What changed, without the details: enough for a client to know what to refetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditHint {
    pub audit_id: i64,
    pub org_id: Uuid,
    pub actor_id: Option<Uuid>,
    pub action: String,
    pub object_type: String,
    pub object_id: Option<Uuid>,
    /// The item or laser nest the change concerns, when the row's detail names one (a job's row
    /// is about the job, but an item page or the nest list wants to know).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nest_id: Option<Uuid>,
    /// The project the change concerns, from the detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
}

impl AuditHint {
    pub fn of(ev: &AuditEvent) -> Self {
        let id_in_detail = |key: &str| {
            ev.detail
                .as_ref()
                .and_then(|d| d.get(key))
                .and_then(|v| v.as_str())
                .and_then(|s| Uuid::parse_str(s).ok())
        };
        Self {
            audit_id: ev.id,
            org_id: ev.org_id,
            actor_id: ev.actor_id,
            action: ev.action.clone(),
            object_type: ev.object_type.clone(),
            object_id: ev.object_id,
            item_id: id_in_detail("item_id"),
            nest_id: id_in_detail("nest_id"),
            project_id: id_in_detail("project_id"),
        }
    }
}

/// Sends the hint of an audit row on `conn`. Inside a transaction an error here must reach the
/// caller, because a failed statement makes Postgres turn the COMMIT into a rollback with no
/// error.
async fn send_audit_hint(conn: &mut sqlx::PgConnection, ev: &AuditEvent) -> Result<(), PdmError> {
    let payload = serde_json::to_string(&AuditHint::of(ev))
        .map_err(|e| PdmError::Internal(format!("audit hint not encoded: {e}")))?;
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(AUDIT_CHANNEL)
        .bind(payload)
        .execute(&mut *conn)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

/// Tell listeners about a new audit row. Best effort: the change and its audit row are saved
/// already, so a failed notification is logged and never fails the caller (clients catch up from
/// `GET /audit?since=` when they reconnect).
async fn notify_audit(conn: &mut sqlx::PgConnection, ev: &AuditEvent) {
    if let Err(e) = send_audit_hint(conn, ev).await {
        tracing::warn!(error = %e, audit_id = ev.id, "audit hint not sent");
    }
}

/// Audit rows after `since` (oldest first, at most `limit`), including background-job rows: what
/// a client missed while it was not connected to `GET /events/stream`. With `project_id`, only
/// the rows whose detail names that project.
pub async fn list_audit_since(
    pool: &PgPool,
    org_id: Uuid,
    since: i64,
    limit: u32,
    project_id: Option<Uuid>,
) -> Result<Vec<AuditEvent>, PdmError> {
    sqlx::query_as::<_, AuditEvent>(
        "SELECT id, org_id, actor_id, agent_id, action, object_type, object_id, detail, at
           FROM audit_events
          WHERE org_id = $1 AND id > $2
            AND ($4::uuid IS NULL OR detail->>'project_id' = $4::text)
          ORDER BY id
          LIMIT $3",
    )
    .bind(org_id)
    .bind(since)
    .bind(i64::from(limit))
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The organization's highest audit row id (0 when it has none): a starting point for
/// `GET /audit?since=`. By id, not time, so a clock step on the host cannot hide rows.
pub async fn last_audit_id(pool: &PgPool, org_id: Uuid) -> Result<i64, PdmError> {
    sqlx::query_scalar("SELECT COALESCE(MAX(id), 0) FROM audit_events WHERE org_id = $1")
        .bind(org_id)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)
}

/// Whether a token still lets its holder in, for a long-lived request that passed the auth check
/// when it started: `false` once it is deleted (signed out), expired, its sign-in ended or its
/// user was deactivated. Reads only; the next ordinary request deletes an ended sign-in.
pub async fn token_still_valid(
    pool: &PgPool,
    token_id: Uuid,
    idle_minutes: i32,
    lifetime_minutes: i32,
) -> Result<bool, PdmError> {
    let ok: Option<bool> = sqlx::query_scalar(
        "SELECT (t.expires_at IS NULL OR t.expires_at > now())
                AND COALESCE(u.active, true)
                AND NOT (t.kind = 'web'
                     AND (($2::int > 0
                           AND COALESCE(t.last_used_at, t.created_at)
                               < now() - make_interval(mins => $2::int))
                       OR ($3::int > 0
                           AND t.created_at < now() - make_interval(mins => $3::int))))
           FROM api_tokens t LEFT JOIN users u ON u.id = t.user_id
          WHERE t.id = $1",
    )
    .bind(token_id)
    .bind(idle_minutes)
    .bind(lifetime_minutes)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(ok.unwrap_or(false))
}

pub async fn list_audit(
    pool: &PgPool,
    org_id: Uuid,
    object_id: Option<Uuid>,
    limit: u32,
) -> Result<Vec<AuditEvent>, PdmError> {
    let sql = format!(
        "SELECT id, org_id, actor_id, agent_id, action, object_type, object_id, detail, at
         FROM audit_events
         WHERE org_id = $1 {}
         ORDER BY at DESC
         LIMIT {}",
        // Background jobs record when they start and finish (for live updates); they stay out of
        // the activity feeds, which list what people did.
        if object_id.is_some() {
            "AND object_id = $2"
        } else {
            "AND object_type <> 'job'"
        },
        limit
    );

    let mut q = sqlx::query_as::<_, AuditEvent>(&sql).bind(org_id);
    if let Some(oid) = object_id {
        q = q.bind(oid);
    }
    q.fetch_all(pool).await.map_err(PdmError::Db)
}

/// Home aggregate: KPIs + recent audit + my approvals + active jobs in one
/// round trip (replaces the dashboard's 5+ separate calls).
pub async fn home_dashboard(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
) -> Result<serde_json::Value, PdmError> {
    let mine_json = serde_json::json!([user_id]);

    let items: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM items
          WHERE org_id = $1 AND archived_at IS NULL AND document_of IS NULL",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let open_checkouts: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM file_locks fl
         JOIN items i ON i.id = fl.item_id
         WHERE i.org_id = $1 AND fl.lease_expires_at > now()",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let open_checkouts_mine: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM file_locks fl
         JOIN items i ON i.id = fl.item_id
         WHERE i.org_id = $1 AND fl.user_id = $2 AND fl.lease_expires_at > now()",
    )
    .bind(org_id)
    .bind(user_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let pending_approvals: i64 = sqlx::query_scalar::<_, i64>(&format!(
        "SELECT count(*)::bigint FROM approval_requests ar
         WHERE ar.org_id = $1 AND ar.status = 'pending' AND {OWN_ITEM_REQUEST}"
    ))
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let pending_approvals_mine: i64 = sqlx::query_scalar::<_, i64>(&format!(
        "SELECT count(*)::bigint FROM approval_requests ar
         WHERE ar.org_id = $1 AND ar.status = 'pending' AND {OWN_ITEM_REQUEST}
           AND (ar.requested_by = $2 OR ar.assignees @> $3::jsonb)"
    ))
    .bind(org_id)
    .bind(user_id)
    .bind(mine_json.clone())
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let released_items: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM items
          WHERE org_id = $1 AND lifecycle_state = 'released' AND document_of IS NULL",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let queued_jobs: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM jobs WHERE org_id = $1 AND status = 'queued'",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let running_jobs: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM jobs WHERE org_id = $1 AND status = 'running'",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let failed_jobs: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM jobs WHERE org_id = $1 AND status = 'failed'",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let storage_bytes: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(sum(size_bytes)::bigint, 0) FROM file_blobs WHERE org_id = $1",
    )
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;

    let recent_audit = list_audit(pool, org_id, None, 10).await?;
    let my_approvals = list_approval_requests(pool, org_id, Some("pending"), Some(user_id), 1, 5)
        .await?
        .items;
    let active_jobs = list_active_jobs(pool, org_id, 10).await?;

    Ok(serde_json::json!({
        "kpis": {
            "items": items,
            "open_checkouts": open_checkouts,
            "open_checkouts_mine": open_checkouts_mine,
            "pending_approvals": pending_approvals,
            "pending_approvals_mine": pending_approvals_mine,
            "released_items": released_items,
            "queued_jobs": queued_jobs,
            "running_jobs": running_jobs,
            "failed_jobs": failed_jobs,
            "storage_bytes": storage_bytes,
        },
        "recent_audit": recent_audit,
        "my_approvals": my_approvals,
        "active_jobs": active_jobs,
    }))
}

// ── Jobs ─────────────────────────────────────────────────────────────────

const JOB_COLS: &str = "id, org_id, kind, payload, status, attempts, max_attempts, last_error, created_at, progress, progress_note, cancel_requested, runner, pool, lease_until, requested_by, claimed_by, result";

pub async fn enqueue_job(
    pool: &PgPool,
    org_id: Uuid,
    kind: &str,
    payload: &serde_json::Value,
) -> Result<Job, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "INSERT INTO jobs (org_id, kind, payload) VALUES ($1, $2, $3)
         RETURNING {JOB_COLS}"
    ))
    .bind(org_id)
    .bind(kind)
    .bind(payload)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// The id of a job of `kind` that is still `queued` or `running` for
/// `version_id` (the version the job's payload names), if any. A package uses
/// it so a re-packaged selection does not queue the same generation of one
/// version twice while a job for it is already under way.
pub async fn active_job_for_version(
    pool: &PgPool,
    org_id: Uuid,
    kind: &str,
    version_id: Uuid,
) -> Result<Option<Uuid>, PdmError> {
    sqlx::query_scalar(
        "SELECT id FROM jobs
          WHERE org_id = $1 AND kind = $2
            AND status IN ('queued', 'running')
            AND payload->>'version_id' = $3
          ORDER BY created_at
          LIMIT 1",
    )
    .bind(org_id)
    .bind(kind)
    .bind(version_id.to_string())
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Claim up to `limit` queued jobs, but never more than `max_running` jobs in
/// `running` **for this worker**: every worker — on this machine or another
/// one — runs up to that many at once, so a remote worker adds capacity
/// instead of eating the server box's slots. Anything past that stays
/// `queued`. An advisory lock keeps two claims from both reading the same
/// running count and starting too much work.
///
/// `kinds` restricts the claim to those job kinds (`None` claims every server
/// kind): a worker configured for some kinds — a remote server or container
/// taking the heavy ones — claims only what it lists, and the rest stay queued
/// for the workers that list them.
pub async fn claim_jobs(
    pool: &PgPool,
    worker_id: &str,
    kinds: Option<&[String]>,
    limit: i64,
    max_running: i64,
) -> Result<Vec<Job>, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(0x5044_4d4a_4f42_i64)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    // Folder sync runs in the API and does not occupy a worker slot.
    // Agent jobs run on desktop agents, so they take no worker slot.
    let running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE status = 'running' AND runner = 'server'
           AND kind <> 'onshape.folder-sync' AND locked_by = $1",
    )
    .bind(worker_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let room = (max_running - running).max(0).min(limit.max(0));
    if room == 0 {
        tx.commit().await.map_err(PdmError::Db)?;
        return Ok(Vec::new());
    }
    let jobs = sqlx::query_as::<_, Job>(&format!(
        "UPDATE jobs SET status = 'running', locked_by = $1, updated_at = now(),
                progress = 0, progress_note = 'Starting'
             WHERE id IN (
                 SELECT id FROM jobs
                 WHERE status = 'queued' AND runner = 'server' AND run_after <= now()
                   AND ($3::text[] IS NULL OR kind = ANY($3))
                 ORDER BY run_after, created_at
                 LIMIT $2
                 FOR UPDATE SKIP LOCKED
             )
             RETURNING {JOB_COLS}"
    ))
    .bind(worker_id)
    .bind(room)
    .bind(kinds)
    .fetch_all(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(jobs)
}

/// A worker that died — or lost its connection — leaves its `running` jobs
/// behind, holding slots forever. Put them back: a server job goes back to the
/// queue, or fails when its attempts are used up, when the worker named in
/// `locked_by` is in the registry and has not beaten for over a minute (a
/// healthy worker beats every 20 s, so that is three missed beats). Jobs of a
/// worker the registry does not know — an older build that claimed as
/// `inline`, a worker that died before its first beat — are left alone:
/// requeueing them blindly could run the same job twice. Returns the jobs it
/// changed, so the caller can record their events.
pub async fn settle_stale_worker_jobs(pool: &PgPool) -> Result<Vec<Job>, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "UPDATE jobs SET
           attempts = attempts + 1,
           status = CASE WHEN cancel_requested THEN 'cancelled'
                         WHEN attempts + 1 >= max_attempts THEN 'failed'
                         ELSE 'queued' END,
           last_error = CASE WHEN cancel_requested THEN ''
                             ELSE 'the worker stopped reporting, and its beat ran out' END,
           locked_by = '', cancel_requested = false, lease_until = NULL, progress = NULL,
           progress_note = CASE WHEN cancel_requested THEN 'Ended'
                                WHEN attempts + 1 >= max_attempts THEN 'Failed'
                                ELSE 'Waiting for a worker' END,
           updated_at = now()
         WHERE runner = 'server' AND status = 'running'
           AND kind <> 'onshape.folder-sync'
           AND EXISTS (SELECT 1 FROM workers w
                        WHERE w.name = jobs.locked_by
                          AND w.last_seen < now() - make_interval(secs => $1))
         RETURNING {JOB_COLS}"
    ))
    .bind(STALE_WORKER_AFTER_SECS)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// How long a worker may go without a beat before its running jobs are put
/// back in the queue (`settle_stale_worker_jobs`). The `/system-info` Workers
/// card reads a worker offline past the same minute.
pub const STALE_WORKER_AFTER_SECS: i32 = 60;

/// Record how far a running task is. Ignored once the job has left `running`,
/// so a late update cannot paint over a finished task.
pub async fn set_job_progress(
    pool: &PgPool,
    job_id: Uuid,
    progress: i16,
    note: &str,
) -> Result<(), PdmError> {
    let progress = progress.clamp(0, 100);
    let note: String = note.chars().take(200).collect();
    sqlx::query(
        "UPDATE jobs SET progress = $2, progress_note = $3, updated_at = now()
         WHERE id = $1 AND status = 'running'",
    )
    .bind(job_id)
    .bind(progress)
    .bind(note)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

pub async fn complete_job(
    pool: &PgPool,
    job_id: Uuid,
    ok: bool,
    error: &str,
) -> Result<(), PdmError> {
    let new_status = if ok { "done" } else { "failed" };
    sqlx::query(
        "UPDATE jobs SET status = $2, last_error = $3, updated_at = now(),
                progress = CASE WHEN $4 THEN 100 ELSE progress END,
                progress_note = CASE WHEN $4 THEN 'Done' ELSE progress_note END
         WHERE id = $1",
    )
    .bind(job_id)
    .bind(new_status)
    .bind(error)
    .bind(ok)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

pub async fn get_job(pool: &PgPool, id: Uuid, org_id: Uuid) -> Result<Option<Job>, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "SELECT {JOB_COLS} FROM jobs WHERE id = $1 AND org_id = $2"
    ))
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// End a job the org can still end. A `queued` job is settled to `cancelled` at
/// once; a `running` job keeps its status and gets `cancel_requested`, which
/// the worker's watchdog honours by killing its work and settling it via
/// `finalize_cancelled_job`. Terminal jobs match nothing, so the caller gets
/// `None` for both a foreign/missing job and one that just finished.
pub async fn cancel_job(pool: &PgPool, id: Uuid, org_id: Uuid) -> Result<Option<Job>, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "UPDATE jobs SET
           status = CASE WHEN status = 'queued' THEN 'cancelled' ELSE status END,
           cancel_requested = CASE WHEN status = 'running' THEN true ELSE cancel_requested END,
           progress = CASE WHEN status = 'queued' THEN NULL ELSE progress END,
           progress_note = CASE
                WHEN status = 'queued' THEN 'Ended'
                WHEN status = 'running' THEN 'Ending…'
                ELSE progress_note END,
           updated_at = now()
         WHERE id = $1 AND org_id = $2 AND status IN ('queued', 'running')
         RETURNING {JOB_COLS}"
    ))
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Settle a running job the org asked to end. Fails (`false`) when the job left
/// `running` first or was not asked to be ended — its real outcome stands.
pub async fn finalize_cancelled_job(pool: &PgPool, job_id: Uuid) -> Result<bool, PdmError> {
    let n = sqlx::query(
        "UPDATE jobs SET status = 'cancelled', cancel_requested = false, last_error = '',
                 progress = NULL, progress_note = 'Ended', updated_at = now()
          WHERE id = $1 AND status = 'running' AND cancel_requested",
    )
    .bind(job_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(n.rows_affected() > 0)
}

/// Whether an end request is pending on a job row (set only while a running
/// job waits for the worker to kill its work).
pub async fn job_cancel_requested(pool: &PgPool, job_id: Uuid) -> Result<bool, PdmError> {
    Ok(
        sqlx::query_scalar("SELECT cancel_requested FROM jobs WHERE id = $1")
            .bind(job_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?
            .unwrap_or(false),
    )
}

/// Recent jobs for an organization (dashboard "processing jobs" widget).
pub async fn list_jobs(pool: &PgPool, org_id: Uuid, limit: i32) -> Result<Vec<Job>, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "SELECT {JOB_COLS} FROM jobs WHERE org_id = $1 ORDER BY created_at DESC LIMIT $2"
    ))
    .bind(org_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Router builds for a nest, newest first for each requested sheet.
pub async fn list_nest_router_jobs(pool: &PgPool, org_id: Uuid, nest_id: Uuid) -> Result<Vec<Job>, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "SELECT DISTINCT ON (payload->'router'->>'sheet_index') {JOB_COLS}
         FROM jobs WHERE org_id = $1 AND kind = 'cam.sheet' AND runner = 'agent'
           AND payload->'router'->>'nest' = $2
         ORDER BY payload->'router'->>'sheet_index', created_at DESC, id DESC"
    ))
    .bind(org_id)
    .bind(nest_id.to_string())
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Non-terminal jobs: running first, then the queue in the order they will run.
pub async fn list_active_jobs(
    pool: &PgPool,
    org_id: Uuid,
    limit: i32,
) -> Result<Vec<Job>, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "SELECT {JOB_COLS} FROM jobs WHERE org_id = $1 AND status IN ('queued', 'running')
             ORDER BY CASE status WHEN 'running' THEN 0 ELSE 1 END, created_at ASC
             LIMIT $2"
    ))
    .bind(org_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Queue a job for a desktop agent in `pool_name`. Called by `POST /jobs`. The
/// worker never takes it. An agent of the pool claims it with `claim_agent_job`.
pub async fn enqueue_agent_job(
    pool: &PgPool,
    org_id: Uuid,
    kind: &str,
    pool_name: &str,
    payload: &serde_json::Value,
    requested_by: Uuid,
    max_attempts: i32,
) -> Result<Job, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "INSERT INTO jobs (org_id, kind, payload, runner, pool, requested_by, max_attempts, progress_note)
         VALUES ($1, $2, $3, 'agent', $4, $5, $6, 'Waiting for a runner')
         RETURNING {JOB_COLS}"
    ))
    .bind(org_id)
    .bind(kind)
    .bind(payload)
    .bind(pool_name)
    .bind(requested_by)
    .bind(max_attempts)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// A CAM runner's report: its pool, its sheet-template tools (name and
/// diameter), and when it last reported.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CamRunnerReport {
    pub pool: String,
    pub runner_id: String,
    pub tools: Option<serde_json::Value>,
    pub last_seen: chrono::DateTime<chrono::Utc>,
}

/// Record a CAM runner's report, replacing its tools and refreshing its
/// last-seen time. Reports of runners gone for 30 days are dropped: each start
/// of an agent reports under a new id.
pub async fn upsert_cam_runner_report(
    pool: &PgPool,
    org_id: Uuid,
    pool_name: &str,
    runner_id: &str,
    tools: Option<&serde_json::Value>,
) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO cam_runner_reports (org_id, pool, runner_id, tools)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (org_id, pool, runner_id) DO UPDATE SET tools = EXCLUDED.tools, last_seen = now()",
    )
    .bind(org_id)
    .bind(pool_name)
    .bind(runner_id)
    .bind(tools)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    sqlx::query("DELETE FROM cam_runner_reports WHERE org_id = $1 AND last_seen < now() - interval '30 days'")
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

/// The org's runner reports, the newest first.
pub async fn list_cam_runner_reports(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<CamRunnerReport>, PdmError> {
    sqlx::query_as::<_, CamRunnerReport>(
        "SELECT pool, runner_id, tools, last_seen FROM cam_runner_reports WHERE org_id = $1 ORDER BY last_seen DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Claim the oldest queued agent job of `pool_name` whose kind is in `kinds`.
/// Called by `POST /jobs/claim`. The claim sets a lease of `lease_seconds`. Returns
/// `None` when no job matches. `FOR UPDATE SKIP LOCKED` keeps two agents from
/// taking the same job.
pub async fn claim_agent_job(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    pool_name: &str,
    kinds: &[String],
    lease_seconds: i64,
) -> Result<Option<Job>, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "UPDATE jobs SET status = 'running', claimed_by = $3, locked_by = 'agent:' || $3::text,
                lease_until = now() + make_interval(secs => $5), progress = 0, progress_note = 'Starting',
                updated_at = now()
          WHERE id = (SELECT id FROM jobs
                       WHERE org_id = $1 AND runner = 'agent' AND status = 'queued' AND pool = $2
                         AND kind = ANY($4) AND run_after <= now()
                       ORDER BY created_at
                       LIMIT 1
                       FOR UPDATE SKIP LOCKED)
         RETURNING {JOB_COLS}"
    ))
    .bind(org_id)
    .bind(pool_name)
    .bind(user_id)
    .bind(kinds)
    .bind(lease_seconds as f64)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Record progress from the agent that holds a running agent job, and renew its
/// lease. Called by `POST /jobs/{id}/progress`. Returns `None` when the job is not
/// running under `user_id`. The caller then checks whether the job exists.
pub async fn agent_job_progress(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    user_id: Uuid,
    progress: Option<i16>,
    note: Option<&str>,
    lease_seconds: i64,
) -> Result<Option<Job>, PdmError> {
    let progress = progress.map(|p| p.clamp(0, 100));
    let note: Option<String> = note.map(|n| n.chars().take(200).collect());
    sqlx::query_as::<_, Job>(&format!(
        "UPDATE jobs SET progress = COALESCE($4, progress), progress_note = COALESCE($5, progress_note),
                lease_until = now() + make_interval(secs => $6), updated_at = now()
          WHERE id = $1 AND org_id = $2 AND runner = 'agent' AND status = 'running' AND claimed_by = $3
         RETURNING {JOB_COLS}"
    ))
    .bind(id)
    .bind(org_id)
    .bind(user_id)
    .bind(progress)
    .bind(note)
    .bind(lease_seconds as f64)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Settle a running agent job from the agent that holds it. Called by
/// `POST /jobs/{id}/finish`. A job that was ended while it ran settles to
/// `cancelled`, whatever the agent reports. Returns `None` when the job is not
/// running under `user_id`.
pub async fn finish_agent_job(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    user_id: Uuid,
    ok: bool,
    result: Option<&serde_json::Value>,
    error: &str,
) -> Result<Option<Job>, PdmError> {
    let error: String = error.chars().take(2000).collect();
    let result: Option<serde_json::Value> = result.cloned();
    sqlx::query_as::<_, Job>(&format!(
        "UPDATE jobs SET
           status = CASE WHEN $4 THEN 'done' WHEN cancel_requested THEN 'cancelled' ELSE 'failed' END,
           result = $5,
           last_error = CASE WHEN $4 OR cancel_requested THEN '' ELSE $6 END,
           cancel_requested = false, lease_until = NULL,
           progress = CASE WHEN $4 THEN 100 WHEN cancel_requested THEN NULL ELSE progress END,
           progress_note = CASE WHEN $4 THEN 'Done' WHEN cancel_requested THEN 'Ended' ELSE 'Failed' END,
           attempts = attempts + 1, updated_at = now()
         WHERE id = $1 AND org_id = $2 AND runner = 'agent' AND status = 'running' AND claimed_by = $3
         RETURNING {JOB_COLS}"
    ))
    .bind(id)
    .bind(org_id)
    .bind(user_id)
    .bind(ok)
    .bind(result)
    .bind(error)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Settle agent jobs whose lease ran out. Called once per worker pass
/// (`org` = `None`) and before each agent claim (`org` = the caller's org). An
/// ended job settles to `cancelled`. Any other job goes back to the queue, or
/// fails when `max_attempts` is used up. Returns the jobs it changed, so the caller
/// can record their events.
pub async fn settle_expired_agent_leases(
    pool: &PgPool,
    org: Option<Uuid>,
) -> Result<Vec<Job>, PdmError> {
    sqlx::query_as::<_, Job>(&format!(
        "UPDATE jobs SET
           attempts = attempts + 1,
           status = CASE WHEN cancel_requested THEN 'cancelled'
                         WHEN attempts + 1 >= max_attempts THEN 'failed'
                         ELSE 'queued' END,
           last_error = CASE WHEN cancel_requested THEN ''
                             ELSE 'the runner stopped reporting, and its lease ran out' END,
           claimed_by = CASE WHEN cancel_requested OR attempts + 1 >= max_attempts THEN claimed_by ELSE NULL END,
           locked_by = '', cancel_requested = false, lease_until = NULL, progress = NULL,
           progress_note = CASE WHEN cancel_requested THEN 'Ended'
                                WHEN attempts + 1 >= max_attempts THEN 'Failed'
                                ELSE 'Waiting for a runner' END,
           updated_at = now()
         WHERE runner = 'agent' AND status = 'running' AND lease_until < now()
           AND ($1::uuid IS NULL OR org_id = $1)
         RETURNING {JOB_COLS}"
    ))
    .bind(org)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Record an audit event for a background job. Best effort: a failed write only logs,
/// because the job's own status is what counts. `actor` is the signed-in user for
/// a route call, and `None` for the worker's settles.
pub async fn record_agent_job_event(
    pool: &PgPool,
    job: &Job,
    actor: Option<Uuid>,
    action: &str,
    extra: serde_json::Value,
) {
    let mut detail = serde_json::json!({ "kind": job.kind, "pool": job.pool });
    for key in ["item_id", "version_id"] {
        if let Some(v) = job.payload.get(key).filter(|v| v.is_string()) {
            detail[key] = v.clone();
        }
    }
    if let (Some(d), serde_json::Value::Object(extra)) = (detail.as_object_mut(), extra) {
        d.extend(extra);
    }
    if let Err(e) = record_audit(
        pool,
        job.org_id,
        actor,
        "",
        action,
        "job",
        Some(job.id),
        Some(detail),
    )
    .await
    {
        tracing::warn!(job = %job.id, error = %e, "job event not recorded");
    }
}

/// Record the event for a job a settle put back in the queue, failed or
/// ended: an agent job whose lease ran out (`settle_expired_agent_leases`) or
/// a server job whose worker stopped beating (`settle_stale_worker_jobs`). A
/// job put back in the queue records `job.queued` with `reason`, a failed job
/// `job.failed`, and an ended job `job.cancelled`.
pub async fn record_settle_event(pool: &PgPool, job: &Job, actor: Option<Uuid>, reason: &str) {
    match job.status.as_str() {
        "queued" => {
            record_agent_job_event(
                pool,
                job,
                actor,
                "job.queued",
                serde_json::json!({ "reason": reason }),
            )
            .await
        }
        "failed" => {
            let error: String = job.last_error.chars().take(300).collect();
            record_agent_job_event(
                pool,
                job,
                actor,
                "job.failed",
                serde_json::json!({ "error": error, "retrying": false }),
            )
            .await
        }
        "cancelled" => {
            record_agent_job_event(pool, job, actor, "job.cancelled", serde_json::json!({})).await
        }
        _ => {}
    }
}

/// Append an event to the integration outbox (at-least-once delivery to
/// downstream consumers; consumers mark rows `sent` after processing).
pub async fn enqueue_outbox(
    pool: &PgPool,
    org_id: Uuid,
    kind: &str,
    payload: &serde_json::Value,
) -> Result<pdm_core::IntegrationOutbox, PdmError> {
    sqlx::query_as::<_, pdm_core::IntegrationOutbox>(
        "INSERT INTO integration_outbox (org_id, kind, payload) VALUES ($1, $2, $3)
             RETURNING id, org_id, kind, payload, status, attempts, sent_at, created_at",
    )
    .bind(org_id)
    .bind(kind)
    .bind(payload)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn record_job_attempt(
    pool: &PgPool,
    job_id: Uuid,
    ok: bool,
    error: &str,
) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO job_attempts (job_id, ended_at, ok, error) VALUES ($1, now(), $2, $3)",
    )
    .bind(job_id)
    .bind(ok)
    .bind(error)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    // Also increment attempts on the job
    sqlx::query("UPDATE jobs SET attempts = attempts + 1 WHERE id = $1")
        .bind(job_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

// ── Properties ───────────────────────────────────────────────────────────

/// Lock one of the organization's items and write one property: NotFound for any other item.
/// Returns the row after the write and the row before it (`None` when the key was new).
async fn write_property_in(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
    item_id: Uuid,
    key: &str,
    value_type: &str,
    value: &serde_json::Value,
) -> Result<(Property, Option<Property>), PdmError> {
    let locked: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM items WHERE id = $1 AND org_id = $2 FOR NO KEY UPDATE")
            .bind(item_id)
            .bind(org_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    if locked.is_none() {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    }
    let old = sqlx::query_as::<_, Property>(
        "SELECT id, item_id, prop_key, value_type, value, computed, updated_at
           FROM properties WHERE item_id = $1 AND prop_key = $2",
    )
    .bind(item_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let new = sqlx::query_as::<_, Property>(
        "INSERT INTO properties (item_id, prop_key, value_type, value)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (item_id, prop_key)
         DO UPDATE SET value_type = EXCLUDED.value_type, value = EXCLUDED.value, updated_at = now()
         RETURNING id, item_id, prop_key, value_type, value, computed, updated_at",
    )
    .bind(item_id)
    .bind(key)
    .bind(value_type)
    .bind(value)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    Ok((new, old))
}

/// Set a property on one of the organization's items; NotFound for any other item. Records no
/// audit row: imports use it, and the property routes use [`set_property`]. The item row is
/// locked for the write, so two writes to one item take turns.
pub async fn upsert_property(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    key: &str,
    value_type: &str,
    value: &serde_json::Value,
) -> Result<Property, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let (new, _old) = write_property_in(&mut tx, org_id, item_id, key, value_type, value).await?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(new)
}

/// Set a property on one of the organization's items; NotFound for any other item. A change of
/// the value or its type records `item.property_set` (`key`, `old_value` (null for a new key),
/// `new_value`, `value_type`) in the same transaction. A write with the same value and type
/// records nothing. The item row stays locked until the commit, so two writes to one item take
/// turns and their audit rows have the same order. If the audit row fails, nothing changes.
pub async fn set_property(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    key: &str,
    value_type: &str,
    value: &serde_json::Value,
    actor_id: Option<Uuid>,
) -> Result<Property, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let (new, old) = write_property_in(&mut tx, org_id, item_id, key, value_type, value).await?;
    let changed = old
        .as_ref()
        .is_none_or(|o| o.value != new.value || o.value_type != new.value_type);
    if changed {
        record_audit_in(
            &mut tx,
            org_id,
            actor_id,
            "",
            "item.property_set",
            "item",
            Some(item_id),
            Some(serde_json::json!({
                "key": key,
                "old_value": old.as_ref().map(|o| o.value.clone()),
                "new_value": new.value,
                "value_type": new.value_type,
            })),
        )
        .await?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(new)
}

/// Delete one property of one of the organization's items and return the removed row. NotFound
/// when the item is not the organization's or has no property with this key. Records
/// `item.property_deleted` (`key`, `old_value`, `value_type`) in the same transaction. The item
/// row stays locked until the commit, so two writes to one item take turns. If the audit row
/// fails, nothing changes.
pub async fn delete_property(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    key: &str,
    actor_id: Option<Uuid>,
) -> Result<Property, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let locked: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM items WHERE id = $1 AND org_id = $2 FOR NO KEY UPDATE")
            .bind(item_id)
            .bind(org_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    if locked.is_none() {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    }
    let removed = sqlx::query_as::<_, Property>(
        "DELETE FROM properties WHERE item_id = $1 AND prop_key = $2
         RETURNING id, item_id, prop_key, value_type, value, computed, updated_at",
    )
    .bind(item_id)
    .bind(key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::NotFound(format!("property {key}")))?;
    record_audit_in(
        &mut tx,
        org_id,
        actor_id,
        "",
        "item.property_deleted",
        "item",
        Some(item_id),
        Some(serde_json::json!({
            "key": key,
            "old_value": removed.value,
            "value_type": removed.value_type,
        })),
    )
    .await?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(removed)
}

pub async fn list_properties(pool: &PgPool, item_id: Uuid) -> Result<Vec<Property>, PdmError> {
    sqlx::query_as::<_, Property>(
        "SELECT id, item_id, prop_key, value_type, value, computed, updated_at
             FROM properties WHERE item_id = $1 ORDER BY prop_key",
    )
    .bind(item_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Revisions ────────────────────────────────────────────────────────────

/// SQL for the release snapshot of the item whose id is the SQL expression `item`: its part number,
/// description and properties (key, value type, value; sorted by key) as one jsonb object. Every
/// snapshot is built here, so a stored one and a new one compare as jsonb.
fn item_snapshot_sql(item: &str) -> String {
    format!(
        "(SELECT jsonb_build_object(
             'part_number', i.part_number,
             'description', i.description,
             'properties', COALESCE((SELECT jsonb_agg(jsonb_build_object(
                                         'key', p.prop_key, 'value_type', p.value_type, 'value', p.value)
                                         ORDER BY p.prop_key)
                                       FROM properties p WHERE p.item_id = i.id), '[]'::jsonb))
           FROM items i WHERE i.id = {item})"
    )
}

/// What differs between two release snapshots, in words: "part number", "description", and
/// "property <key>" for each key that was added, removed or changed (value or value type).
/// Sorted: part number, description, then the keys in order.
pub fn changed_values(old: &serde_json::Value, new: &serde_json::Value) -> Vec<String> {
    type Props = std::collections::BTreeMap<String, (String, serde_json::Value)>;
    let props = |snapshot: &serde_json::Value| -> Props {
        snapshot
            .get("properties")
            .and_then(|list| list.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|p| {
                        let key = p.get("key")?.as_str()?.to_string();
                        let value_type = p.get("value_type")?.as_str()?.to_string();
                        let value = p.get("value").cloned().unwrap_or(serde_json::Value::Null);
                        Some((key, (value_type, value)))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut changed = Vec::new();
    for (field, name) in [
        ("part_number", "part number"),
        ("description", "description"),
    ] {
        if old.get(field) != new.get(field) {
            changed.push(name.to_string());
        }
    }
    let (before, after) = (props(old), props(new));
    let keys: std::collections::BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    for key in keys {
        if before.get(key) != after.get(key) {
            changed.push(format!("property {key}"));
        }
    }
    changed
}

/// Release a version of one of the organization's items: record the revision, together or not
/// at all. A production release also marks the item released. A preliminary release leaves the
/// item's state as it is. NotFound when the item is not the organization's or the version is not
/// the item's.
#[allow(clippy::too_many_arguments)]
pub async fn release_revision(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    label: Option<&str>,
    version_id: Uuid,
    released_by: Option<Uuid>,
    release_note: &str,
    _scheme: &str,
    kind: ReleaseKind,
) -> Result<FileRevision, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let revision = release_revision_in(
        &mut tx,
        org_id,
        item_id,
        label,
        version_id,
        released_by,
        release_note,
        kind,
        None,
        None,
    )
    .await?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(revision)
}

/// `release_revision` inside the caller's transaction, which commits or rolls back. No label
/// means the next automatic label of `kind`, picked after the item is locked. With `snapshot`,
/// the revision stores it. Without, it stores the item's values now, read under the item lock.
/// `approval_request` names the approval request the release came from, when an approval made
/// it. Only a production release moves the item to released. A preliminary release leaves its
/// state alone.
#[allow(clippy::too_many_arguments)]
async fn release_revision_in(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
    item_id: Uuid,
    label: Option<&str>,
    version_id: Uuid,
    released_by: Option<Uuid>,
    release_note: &str,
    kind: ReleaseKind,
    snapshot: Option<&serde_json::Value>,
    approval_request: Option<Uuid>,
) -> Result<FileRevision, PdmError> {
    let owned: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM items WHERE id = $1 AND org_id = $2 FOR UPDATE")
            .bind(item_id)
            .bind(org_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    if owned.is_none() {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    }
    require_org_refs(
        &mut *tx,
        org_id,
        &[OrgRef::ItemVersion {
            item_id,
            version_id,
        }],
    )
    .await?;
    refuse_second_label(
        &mut *tx,
        item_id,
        version_id,
        kind,
        "Check in a new version, then release that version.",
    )
    .await?;
    refuse_older_production(&mut *tx, item_id, version_id, kind).await?;
    let settings = get_revision_settings(&mut *tx, org_id).await?;
    let scheme = settings.scheme.as_str();
    let label = match label {
        Some(l) => l.to_string(),
        None => next_label_in(&mut *tx, &settings, item_id, kind).await?,
    };
    // clock_timestamp(), not the transaction's start time: a release that waited for the item
    // lock sorts after the release that held it.
    let insert_sql = format!(
        "INSERT INTO file_revisions (item_id, label, version_id, released_by, release_note, scheme,
                                     kind, released_at, snapshot, approval_request_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp(),
                 COALESCE($8::jsonb, {}), $9)
         RETURNING id, item_id, label, version_id, released_by, released_at, release_note, scheme,
                   snapshot, kind, approval_request_id, bom_recorded_at, bom_source",
        item_snapshot_sql("$1")
    );
    let mut revision = sqlx::query_as::<_, FileRevision>(&insert_sql)
        .bind(item_id)
        .bind(&label)
        .bind(version_id)
        .bind(released_by)
        .bind(release_note)
        .bind(scheme)
        .bind(kind.as_str())
        .bind(snapshot)
        .bind(approval_request)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| {
            if e.to_string().contains("duplicate key") {
                PdmError::Conflict(format!("revision label '{label}' already exists"))
            } else {
                PdmError::Db(e)
            }
        })?;
    if kind == ReleaseKind::Production {
        sqlx::query(
            "UPDATE items SET lifecycle_state = 'released', updated_at = now()
              WHERE id = $1 AND org_id = $2",
        )
        .bind(item_id)
        .bind(org_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    // The release also pins the part's documents (issue #83): every document it owns or links,
    // at the head version each had at this moment. Later versions and moves never touch it.
    pin_release_documents(&mut *tx, org_id, revision.id, item_id).await?;
    // The release also records its BOM (issue #220): each reference of the version, with the
    // child's release at this moment.
    let bom_recorded_at =
        record_release_bom(&mut *tx, org_id, revision.id, version_id, None, "release").await?;
    revision.bom_recorded_at = Some(bom_recorded_at);
    revision.bom_source = Some("release".into());
    // A strict organization refuses a production release with a part that is not released. The
    // check reads the lines just written, so it sees what the release holds. The caller's
    // transaction then rolls back.
    if kind == ReleaseKind::Production
        && org_setting_text(&mut *tx, org_id, RELEASE_BOM_CHECK_KEY).await?.as_deref()
            == Some("strict")
        && let Some((_, lines)) = release_bom_in(&mut *tx, org_id, revision.id).await?
        && let Some(message) =
            bom_release_refusal(&lines, release_bom_skip_purchased(&mut *tx, org_id).await?)
    {
        return Err(PdmError::conflict_because("bom_unreleased", message));
    }
    // A production release checks the values that the revision stores (after the BOM check). A
    // strict organization refuses a missing value. The caller's transaction then rolls back.
    if kind == ReleaseKind::Production
        && let Some(check) =
            check_release_properties(&mut *tx, org_id, version_id, revision.snapshot.as_ref()).await?
        && let Some(message) =
            check.refusal(&snapshot_part_number(revision.snapshot.as_ref()))
    {
        return Err(PdmError::conflict_because("properties_missing", message));
    }
    // With the setting on, the release queues its drawing PDFs. The job goes in the release
    // transaction, so a crash after the commit cannot lose it, and a refused release queues none.
    let drawing_pdf_on: bool = sqlx::query_scalar(
        "SELECT COALESCE((settings->>$1)::bool, false) FROM organizations WHERE id = $2",
    )
    .bind(RELEASE_DRAWING_PDF_KEY)
    .bind(org_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if drawing_pdf_on {
        enqueue_release_drawings(&mut *tx, org_id, revision.id, false).await?;
    }
    Ok(revision)
}

/// A version gets one production release. A version gets one preliminary release, and it may
/// also get one production release. A second release is refused with `next_step` after the
/// reason, because the step differs for a release, a request and a decision. A production
/// release of a version with only a preliminary release is allowed.
async fn refuse_second_label(
    tx: &mut sqlx::PgConnection,
    item_id: Uuid,
    version_id: Uuid,
    kind: ReleaseKind,
    next_step: &str,
) -> Result<(), PdmError> {
    let existing: Vec<(String, String, i32)> = sqlx::query_as(
        "SELECT fr.label, fr.kind, fv.seq FROM file_revisions fr
           JOIN file_versions fv ON fv.id = fr.version_id
          WHERE fr.item_id = $1 AND fr.version_id = $2
          ORDER BY fr.released_at",
    )
    .bind(item_id)
    .bind(version_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if let Some((label, _, seq)) = existing.iter().find(|(_, k, _)| k == "production") {
        return Err(PdmError::Conflict(format!(
            "v{seq} is already released as revision {label}. {next_step}"
        )));
    }
    let preliminary = existing.iter().find(|(_, k, _)| k == "preliminary");
    if let (ReleaseKind::Preliminary, Some((label, _, seq))) = (kind, preliminary) {
        return Err(PdmError::Conflict(format!(
            "v{seq} already has preliminary release {label}. {next_step}"
        )));
    }
    Ok(())
}

/// A production release of a version is refused when a newer version of the item already has a
/// production release. The latest production release must not move back to an older version.
/// A preliminary release is not checked.
async fn refuse_older_production(
    tx: &mut sqlx::PgConnection,
    item_id: Uuid,
    version_id: Uuid,
    kind: ReleaseKind,
) -> Result<(), PdmError> {
    if kind == ReleaseKind::Preliminary {
        return Ok(());
    }
    let newer: Option<(String, i32, i32)> = sqlx::query_as(
        "SELECT fr.label, nv.seq, tv.seq FROM file_revisions fr
           JOIN file_versions nv ON nv.id = fr.version_id
           JOIN file_versions tv ON tv.id = $2
          WHERE fr.item_id = $1 AND fr.kind = 'production' AND nv.seq > tv.seq
          ORDER BY nv.seq DESC LIMIT 1",
    )
    .bind(item_id)
    .bind(version_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    match newer {
        Some((label, newer_seq, seq)) => Err(PdmError::Conflict(format!(
            "v{newer_seq} is newer than v{seq} and is already released as revision {label}. \
             A production release of an older version is not possible."
        ))),
        None => Ok(()),
    }
}

/// The next automatic label of `kind` for an item, read in the caller's transaction. A production
/// label follows the production labels (A to Z, then AA). A preliminary label is P1, P2 and so on.
/// Labels that pending approval requests ask for are skipped.
async fn next_label_in(
    conn: &mut sqlx::PgConnection,
    settings: &RevisionSettings,
    item_id: Uuid,
    kind: ReleaseKind,
) -> Result<String, PdmError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT label, kind FROM file_revisions WHERE item_id = $1
          ORDER BY released_at, length(label), label",
    )
    .bind(item_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    let released: Vec<(String, ReleaseKind)> = rows
        .into_iter()
        .map(|(label, text)| {
            let kind = ReleaseKind::parse(&text).unwrap_or(ReleaseKind::Production);
            (label, kind)
        })
        .collect();
    let reserved: Vec<String> = sqlx::query_scalar(
        "SELECT release_label FROM approval_requests
          WHERE item_id = $1 AND status = 'pending' AND release_label IS NOT NULL",
    )
    .bind(item_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    Ok(settings.next_label(kind, &released, &reserved))
}

/// The label that a release of `kind` with no label gets now (`GET /items/{id}/revisions/next`).
/// The organization's revision scheme decides how the label is written.
pub async fn next_revision_label(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    kind: ReleaseKind,
) -> Result<String, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let settings = get_revision_settings(&mut *conn, org_id).await?;
    next_label_in(&mut conn, &settings, item_id, kind).await
}

/// Resolve the immutable version pinned by a release label on this item.
pub async fn released_version_id(
    pool: &PgPool,
    item_id: Uuid,
    label: &str,
) -> Result<Option<Uuid>, PdmError> {
    sqlx::query_scalar("SELECT version_id FROM file_revisions WHERE item_id = $1 AND label = $2")
        .bind(item_id)
        .bind(label)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

pub async fn list_revisions(pool: &PgPool, item_id: Uuid) -> Result<Vec<FileRevision>, PdmError> {
    sqlx::query_as::<_, FileRevision>(
        "SELECT id, item_id, label, version_id, released_by, released_at, release_note, scheme,
                snapshot, kind, approval_request_id, bom_recorded_at, bom_source
             FROM file_revisions WHERE item_id = $1
             ORDER BY released_at, length(label), label",
    )
    .bind(item_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Release feed ────────────────────────────────────────────────────────────

/// One release as the ERP feed carries it (issue #156 part 1): the release itself, its item's
/// part number at the release, who released and who approved it, the frozen snapshot, the state
/// and the released file's identity. Built by [`list_release_feed`] and [`get_release_feed`].
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct FeedRelease {
    pub revision_id: Uuid,
    pub item_id: Uuid,
    pub label: String,
    /// "production" or "preliminary".
    pub kind: String,
    pub released_at: DateTime<Utc>,
    pub release_note: String,
    /// The part number, description and properties frozen at the release (migration 0058).
    /// `None` for a release made before snapshots.
    pub snapshot: Option<serde_json::Value>,
    /// The part number at the release: the snapshot's when there is one, the item's now otherwise.
    pub part_number: String,
    pub lifecycle_state: String,
    pub released_by: Option<Uuid>,
    pub released_by_name: Option<String>,
    /// The user who approved the release, when an approval made it (the approver of the request
    /// the revision records). `None` for a direct release.
    pub approved_by: Option<Uuid>,
    pub approved_by_name: Option<String>,
    pub version_id: Uuid,
    pub version_seq: i32,
    pub sha256: String,
    pub size_bytes: i64,
    pub filename: String,
    pub mime_type: String,
    /// "current" (the item's latest release of the same kind), "superseded" (a newer release of
    /// the same kind exists) or "obsolete" (the item is obsolete). A preliminary release never
    /// supersedes a production release, nor the other way round.
    pub state: String,
    /// When the release recorded its BOM. `None` when no BOM is recorded.
    #[sqlx(default)]
    pub bom_recorded_at: Option<DateTime<Utc>>,
    /// How the BOM was recorded: "release" or "made_later". `None` when no BOM is recorded.
    #[sqlx(default)]
    pub bom_source: Option<String>,
    /// Resolved BOM lines of kind model or assembly.
    #[sqlx(default)]
    pub bom_parts: i64,
    /// Resolved BOM lines of kind drawing.
    #[sqlx(default)]
    pub bom_drawings: i64,
    /// BOM lines that name a part the PDM does not hold.
    #[sqlx(default)]
    pub bom_unresolved: i64,
    /// Resolved model or assembly lines whose pinned child release is missing or preliminary.
    #[sqlx(default)]
    pub bom_unreleased: i64,
    /// How many release PDFs (drawings) the release has.
    pub drawings_count: i64,
    /// The status of the newest `drawing.pdf` job of the release, `None` when none was queued.
    pub drawings_job_status: Option<String>,
    /// The item's external IDs as `{system: external_id}` (issue #156 part 3), `{}` when none.
    #[sqlx(default)]
    pub external_ids: serde_json::Value,
}

/// The feed query: the organization's releases in release order, each with its item, version,
/// blob, releaser, approver and state. `since` is the keyset cursor (the last row the consumer
/// saw, as `(released_at, id)`); `None` starts from the beginning. `revision_id`, when given,
/// picks the one release. The state compares the revision with the item's latest release of the
/// same kind: a preliminary release does not supersede a production release, nor the reverse.
fn feed_sql() -> String {
    "SELECT r.id AS revision_id, r.item_id, r.label, r.kind, r.released_at, r.release_note,
            r.snapshot,
            COALESCE(r.snapshot->>'part_number', i.part_number) AS part_number,
            i.lifecycle_state,
            r.released_by,
            COALESCE(NULLIF(ru.display_name, ''), ru.email) AS released_by_name,
            ap.user_id AS approved_by,
            COALESCE(NULLIF(au.display_name, ''), au.email) AS approved_by_name,
            v.id AS version_id, v.seq AS version_seq, b.sha256, b.size_bytes,
            f.filename, f.mime_type,
            CASE WHEN i.lifecycle_state = 'obsolete' THEN 'obsolete'
                 WHEN r.id = (SELECT r2.id FROM file_revisions r2
                               WHERE r2.item_id = r.item_id
                                 AND r2.kind = r.kind
                               ORDER BY r2.released_at DESC, r2.id DESC LIMIT 1)
                 THEN 'current'
                 ELSE 'superseded' END AS state,
            r.bom_recorded_at, r.bom_source,
            COALESCE(bom.bom_parts, 0)::bigint AS bom_parts,
            COALESCE(bom.bom_drawings, 0)::bigint AS bom_drawings,
            COALESCE(bom.bom_unresolved, 0)::bigint AS bom_unresolved,
            COALESCE(bom.bom_unreleased, 0)::bigint AS bom_unreleased,
            (SELECT count(*) FROM item_outputs o WHERE o.revision_id = r.id) AS drawings_count,
            (SELECT j.status FROM jobs j
              WHERE j.kind = 'drawing.pdf' AND j.payload->>'revision_id' = r.id::text
              ORDER BY j.created_at DESC LIMIT 1) AS drawings_job_status,
            COALESCE((SELECT jsonb_object_agg(e.system, e.external_id)
                        FROM item_external_ids e WHERE e.item_id = r.item_id),
                     '{}'::jsonb) AS external_ids
       FROM file_revisions r
       JOIN items i ON i.id = r.item_id
       JOIN file_versions v ON v.id = r.version_id
       JOIN files f ON f.id = v.file_id
       JOIN file_blobs b ON b.id = v.blob_id
       LEFT JOIN users ru ON ru.id = r.released_by
       LEFT JOIN LATERAL (SELECT d.user_id
                            FROM approval_decisions d
                           WHERE d.request_id = r.approval_request_id
                             AND d.decision = 'approve'
                           ORDER BY d.decided_at DESC LIMIT 1) ap ON TRUE
       LEFT JOIN users au ON au.id = ap.user_id
       LEFT JOIN LATERAL (SELECT count(*) FILTER (WHERE l.counted AND l.child_version_id IS NOT NULL
                                                    AND l.kind IN ('model', 'assembly')) AS bom_parts,
                                 count(*) FILTER (WHERE l.counted AND l.child_version_id IS NOT NULL
                                                    AND l.kind = 'drawing') AS bom_drawings,
                                 count(*) FILTER (WHERE l.counted AND l.name IS NOT NULL) AS bom_unresolved,
                                 count(*) FILTER (WHERE l.counted AND l.child_version_id IS NOT NULL
                                                    AND l.kind IN ('model', 'assembly')
                                                    AND (l.child_revision_kind IS NULL
                                                         OR l.child_revision_kind = 'preliminary')
                                                    AND NOT (l.bom_type = 'purchased'
                                                             AND COALESCE((SELECT (o.settings->>'release_bom_skip_purchased')::bool
                                                                             FROM organizations o WHERE o.id = $1), false)))
                                     AS bom_unreleased
                            FROM release_bom_lines l
                           WHERE l.revision_id = r.id) bom ON TRUE
      WHERE i.org_id = $1".to_string()
}

/// The organization's releases in release order (`released_at`, then id), oldest first.
/// `limit + 1` rows are read so the caller can tell whether another page follows.
///
/// A release whose `released_at` is newer than `clock_timestamp() - hold_back_secs` seconds is
/// held back. `released_at` is assigned when the release row is inserted, but the row only
/// becomes visible when its transaction commits, so a release that commits late would sort
/// before a cursor a consumer already holds and be skipped for good. Holding back recent rows
/// closes that gap: to be skipped, a release would have to commit more than `hold_back_secs`
/// after its insert, and a release transaction never runs that long. `0` holds nothing back.
/// The single-release read ([`get_release_feed`]) is never held back: it looks one row up by id.
pub async fn list_release_feed(
    pool: &PgPool,
    org_id: Uuid,
    since: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
    hold_back_secs: i64,
) -> Result<Vec<FeedRelease>, PdmError> {
    let sql = format!(
        "{} AND ($2::timestamptz IS NULL OR (r.released_at, r.id) > ($2, $3))
          AND r.released_at <= clock_timestamp() - ($5::int * interval '1 second')
      ORDER BY r.released_at, r.id
      LIMIT $4",
        feed_sql()
    );
    let (since_at, since_id) = since.unzip();
    sqlx::query_as::<_, FeedRelease>(&sql)
        .bind(org_id)
        .bind(since_at)
        .bind(since_id)
        .bind(limit + 1)
        .bind(hold_back_secs as i32)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// The one release of the organization, by revision id. `None` when it does not exist or is
/// another organization's.
pub async fn get_release_feed(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<FeedRelease>, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    get_release_feed_in(&mut conn, org_id, revision_id).await
}

/// The `bom` key of a feed entry: `null` when no BOM is recorded, else the counts, the source,
/// the time and the URL of the lines.
fn feed_bom_json(r: &FeedRelease) -> serde_json::Value {
    match r.bom_recorded_at {
        None => serde_json::Value::Null,
        Some(recorded_at) => serde_json::json!({
            "parts": r.bom_parts,
            "drawings": r.bom_drawings,
            "unresolved": r.bom_unresolved,
            "unreleased": r.bom_unreleased,
            "source": r.bom_source,
            "recorded_at": recorded_at,
            "url": format!("/releases/{}/bom", r.revision_id),
        }),
    }
}

/// One release feed entry as the API and the release messages carry it (`GET /releases`, `GET /releases/{id}`,
/// and the `release` field of a release message).
pub fn feed_entry_json(r: &FeedRelease) -> serde_json::Value {
    let person = |id: Option<Uuid>, name: Option<String>| {
        id.map(|id| serde_json::json!({ "id": id, "name": name.unwrap_or_default() }))
    };
    serde_json::json!({
        "id": r.revision_id,
        "item_id": r.item_id,
        "part_number": r.part_number,
        "label": r.label,
        "kind": r.kind,
        "state": r.state,
        "released_at": r.released_at,
        "released_by": person(r.released_by, r.released_by_name.clone()),
        "approved_by": person(r.approved_by, r.approved_by_name.clone()),
        "note": r.release_note,
        "snapshot": r.snapshot,
        "bom": feed_bom_json(r),
        "version": {
            "id": r.version_id,
            "seq": r.version_seq,
            "sha256": r.sha256,
            "size_bytes": r.size_bytes,
            "filename": r.filename,
            "mime_type": r.mime_type,
        },
        "download_url": format!("/versions/{}/blob", r.version_id),
        "external_ids": r.external_ids,
        "drawings": {
            "state": release_drawings_state(r.drawings_job_status.as_deref(), r.drawings_count),
            "count": r.drawings_count,
            "url": format!("/releases/{}/drawings", r.revision_id),
        },
    })
}

/// [`get_release_feed`] on the caller's connection (for example inside the release message worker's
/// transaction).
pub async fn get_release_feed_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<FeedRelease>, PdmError> {
    let sql = format!("{} AND r.id = $2", feed_sql());
    sqlx::query_as::<_, FeedRelease>(&sql)
        .bind(org_id)
        .bind(revision_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(PdmError::Db)
}

/// The feed entries of one item of the organization, both kinds, in release order (oldest first).
/// Empty when the item has no release or is another organization's.
pub async fn list_item_release_feed_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<FeedRelease>, PdmError> {
    let sql = format!("{} AND r.item_id = $2 ORDER BY r.released_at, r.id", feed_sql());
    sqlx::query_as::<_, FeedRelease>(&sql)
        .bind(org_id)
        .bind(item_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(PdmError::Db)
}

/// The release that `revision_id` superseded: the release of the same item and the same kind just
/// before it in release order (`released_at`, then id). `None` when it is the item's first release of
/// its kind, or when the revision is not the organization's. A preliminary release never supersedes
/// a production release, nor the reverse.
pub async fn superseded_release_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<Uuid>, PdmError> {
    sqlx::query_scalar(
        "SELECT p.id
           FROM file_revisions r
           JOIN items i ON i.id = r.item_id
           JOIN file_revisions p ON p.item_id = r.item_id AND p.kind = r.kind
                                AND (p.released_at, p.id) < (r.released_at, r.id)
          WHERE r.id = $2 AND i.org_id = $1
          ORDER BY p.released_at DESC, p.id DESC
          LIMIT 1",
    )
    .bind(org_id)
    .bind(revision_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

/// Whether the version is the one a release of the organization released (the feed's released
/// files). An integration token that may read released files may download these and no others.
pub async fn version_is_released(pool: &PgPool, org_id: Uuid, version_id: Uuid) -> Result<bool, PdmError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1
                          FROM file_revisions r
                          JOIN items i ON i.id = r.item_id
                          JOIN file_versions v ON v.id = r.version_id
                         WHERE v.id = $1 AND i.org_id = $2)",
    )
    .bind(version_id)
    .bind(org_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Release messages ─────────────────────────────────────────────────────

/// An endpoint that gets signed release messages (issue #156 part 2). `secret` is the stored value:
/// sealed with the settings key, or plain when no key was set. It never goes into an API answer.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReleaseEndpoint {
    pub id: Uuid,
    pub org_id: Uuid,
    pub url: String,
    pub kinds: Vec<String>,
    pub enabled: bool,
    pub secret: String,
    /// The chat preset: "" (the signed JSON envelope), "slack", "discord" or "teams".
    pub preset: String,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One message to one endpoint (no body).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ReleaseDelivery {
    pub id: Uuid,
    pub org_id: Uuid,
    pub outbox_id: Uuid,
    pub endpoint_id: Uuid,
    pub kind: String,
    pub status: String,
    pub attempts: i32,
    pub next_try_at: DateTime<Utc>,
    pub last_status: Option<i32>,
    pub last_error: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub delivered_at: Option<DateTime<Utc>>,
}

const RELEASE_ENDPOINT_COLS: &str = "id, org_id, url, kinds, enabled, secret, preset, created_by,
    created_at, updated_at";

const RELEASE_DELIVERY_COLS: &str = "id, org_id, outbox_id, endpoint_id, kind, status, attempts,
    next_try_at, last_status, last_error, created_at, updated_at, delivered_at";

/// Adds an endpoint of the organization. The secret is stored as the caller gives it. The preset
/// is "" (the signed JSON envelope), "slack", "discord" or "teams".
#[allow(clippy::too_many_arguments)]
pub async fn create_release_endpoint(
    pool: &PgPool,
    org_id: Uuid,
    url: &str,
    kinds: &[String],
    enabled: bool,
    secret: &str,
    preset: &str,
    created_by: Option<Uuid>,
) -> Result<ReleaseEndpoint, PdmError> {
    let sql = format!(
        "INSERT INTO release_message_endpoints (org_id, url, kinds, enabled, secret, preset, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING {RELEASE_ENDPOINT_COLS}"
    );
    sqlx::query_as::<_, ReleaseEndpoint>(&sql)
        .bind(org_id)
        .bind(url)
        .bind(kinds)
        .bind(enabled)
        .bind(secret)
        .bind(preset)
        .bind(created_by)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)
}

/// The endpoints of the organization, oldest first.
pub async fn list_release_endpoints(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<ReleaseEndpoint>, PdmError> {
    let sql = format!(
        "SELECT {RELEASE_ENDPOINT_COLS} FROM release_message_endpoints
         WHERE org_id = $1 ORDER BY created_at, id"
    );
    sqlx::query_as::<_, ReleaseEndpoint>(&sql)
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// One endpoint of the organization. `None` when it does not exist or is another organization's.
pub async fn get_release_endpoint(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<ReleaseEndpoint>, PdmError> {
    let sql = format!(
        "SELECT {RELEASE_ENDPOINT_COLS} FROM release_message_endpoints
         WHERE org_id = $1 AND id = $2"
    );
    sqlx::query_as::<_, ReleaseEndpoint>(&sql)
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Changes the given fields of an endpoint. A field given as `None` keeps its value. `None` when
/// no endpoint of the organization has this id.
#[allow(clippy::too_many_arguments)]
pub async fn update_release_endpoint(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    url: Option<&str>,
    kinds: Option<&[String]>,
    enabled: Option<bool>,
    preset: Option<&str>,
) -> Result<Option<ReleaseEndpoint>, PdmError> {
    let kinds: Option<Vec<String>> = kinds.map(|k| k.to_vec());
    let sql = format!(
        "UPDATE release_message_endpoints SET
            url = COALESCE($3, url),
            kinds = COALESCE($4, kinds),
            enabled = COALESCE($5, enabled),
            preset = COALESCE($6, preset),
            updated_at = now()
         WHERE org_id = $1 AND id = $2
         RETURNING {RELEASE_ENDPOINT_COLS}"
    );
    sqlx::query_as::<_, ReleaseEndpoint>(&sql)
        .bind(org_id)
        .bind(id)
        .bind(url)
        .bind(kinds)
        .bind(enabled)
        .bind(preset)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Replaces the stored secret of an endpoint. `None` when no endpoint of the organization has this id.
pub async fn set_release_endpoint_secret(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    secret: &str,
) -> Result<Option<ReleaseEndpoint>, PdmError> {
    let sql = format!(
        "UPDATE release_message_endpoints SET secret = $3, updated_at = now()
         WHERE org_id = $1 AND id = $2
         RETURNING {RELEASE_ENDPOINT_COLS}"
    );
    sqlx::query_as::<_, ReleaseEndpoint>(&sql)
        .bind(org_id)
        .bind(id)
        .bind(secret)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Deletes an endpoint of the organization. Its deliveries go with it. `false` when no endpoint
/// of the organization has this id.
pub async fn delete_release_endpoint(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<bool, PdmError> {
    let result = sqlx::query("DELETE FROM release_message_endpoints WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(result.rows_affected() > 0)
}

/// The newest deliveries of the organization, newest first. `endpoint_id` and `status` filter
/// when given. `limit` caps the count.
pub async fn list_release_deliveries(
    pool: &PgPool,
    org_id: Uuid,
    endpoint_id: Option<Uuid>,
    status: Option<&str>,
    limit: i64,
) -> Result<Vec<ReleaseDelivery>, PdmError> {
    let sql = format!(
        "SELECT {RELEASE_DELIVERY_COLS} FROM release_message_deliveries
         WHERE org_id = $1
           AND ($2::uuid IS NULL OR endpoint_id = $2)
           AND ($3::text IS NULL OR status = $3)
         ORDER BY created_at DESC, id DESC
         LIMIT $4"
    );
    sqlx::query_as::<_, ReleaseDelivery>(&sql)
        .bind(org_id)
        .bind(endpoint_id)
        .bind(status)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// One delivery of the organization, by id. `None` when it does not exist or is another
/// organization's.
pub async fn get_release_delivery(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<ReleaseDelivery>, PdmError> {
    let sql = format!(
        "SELECT {RELEASE_DELIVERY_COLS} FROM release_message_deliveries
         WHERE org_id = $1 AND id = $2"
    );
    sqlx::query_as::<_, ReleaseDelivery>(&sql)
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Sets a failed delivery of the organization to pending again, with no tries counted. The last
/// status and error stay until the next try. `None` when no failed delivery of the organization
/// has this id.
pub async fn retry_release_delivery(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<ReleaseDelivery>, PdmError> {
    let sql = format!(
        "UPDATE release_message_deliveries
         SET status = 'pending', attempts = 0, next_try_at = now(), updated_at = now()
         WHERE id = $1 AND org_id = $2 AND status = 'failed'
         RETURNING {RELEASE_DELIVERY_COLS}"
    );
    sqlx::query_as::<_, ReleaseDelivery>(&sql)
        .bind(id)
        .bind(org_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

// ── Handoff requests ─────────────────────────────────────────────────────────────

/// The item's part number, or `None` when the item does not exist or is another organization's.
pub async fn item_part_number(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar("SELECT part_number FROM items WHERE id = $1 AND org_id = $2")
        .bind(item_id)
        .bind(org_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// The item's part number inside the caller's transaction (for the message worker), or `None`
/// when the item does not exist or is another organization's.
pub async fn item_part_number_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar("SELECT part_number FROM items WHERE id = $1 AND org_id = $2")
        .bind(item_id)
        .bind(org_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(PdmError::Db)
}

/// One request that the holder of a check-out hands the item over (issue #189). The names are the
/// users' display names, or their emails when a display name is empty.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct HandoffRequest {
    pub id: Uuid,
    pub org_id: Uuid,
    pub item_id: Uuid,
    pub part_number: String,
    pub requested_by: Uuid,
    pub requested_by_name: String,
    pub holder_id: Uuid,
    pub holder_name: String,
    pub message: String,
    /// `open`, `answered` or `cancelled`.
    pub status: String,
    pub answer: String,
    pub answered_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub answered_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

const HANDOFF_COLS: &str = "h.id, h.org_id, h.item_id,
    (SELECT i.part_number FROM items i WHERE i.id = h.item_id) AS part_number,
    h.requested_by,
    (SELECT COALESCE(NULLIF(u.display_name, ''), u.email) FROM users u WHERE u.id = h.requested_by)
        AS requested_by_name,
    h.holder_id,
    (SELECT COALESCE(NULLIF(u.display_name, ''), u.email) FROM users u WHERE u.id = h.holder_id)
        AS holder_name,
    h.message, h.status, h.answer, h.answered_by, h.created_at, h.answered_at, h.updated_at";

/// The same columns for an `UPDATE handoff_requests ... RETURNING` (no alias).
const HANDOFF_ROW_COLS: &str = "id, org_id, item_id,
    (SELECT i.part_number FROM items i WHERE i.id = handoff_requests.item_id) AS part_number,
    requested_by,
    (SELECT COALESCE(NULLIF(u.display_name, ''), u.email) FROM users u
      WHERE u.id = handoff_requests.requested_by) AS requested_by_name,
    holder_id,
    (SELECT COALESCE(NULLIF(u.display_name, ''), u.email) FROM users u
      WHERE u.id = handoff_requests.holder_id) AS holder_name,
    message, status, answer, answered_by, created_at, answered_at, updated_at";

/// Adds an open handoff request. `NotFound` when the item is not one of the organization's.
pub async fn create_handoff_request(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    requested_by: Uuid,
    holder_id: Uuid,
    message: &str,
) -> Result<HandoffRequest, PdmError> {
    let sql = format!(
        "INSERT INTO handoff_requests (org_id, item_id, requested_by, holder_id, message)
         SELECT $1, $2, $3, $4, $5
          WHERE EXISTS (SELECT 1 FROM items WHERE id = $2 AND org_id = $1)
         RETURNING {HANDOFF_ROW_COLS}"
    );
    sqlx::query_as::<_, HandoffRequest>(&sql)
        .bind(org_id)
        .bind(item_id)
        .bind(requested_by)
        .bind(holder_id)
        .bind(message)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)?
        .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))
}

/// The open handoff request of the item, if any. An item has at most one open request at a time.
pub async fn open_handoff_for_item(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Option<HandoffRequest>, PdmError> {
    let sql = format!(
        "SELECT {HANDOFF_COLS} FROM handoff_requests h
         WHERE h.org_id = $1 AND h.item_id = $2 AND h.status = 'open'
         ORDER BY h.created_at DESC, h.id DESC LIMIT 1"
    );
    sqlx::query_as::<_, HandoffRequest>(&sql)
        .bind(org_id)
        .bind(item_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// The handoff requests of the item, open ones first and then the newest settled ones, at most
/// `limit` rows.
pub async fn list_item_handoffs(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    limit: i64,
) -> Result<Vec<HandoffRequest>, PdmError> {
    let sql = format!(
        "SELECT {HANDOFF_COLS} FROM handoff_requests h
         WHERE h.org_id = $1 AND h.item_id = $2
         ORDER BY (h.status = 'open') DESC, h.created_at DESC, h.id DESC
         LIMIT $3"
    );
    sqlx::query_as::<_, HandoffRequest>(&sql)
        .bind(org_id)
        .bind(item_id)
        .bind(limit)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// One handoff request of the organization, by id. `None` when it does not exist or is another
/// organization's.
pub async fn get_handoff_request(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<HandoffRequest>, PdmError> {
    let sql = format!(
        "SELECT {HANDOFF_COLS} FROM handoff_requests h WHERE h.org_id = $1 AND h.id = $2"
    );
    sqlx::query_as::<_, HandoffRequest>(&sql)
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// One handoff request inside the caller's transaction, for the message worker. `None` when it
/// does not exist or is another organization's.
pub async fn get_handoff_request_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<HandoffRequest>, PdmError> {
    let sql = format!(
        "SELECT {HANDOFF_COLS} FROM handoff_requests h WHERE h.org_id = $1 AND h.id = $2"
    );
    sqlx::query_as::<_, HandoffRequest>(&sql)
        .bind(org_id)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(PdmError::Db)
}

/// The holder answers an open request. `None` when the request is not open, is another
/// organization's, or the answering user is not its holder.
pub async fn answer_handoff_request(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    answered_by: Uuid,
    answer: &str,
) -> Result<Option<HandoffRequest>, PdmError> {
    let sql = format!(
        "UPDATE handoff_requests
            SET status = 'answered', answer = $3, answered_by = $4,
                answered_at = now(), updated_at = now()
          WHERE org_id = $1 AND id = $2 AND status = 'open' AND holder_id = $4
         RETURNING {HANDOFF_ROW_COLS}"
    );
    sqlx::query_as::<_, HandoffRequest>(&sql)
        .bind(org_id)
        .bind(id)
        .bind(answer)
        .bind(answered_by)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// The requester cancels their own open request. `None` when the request is not open, is another
/// organization's, or the caller is not its requester.
pub async fn cancel_handoff_request(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    user_id: Uuid,
) -> Result<Option<HandoffRequest>, PdmError> {
    let sql = format!(
        "UPDATE handoff_requests
            SET status = 'cancelled', updated_at = now()
          WHERE org_id = $1 AND id = $2 AND status = 'open' AND requested_by = $3
         RETURNING {HANDOFF_ROW_COLS}"
    );
    sqlx::query_as::<_, HandoffRequest>(&sql)
        .bind(org_id)
        .bind(id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

// ── Comments ─────────────────────────────────────────────────────────────

/// Comment on one of the organization's items; NotFound for any other item.
pub async fn add_comment(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    user_id: Uuid,
    body: &str,
) -> Result<ItemComment, PdmError> {
    sqlx::query_as::<_, ItemComment>(
        "INSERT INTO item_comments (item_id, user_id, body)
         SELECT $1, $2, $3 WHERE EXISTS (SELECT 1 FROM items WHERE id = $1 AND org_id = $4)
         RETURNING item_comments.id,
                   item_comments.item_id,
                   item_comments.user_id,
                   (SELECT COALESCE(NULLIF(u.display_name, ''), u.email)
                      FROM users u WHERE u.id = item_comments.user_id) AS author_name,
                   item_comments.body,
                   item_comments.created_at",
    )
    .bind(item_id)
    .bind(user_id)
    .bind(body)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))
}

pub async fn list_comments(pool: &PgPool, item_id: Uuid) -> Result<Vec<ItemComment>, PdmError> {
    sqlx::query_as::<_, ItemComment>(
        "SELECT c.id, c.item_id, c.user_id,
                COALESCE(NULLIF(u.display_name, ''), u.email) AS author_name,
                c.body, c.created_at
             FROM item_comments c JOIN users u ON u.id = c.user_id
            WHERE c.item_id = $1 ORDER BY c.created_at",
    )
    .bind(item_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Item updates (web workspace: edit metadata, move, reassign owner) ───

/// The SET clauses of [`update_item`], numbered as it binds them: `$1` is the item and `$2` the
/// organization, so the values start at `$3`. (They started at `$2`, so the first value was the
/// organization's id: a move wrote it into `folder_id` and every change failed.)
fn item_update_sets(
    description: bool,
    part_number: bool,
    folder_id: Option<Option<Uuid>>,
    owner_id: Option<Option<Uuid>>,
) -> Vec<String> {
    let mut sets: Vec<String> = vec!["updated_at = now()".to_string()];
    let mut param = 3usize;
    if description {
        sets.push(format!("description = ${param}"));
        param += 1;
    }
    if part_number {
        sets.push(format!("part_number = ${param}"));
        param += 1;
    }
    match folder_id {
        Some(Some(_)) => {
            sets.push(format!("folder_id = ${param}"));
            param += 1;
        }
        Some(None) => sets.push("folder_id = NULL".into()),
        None => {}
    }
    match owner_id {
        Some(Some(_)) => sets.push(format!("owner_id = ${param}")),
        Some(None) => sets.push("owner_id = NULL".into()),
        None => {}
    }
    sets
}

/// Update an item's mutable metadata. `None` fields are left unchanged;
/// `Some(None)` clears an optional field (folder / owner). A move takes the documents the
/// part owns with it (issue #83), so they stay stored under the part in its new folder.
pub async fn update_item(
    pool: &PgPool,
    item_id: Uuid,
    org_id: Uuid,
    description: Option<&str>,
    part_number: Option<&str>,
    folder_id: Option<Option<Uuid>>,
    owner_id: Option<Option<Uuid>>,
) -> Result<ItemSummary, PdmError> {
    // A folder must be in the item's own project and an owner in its organization: the foreign
    // keys alone accept any organization's.
    if let Some(Some(fid)) = folder_id {
        let in_project: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM folders f JOIN items i ON i.project_id = f.project_id
                             WHERE f.id = $1 AND f.org_id = $2 AND i.id = $3 AND i.org_id = $2)",
        )
        .bind(fid)
        .bind(org_id)
        .bind(item_id)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)?;
        if !in_project {
            return Err(PdmError::Validation(
                "the folder is not in this item's project".into(),
            ));
        }
    }
    if let Some(Some(oid)) = owner_id {
        let in_org: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND org_id = $2)")
                .bind(oid)
                .bind(org_id)
                .fetch_one(pool)
                .await
                .map_err(PdmError::Db)?;
        if !in_org {
            return Err(PdmError::Validation(
                "the owner is not in this organization".into(),
            ));
        }
    }
    if let Some(pn) = part_number
        && pn.trim().is_empty()
    {
        return Err(PdmError::Validation(
            "the part number cannot be empty".into(),
        ));
    }
    let sets =
        item_update_sets(description.is_some(), part_number.is_some(), folder_id, owner_id);
    let bind_description: Option<String> = description.map(str::to_string);
    let bind_part_number: Option<String> = part_number.map(str::to_string);
    let bind_folder: Option<Uuid> = folder_id.flatten();
    let bind_owner: Option<Uuid> = owner_id.flatten();
    if sets.len() == 1 {
        return get_item_summary(pool, item_id, org_id)
            .await?
            .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")));
    }
    let sql = format!(
        "UPDATE items SET {} WHERE id = $1 AND org_id = $2",
        sets.join(", ")
    );
    let mut q = sqlx::query(&sql).bind(item_id).bind(org_id);
    if let Some(d) = bind_description {
        q = q.bind(d);
    }
    if let Some(p) = bind_part_number.clone() {
        q = q.bind(p);
    }
    if let Some(f) = bind_folder {
        q = q.bind(f);
    }
    if let Some(o) = bind_owner {
        q = q.bind(o);
    }
    // The item and its owned documents move together, or not at all.
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let res = q.execute(&mut *tx).await.map_err(|e| {
        // The part number is unique per organization (as at create): a rename onto one another
        // item holds is the caller's conflict, not a server error. Only that constraint: a move
        // onto a name the folder already holds (`items_path_key_unique`) keeps its own message.
        let constraint = e.as_database_error().and_then(|d| d.constraint());
        if bind_part_number.is_some() && constraint == Some("items_org_id_part_number_key") {
            return PdmError::Conflict(format!(
                "part number {} already exists",
                bind_part_number.as_deref().unwrap_or("")
            ));
        }
        PdmError::Db(e)
    })?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    }
    if folder_id.is_some() {
        sqlx::query(
            "UPDATE items SET folder_id = $3
              WHERE document_of = $1 AND org_id = $2",
        )
        .bind(item_id)
        .bind(org_id)
        .bind(bind_folder)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    get_item_summary(pool, item_id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))
}

#[cfg(test)]
mod item_update_tests {
    use super::*;

    #[test]
    fn values_are_numbered_after_the_item_and_the_organization() {
        let f = Some(Uuid::nil());
        assert_eq!(
            item_update_sets(true, false, Some(f), Some(f)),
            vec![
                "updated_at = now()",
                "description = $3",
                "folder_id = $4",
                "owner_id = $5"
            ]
        );
        assert_eq!(
            item_update_sets(false, true, Some(f), Some(f)),
            vec![
                "updated_at = now()",
                "part_number = $3",
                "folder_id = $4",
                "owner_id = $5"
            ]
        );
        assert_eq!(
            item_update_sets(true, true, Some(None), None),
            vec![
                "updated_at = now()",
                "description = $3",
                "part_number = $4",
                "folder_id = NULL"
            ]
        );
        assert_eq!(
            item_update_sets(false, false, Some(f), None),
            vec!["updated_at = now()", "folder_id = $3"]
        );
        assert_eq!(
            item_update_sets(false, false, Some(None), Some(f)),
            vec!["updated_at = now()", "folder_id = NULL", "owner_id = $3"]
        );
        assert_eq!(
            item_update_sets(true, false, None, Some(None)),
            vec!["updated_at = now()", "description = $3", "owner_id = NULL"]
        );
        assert_eq!(
            item_update_sets(false, false, None, None),
            vec!["updated_at = now()"]
        );
    }
}

// ── Approvals (dashboard widget) ────────────────────────────────────────

pub async fn list_pending_approvals(
    pool: &PgPool,
    org_id: Uuid,
    limit: i32,
) -> Result<Vec<serde_json::Value>, PdmError> {
    type ApprovalRow = (
        Uuid,
        Option<Uuid>,
        Option<String>,
        Option<String>,
        DateTime<Utc>,
    );
    let rows: Vec<ApprovalRow> = sqlx::query_as(
        "SELECT ar.id, ar.item_id, i.part_number, i.description, ar.created_at
                 FROM approval_requests ar
                 LEFT JOIN items i ON i.id = ar.item_id AND i.org_id = ar.org_id
                WHERE ar.org_id = $1 AND ar.status = 'pending'
                  AND (ar.item_id IS NULL OR i.id IS NOT NULL)
                ORDER BY ar.created_at DESC LIMIT $2",
    )
    .bind(org_id)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(rows
        .into_iter()
        .map(|(id, item_id, part_number, description, created_at)| {
            serde_json::json!({
                "id": id,
                "item_id": item_id,
                "part_number": part_number,
                "description": description,
                "created_at": created_at,
            })
        })
        .collect())
}

// ── Approvals (decisions + inbox) ────────────────────────────────────────

/// SQL condition on `approval_requests ar`: the request names no item, or one of its own
/// organization's. Lists and counts leave out requests that name another organization's item.
const OWN_ITEM_REQUEST: &str = "(ar.item_id IS NULL OR EXISTS (SELECT 1 FROM items it
      WHERE it.id = ar.item_id AND it.org_id = ar.org_id))";

/// SQL expression on `approval_requests ar`: its assignees as JSON text, in the order they were
/// named, without ids that are not users of the request's organization. An older server stored
/// assignees unchecked, so a stored list can name another organization's users.
const OWN_ASSIGNEES: &str = "COALESCE((SELECT jsonb_agg(a.id ORDER BY a.n)
      FROM jsonb_array_elements_text(ar.assignees) WITH ORDINALITY AS a(id, n)
      JOIN users au ON au.id::text = a.id AND au.org_id = ar.org_id), '[]'::jsonb)::text";

/// BadRequest unless every assignee is an active user of the organization. The message is the
/// same for another organization's user, a deactivated user and an id that is no user.
async fn require_active_assignees(
    pool: &PgPool,
    org_id: Uuid,
    assignees: &[Uuid],
) -> Result<(), PdmError> {
    if assignees.is_empty() {
        return Ok(());
    }
    let refused: Option<Uuid> = sqlx::query_scalar(
        "SELECT a.id FROM unnest($2::uuid[]) WITH ORDINALITY AS a(id, n)
          WHERE NOT EXISTS (SELECT 1 FROM users u
                             WHERE u.id = a.id AND u.org_id = $1 AND u.active)
          ORDER BY a.n LIMIT 1",
    )
    .bind(org_id)
    .bind(assignees)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    match refused {
        Some(id) => Err(PdmError::BadRequest(format!(
            "assignee {id} is not an active user of this organization. Name active users only."
        ))),
        None => Ok(()),
    }
}

/// What a release that needs approval asks for. Approving the request releases exactly this.
pub struct ReleaseAsk<'a> {
    pub version_id: Uuid,
    /// `None`: the next revision label at approval.
    pub label: Option<&'a str>,
    /// `None`: the approver's note at approval.
    pub note: Option<&'a str>,
    /// The kind of release that approving the request makes.
    pub kind: ReleaseKind,
}

/// Raise an approval request for one of the organization's items; NotFound for any other item.
/// Assignees must be active users of the organization (BadRequest otherwise). With `release`,
/// the request keeps what the release asks for (its kind too) and the item goes into review,
/// together or not at all. The version must be the item's (NotFound) and the label must be new
/// for the item (Conflict). The request stores the item's values (see `item_snapshot_sql`) and
/// the documents the release would pin at the versions seen now (issue #83). Approving it
/// releases with those values and pins those documents; a change since the request refuses the
/// approve (409 `release_values_changed` / `release_documents_changed`). With `release`, it also
/// stores the item's state before the request, so a preliminary decision can give that state back.
pub async fn create_approval_request(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    requested_by: Option<Uuid>,
    assignees: &[Uuid],
    release: Option<&ReleaseAsk<'_>>,
) -> Result<pdm_core::ApprovalRequest, PdmError> {
    require_active_assignees(pool, org_id, assignees).await?;
    let assignees_json = serde_json::to_string(assignees).unwrap_or_else(|_| "[]".to_string());
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    if let Some(ask) = release {
        // The item lock keeps two requests from taking the same label at the same moment.
        sqlx::query("SELECT 1 FROM items WHERE id = $1 AND org_id = $2 FOR UPDATE")
            .bind(item_id)
            .bind(org_id)
            .execute(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
        let version_id = ask.version_id;
        require_org_refs(
            &mut tx,
            org_id,
            &[OrgRef::ItemVersion {
                item_id,
                version_id,
            }],
        )
        .await?;
        refuse_second_label(
            &mut tx,
            item_id,
            version_id,
            ask.kind,
            "Check in a new version, then release that version.",
        )
        .await?;
        refuse_older_production(&mut tx, item_id, version_id, ask.kind).await?;
        let pending_for_version: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM approval_requests
                             WHERE item_id = $1 AND status = 'pending' AND release_version_id = $2)",
        )
        .bind(item_id)
        .bind(version_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        if pending_for_version {
            return Err(PdmError::Conflict(
                "a pending approval request already asks to release this version. \
                 Decide that request first."
                    .into(),
            ));
        }
        if let Some(label) = ask.label {
            let (released, asked): (bool, bool) = sqlx::query_as(
                "SELECT EXISTS (SELECT 1 FROM file_revisions WHERE item_id = $1 AND label = $2),
                        EXISTS (SELECT 1 FROM approval_requests
                                 WHERE item_id = $1 AND status = 'pending' AND release_label = $2)",
            )
            .bind(item_id)
            .bind(label)
            .fetch_one(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
            if released {
                return Err(PdmError::Conflict(format!(
                    "revision label '{label}' already exists. Choose another label."
                )));
            }
            if asked {
                return Err(PdmError::Conflict(format!(
                    "a pending approval request already asks for revision label '{label}'. \
                     Choose another label, or decide that request first."
                )));
            }
        }
    }
    type CreatedRow = (
        Uuid,
        Uuid,
        Uuid,
        Option<Uuid>,
        String,
        DateTime<Utc>,
        Option<serde_json::Value>,
    );
    // The documents the request would pin (issue #83), captured under the item lock above:
    // approving the request pins exactly what the approver saw, and a document added, removed
    // or checked in since the request refuses the approve (release_documents_changed) instead
    // of pinning what no one reviewed. None for a request with no release.
    let mut release_documents: Option<serde_json::Value> = None;
    if release.is_some() {
        let docs = pinable_documents(&mut tx, org_id, item_id).await?;
        release_documents =
            Some(serde_json::to_value(&docs).map_err(|e| PdmError::Internal(e.to_string()))?);
    }
    // The state before the request is read only for a release. When another release request
    // already put the item in review, the state before is the state before that first request.
    let insert_sql = format!(
        "INSERT INTO approval_requests (org_id, item_id, requested_by, status, assignees,
                                        release_version_id, release_label, release_note,
                                        release_snapshot, release_kind, item_state_before,
                                        release_documents)
             SELECT $1, $2, $3, 'pending', $4::jsonb, $5, $6, $7, {snapshot}, $8,
                    CASE WHEN $5::uuid IS NULL THEN NULL
                         ELSE (SELECT CASE WHEN i.lifecycle_state = 'in_review'
                                           THEN COALESCE((SELECT ar.item_state_before
                                                            FROM approval_requests ar
                                                           WHERE ar.item_id = i.id
                                                             AND ar.status = 'pending'
                                                             AND ar.release_version_id IS NOT NULL
                                                             AND ar.item_state_before IS NOT NULL
                                                           ORDER BY ar.created_at LIMIT 1),
                                                         i.lifecycle_state)
                                           ELSE i.lifecycle_state END
                                 FROM items i WHERE i.id = $2) END,
                    $9::jsonb
              WHERE EXISTS (SELECT 1 FROM items WHERE id = $2 AND org_id = $1)
             RETURNING id, org_id, item_id, requested_by, status, created_at, release_snapshot",
        snapshot = item_snapshot_sql("$2")
    );
    let row: Option<CreatedRow> = sqlx::query_as(&insert_sql)
        .bind(org_id)
        .bind(item_id)
        .bind(requested_by)
        .bind(assignees_json)
        .bind(release.map(|ask| ask.version_id))
        .bind(release.and_then(|ask| ask.label))
        .bind(release.and_then(|ask| ask.note))
        .bind(release.map_or(ReleaseKind::Production, |ask| ask.kind).as_str())
        .bind(release_documents)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let Some((id, _org, req_item, requested_by, status, created_at, stored_snapshot)) = row else {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    };
    // A production release request checks the snapshot it stores. A refusal rolls back, so no
    // request is made and the item keeps its state.
    if let Some(ask) = release
        && ask.kind == ReleaseKind::Production
        && let Some(check) =
            check_release_properties(&mut tx, org_id, ask.version_id, stored_snapshot.as_ref()).await?
        && let Some(message) = check.refusal(&snapshot_part_number(stored_snapshot.as_ref()))
    {
        return Err(PdmError::conflict_because("properties_missing", message));
    }
    if release.is_some() {
        sqlx::query(
            "UPDATE items SET lifecycle_state = 'in_review', updated_at = now()
              WHERE id = $1 AND org_id = $2",
        )
        .bind(item_id)
        .bind(org_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(pdm_core::ApprovalRequest {
        id,
        org_id,
        item_id: Some(req_item),
        requested_by,
        status,
        assignees: assignees.to_vec(),
        created_at,
    })
}

/// List approval requests for an org, optionally filtered by status and by
/// "mine" (requested by or assigned to `user_id`).
#[allow(clippy::too_many_arguments)]
pub async fn list_approval_requests(
    pool: &PgPool,
    org_id: Uuid,
    status: Option<&str>,
    mine: Option<Uuid>,
    page: u32,
    limit: u32,
) -> Result<Paginated<pdm_core::ApprovalRequestSummary>, PdmError> {
    let offset = page.saturating_sub(1).saturating_mul(limit);

    // A request naming another organization's item is left out.
    let mut where_clauses: Vec<String> = vec![format!("ar.org_id = $1 AND {OWN_ITEM_REQUEST}")];
    let mut param: i32 = 2;
    if status.is_some() {
        where_clauses.push(format!("AND ar.status = ${param}"));
        param += 1;
    }
    if mine.is_some() {
        where_clauses.push(format!(
            "AND (ar.requested_by = ${param} OR ar.assignees @> ${}::jsonb)",
            param + 1
        ));
        param += 2;
    }
    let where_sql = where_clauses.join(" ");
    let limit_ph = param;
    let offset_ph = param + 1;

    // The requester and assignees are shown only when they are users of this organization.
    let data_sql = format!(
        "SELECT ar.id, ar.item_id, i.part_number, u.id,
                COALESCE(NULLIF(u.display_name, ''), u.email),
                {OWN_ASSIGNEES}, ar.status, ar.created_at, ar.release_snapshot, ar.release_kind,
                ar.release_documents
             FROM approval_requests ar
             LEFT JOIN items i ON i.id = ar.item_id AND i.org_id = ar.org_id
             LEFT JOIN users u ON u.id = ar.requested_by AND u.org_id = ar.org_id
             WHERE {where_sql}
             ORDER BY ar.created_at DESC
             LIMIT ${limit_ph} OFFSET ${offset_ph}"
    );
    let mut q = sqlx::query_as::<
        _,
        (
            Uuid,
            Option<Uuid>,
            Option<String>,
            Option<Uuid>,
            Option<String>,
            String,
            String,
            DateTime<Utc>,
            Option<serde_json::Value>,
            String,
            Option<serde_json::Value>,
        ),
    >(&data_sql);
    q = q.bind(org_id);
    if let Some(s) = status {
        q = q.bind(s);
    }
    if let Some(user_id) = mine {
        q = q.bind(user_id);
        q = q.bind(serde_json::json!([user_id]));
    }
    let rows = q
        .bind(i64::from(limit))
        .bind(i64::from(offset))
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)?;

    let count_sql = format!("SELECT count(*)::bigint FROM approval_requests ar WHERE {where_sql}");
    let mut cq = sqlx::query_scalar::<_, i64>(&count_sql);
    cq = cq.bind(org_id);
    if let Some(s) = status {
        cq = cq.bind(s);
    }
    if let Some(user_id) = mine {
        cq = cq.bind(user_id);
        cq = cq.bind(serde_json::json!([user_id]));
    }
    let total: i64 = cq.fetch_one(pool).await.map_err(PdmError::Db)?;

    let items: Vec<pdm_core::ApprovalRequestSummary> = rows
        .into_iter()
        .map(
            |(
                id,
                item_id,
                part_number,
                requested_by,
                requested_by_name,
                assignees_json,
                status,
                created_at,
                release_snapshot,
                release_kind,
                release_documents,
            )| {
                let assignees: Vec<Uuid> =
                    serde_json::from_str(&assignees_json).unwrap_or_default();
                pdm_core::ApprovalRequestSummary {
                    id,
                    item_id,
                    item_part_number: part_number,
                    requested_by,
                    requested_by_name,
                    assignees,
                    status,
                    created_at,
                    release_snapshot,
                    release_documents,
                    release_kind,
                }
            },
        )
        .collect();
    let has_more = i64::from(offset) + i64::try_from(items.len()).unwrap_or(i64::MAX) < total;

    Ok(Paginated {
        items,
        page,
        limit,
        total,
        has_more,
    })
}

/// A decision on an approval request and the revision an approval made.
#[derive(Debug)]
pub struct ApprovalOutcome {
    pub request: pdm_core::ApprovalRequest,
    /// The revision an approval released, and its version's sequence number.
    pub released: Option<(FileRevision, i32)>,
}

/// Record a decision on a pending request and act on its item, in one transaction. Approving
/// releases the item: the version, label, note and kind the request keeps, or else the newest
/// version, the next automatic label and `comment`. A production release moves the item to
/// released. A preliminary release leaves the item in review while another release request is
/// pending, and otherwise gives the item the state it had before the request. Rejecting a
/// production request, or a request with no release, puts the item back to WIP. Rejecting a
/// preliminary request gives the item the state it had before the request. If the release fails,
/// nothing is stored: the request stays pending, the item unchanged.
/// `is_lead` authorizes non-assignees (org admin/editor) when a request has
/// no assignees. Approving refuses (409 `release_values_changed` / `release_documents_changed`)
/// when the item's values or documents differ from what the request stored. A request with no
/// stored values (made before snapshots) releases the values at approval; one with no stored
/// documents (made before part documents) pins the documents at approval.
#[allow(clippy::too_many_arguments)]
pub async fn decide_approval_request(
    pool: &PgPool,
    org_id: Uuid,
    request_id: Uuid,
    user_id: Uuid,
    is_lead: bool,
    decision: &str,
    comment: &str,
) -> Result<ApprovalOutcome, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // Lock the item before the request, in the order that deleting an item takes, so a decision
    // and a delete cannot deadlock.
    sqlx::query(
        "SELECT 1 FROM items
          WHERE org_id = $2
            AND id = (SELECT item_id FROM approval_requests WHERE id = $1 AND org_id = $2)
            FOR UPDATE",
    )
    .bind(request_id)
    .bind(org_id)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;

    type LockedRow = (
        Uuid,
        Option<Uuid>,
        Option<Uuid>,
        String,
        String,
        DateTime<Utc>,
        String,
        Option<String>,
    );
    // A request naming another organization's item is treated as missing. The requester and
    // assignees are answered only when they are users of this organization.
    let row: Option<LockedRow> = sqlx::query_as(&format!(
        "SELECT ar.id, ar.item_id,
                (SELECT ru.id FROM users ru WHERE ru.id = ar.requested_by AND ru.org_id = ar.org_id),
                ar.status, {OWN_ASSIGNEES}, ar.created_at, ar.release_kind, ar.item_state_before
             FROM approval_requests ar
            WHERE ar.id = $1 AND ar.org_id = $2
              AND (ar.item_id IS NULL
                   OR EXISTS (SELECT 1 FROM items i WHERE i.id = ar.item_id AND i.org_id = ar.org_id))
              FOR UPDATE OF ar"
    ))
    .bind(request_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some((
        id,
        item_id,
        requested_by,
        status,
        assignees_json,
        created_at,
        release_kind,
        item_state_before,
    )) = row
    else {
        return Err(PdmError::NotFound(format!("approval request {request_id}")));
    };
    if status != "pending" {
        return Err(PdmError::Conflict(format!(
            "approval request {request_id} is already {status}"
        )));
    }
    if decision != "approve" && decision != "reject" {
        return Err(PdmError::Validation(
            "decision must be 'approve' or 'reject'".into(),
        ));
    }
    let assignees: Vec<Uuid> = serde_json::from_str(&assignees_json).unwrap_or_default();
    if !assignees.contains(&user_id) && !is_lead {
        return Err(PdmError::Forbidden(
            "you are not an assignee of this approval request".into(),
        ));
    }

    sqlx::query(
        "INSERT INTO approval_decisions (request_id, user_id, decision, comment)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(request_id)
    .bind(user_id)
    .bind(decision)
    .bind(comment)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let _ = sqlx::query("UPDATE approval_requests SET status = $1 WHERE id = $2")
        .bind(decision)
        .bind(request_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;

    let kind = ReleaseKind::parse(&release_kind).unwrap_or(ReleaseKind::Production);
    let mut released = None;
    if let Some(item_id) = item_id {
        if decision == "approve" {
            let read_sql = format!(
                "SELECT release_version_id, release_label, release_note, release_snapshot,
                        release_documents,
                        {}
                   FROM approval_requests WHERE id = $1",
                item_snapshot_sql("$2")
            );
            type AskedRow = (
                Option<Uuid>,
                Option<String>,
                Option<String>,
                Option<serde_json::Value>,
                Option<serde_json::Value>,
                Option<serde_json::Value>,
            );
            let (asked_version, asked_label, asked_note, stored_snapshot, asked_documents, current_snapshot): AskedRow =
                sqlx::query_as(&read_sql)
                    .bind(request_id)
                    .bind(item_id)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(PdmError::Db)?;
            let changed_snapshot = match (&stored_snapshot, &current_snapshot) {
                (Some(stored), Some(current)) if stored != current => Some((stored, current)),
                _ => None,
            };
            if let Some((stored, current)) = changed_snapshot {
                let changed = changed_values(stored, current).join(", ");
                let part = current
                    .get("part_number")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                return Err(PdmError::conflict_because(
                    "release_values_changed",
                    format!(
                        "The values of {part} changed after the release request: {changed}. \
                         The request keeps the values that the approver saw. \
                         Reject this request, then ask for the release again."
                    ),
                ));
            }
            // The documents the request pinned (issue #83): approving pins exactly what the
            // approver saw. A document added, removed or checked in since the request refuses
            // the approve, the way a values change does. A request made before part documents
            // stores none: it pins the part's documents at approval, as before.
            if let Some(asked) = &asked_documents {
                let asked: Vec<PinableDocument> = serde_json::from_value(asked.clone())
                    .map_err(|e| PdmError::Internal(format!("the request's stored documents: {e}")))?;
                let current = pinable_documents(&mut tx, org_id, item_id).await?;
                if asked != current {
                    let changed = document_pin_changes(&asked, &current).join(", ");
                    let part = current_snapshot
                        .as_ref()
                        .and_then(|s| s.get("part_number"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    return Err(PdmError::conflict_because(
                        "release_documents_changed",
                        format!(
                            "The documents of {part} changed after the release request: {changed}. \
                             The request keeps the documents that the approver saw. \
                             Reject this request, then ask for the release again."
                        ),
                    ));
                }
            }
            let version: Option<(Uuid, i32)> = sqlx::query_as(
                "SELECT v.id, v.seq FROM file_versions v JOIN files f ON f.id = v.file_id
                  WHERE f.item_id = $1 AND ($2::uuid IS NULL OR v.id = $2)
                  ORDER BY v.seq DESC LIMIT 1",
            )
            .bind(item_id)
            .bind(asked_version)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
            let Some((version_id, seq)) = version else {
                return Err(PdmError::NotFound(
                    "the item has no checked-in version to release. \
                     Check in a version and approve again, or reject this request."
                        .into(),
                ));
            };
            refuse_second_label(
                &mut tx,
                item_id,
                version_id,
                kind,
                "Reject this request. To release again, check in a new version and ask for its \
                 release.",
            )
            .await?;
            // This also refuses the approve of an older pending request after a newer version was released.
            refuse_older_production(&mut tx, item_id, version_id, kind)
                .await
                .map_err(|e| match e {
                    PdmError::Conflict(m) => PdmError::Conflict(format!("{m} Reject this request.")),
                    other => other,
                })?;
            let note = asked_note
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| comment.to_string());
            let revision = release_revision_in(
                &mut tx,
                org_id,
                item_id,
                asked_label.as_deref(),
                version_id,
                Some(user_id),
                &note,
                kind,
                stored_snapshot.as_ref(),
                Some(id),
            )
            .await
            .map_err(|e| match e {
                PdmError::Conflict(m) => PdmError::Conflict(format!(
                    "{m}. Reject this request, then ask for the release again with another label."
                )),
                PdmError::ConflictBecause { reason: "properties_missing", message } => {
                    PdmError::conflict_because(
                        "properties_missing",
                        format!(
                            "{message} Reject this request first, because it keeps the values that the approver saw."
                        ),
                    )
                }
                other => other,
            })?;
            released = Some((revision, seq));
            if kind == ReleaseKind::Preliminary {
                restore_state_before(&mut tx, org_id, item_id, item_state_before.as_deref()).await?;
            }
        } else if kind == ReleaseKind::Preliminary {
            restore_state_before(&mut tx, org_id, item_id, item_state_before.as_deref()).await?;
        } else {
            // Rejecting moves the item out of review only. A released item stays released.
            sqlx::query(
                "UPDATE items SET lifecycle_state = 'wip', updated_at = now()
                  WHERE id = $1 AND org_id = $2 AND lifecycle_state = 'in_review'",
            )
            .bind(item_id)
            .bind(org_id)
            .execute(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
        }
    }

    tx.commit().await.map_err(PdmError::Db)?;

    Ok(ApprovalOutcome {
        request: pdm_core::ApprovalRequest {
            id,
            org_id,
            item_id,
            requested_by,
            status: decision.to_string(),
            assignees,
            created_at,
        },
        released,
    })
}

/// Give an item the state it had before a preliminary request put it in review. Only when the
/// item is still in review and no other release request is pending. Otherwise the item keeps
/// its state, because another request still holds it in review. `None` (a request from before
/// the migration) gives 'wip'.
async fn restore_state_before(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
    item_id: Uuid,
    state_before: Option<&str>,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE items SET lifecycle_state = COALESCE($3::text, 'wip'), updated_at = now()
          WHERE id = $1 AND org_id = $2 AND lifecycle_state = 'in_review'
            AND NOT EXISTS (SELECT 1 FROM approval_requests ar
                             WHERE ar.item_id = $1 AND ar.status = 'pending'
                               AND ar.release_version_id IS NOT NULL)",
    )
    .bind(item_id)
    .bind(org_id)
    .bind(state_before)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

// ── Materials ────────────────────────────────────────────────────────────

pub async fn get_material(
    pool: &PgPool,
    org_id: Uuid,
    name: &str,
) -> Result<Option<Material>, PdmError> {
    sqlx::query_as::<_, Material>(
        "SELECT id, org_id, name, density FROM materials WHERE org_id = $1 AND name = $2",
    )
    .bind(org_id)
    .bind(name)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn upsert_material(
    pool: &PgPool,
    org_id: Uuid,
    name: &str,
    density: Option<f64>,
) -> Result<Material, PdmError> {
    sqlx::query_as::<_, Material>(
        "INSERT INTO materials (org_id, name, density)
         VALUES ($1, $2, $3)
         ON CONFLICT (org_id, name)
         DO UPDATE SET density = EXCLUDED.density
         RETURNING id, org_id, name, density",
    )
    .bind(org_id)
    .bind(name)
    .bind(density)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Part number prefixes (org → category → part-number prefix) ────────

pub async fn list_part_number_prefixes(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<PartNumberPrefix>, PdmError> {
    sqlx::query_as::<_, PartNumberPrefix>(
        "SELECT id, org_id, category, prefix, created_at, updated_at
             FROM part_number_prefixes WHERE org_id = $1 ORDER BY category",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn upsert_part_number_prefix(
    pool: &PgPool,
    org_id: Uuid,
    category: &str,
    prefix: &str,
) -> Result<PartNumberPrefix, PdmError> {
    sqlx::query_as::<_, PartNumberPrefix>(
        "INSERT INTO part_number_prefixes (org_id, category, prefix)
         VALUES ($1, $2, $3)
         ON CONFLICT (org_id, category)
         DO UPDATE SET prefix = EXCLUDED.prefix, updated_at = now()
         RETURNING id, org_id, category, prefix, created_at, updated_at",
    )
    .bind(org_id)
    .bind(category)
    .bind(prefix)
    .fetch_one(pool)
    .await
    .map_err(|e| {
        if e.to_string().contains("duplicate key") {
            PdmError::Conflict(format!(
                "prefix {prefix} is already used by another category"
            ))
        } else {
            PdmError::Db(e)
        }
    })
}

pub async fn delete_part_number_prefix(
    pool: &PgPool,
    org_id: Uuid,
    category: &str,
) -> Result<bool, PdmError> {
    let result =
        sqlx::query("DELETE FROM part_number_prefixes WHERE org_id = $1 AND category = $2")
            .bind(org_id)
            .bind(category)
            .execute(pool)
            .await
            .map_err(PdmError::Db)?;
    Ok(result.rows_affected() > 0)
}

// ── Manufacturing registry (machines, post-processors, tools) ───────────

pub async fn list_machines(pool: &PgPool, org_id: Uuid) -> Result<Vec<Machine>, PdmError> {
    sqlx::query_as::<_, Machine>("SELECT * FROM machines WHERE org_id = $1 ORDER BY name")
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_machine(
    pool: &PgPool,
    org_id: Uuid,
    name: &str,
    kind: &str,
    manufacturer: Option<&str>,
    model: Option<&str>,
    controller: Option<&str>,
    capabilities: Option<&serde_json::Value>,
    work_envelope: Option<&serde_json::Value>,
    axes: &[String],
    materials: &[String],
    maintenance_status: Option<&str>,
) -> Result<Machine, PdmError> {
    sqlx::query_as::<_, Machine>(
        "INSERT INTO machines (org_id, name, kind, manufacturer, model, controller, capabilities,
                               work_envelope, axes, materials, maintenance_status)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING *",
    )
    .bind(org_id)
    .bind(name)
    .bind(kind)
    .bind(manufacturer)
    .bind(model)
    .bind(controller)
    .bind(capabilities)
    .bind(work_envelope)
    .bind(axes)
    .bind(materials)
    .bind(maintenance_status)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_machine(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<Machine>, PdmError> {
    sqlx::query_as::<_, Machine>("SELECT * FROM machines WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

pub async fn list_tools(pool: &PgPool, org_id: Uuid) -> Result<Vec<Tool>, PdmError> {
    sqlx::query_as::<_, Tool>("SELECT * FROM tools WHERE org_id = $1 ORDER BY name")
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_tool(
    pool: &PgPool,
    org_id: Uuid,
    name: &str,
    kind: &str,
    description: Option<&str>,
    vendor: Option<&str>,
    part_number: Option<&str>,
    link: Option<&str>,
    units: &str,
    rotation: &str,
    flutes: Option<i32>,
    tool_material: Option<&str>,
    tool_number: Option<i32>,
    dimensions: Option<&serde_json::Value>,
    cutting_params: Option<&serde_json::Value>,
    material_compatibility: &[String],
    inventory: i32,
    tool_life: Option<&serde_json::Value>,
) -> Result<Tool, PdmError> {
    sqlx::query_as::<_, Tool>(
        "INSERT INTO tools (org_id, name, kind, description, vendor, part_number, link, units,
                            rotation, flutes, tool_material, tool_number, dimensions,
                            cutting_params, material_compatibility, inventory, tool_life)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
         RETURNING *",
    )
    .bind(org_id)
    .bind(name)
    .bind(kind)
    .bind(description)
    .bind(vendor)
    .bind(part_number)
    .bind(link)
    .bind(units)
    .bind(rotation)
    .bind(flutes)
    .bind(tool_material)
    .bind(tool_number)
    .bind(dimensions)
    .bind(cutting_params)
    .bind(material_compatibility)
    .bind(inventory)
    .bind(tool_life)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_tool(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Option<Tool>, PdmError> {
    sqlx::query_as::<_, Tool>("SELECT * FROM tools WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_tool(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    name: &str,
    kind: &str,
    description: Option<&str>,
    vendor: Option<&str>,
    part_number: Option<&str>,
    link: Option<&str>,
    units: &str,
    rotation: &str,
    flutes: Option<i32>,
    tool_material: Option<&str>,
    tool_number: Option<i32>,
    dimensions: Option<&serde_json::Value>,
    cutting_params: Option<&serde_json::Value>,
    material_compatibility: &[String],
    inventory: i32,
    tool_life: Option<&serde_json::Value>,
) -> Result<Tool, PdmError> {
    sqlx::query_as::<_, Tool>(
        "UPDATE tools SET name = $3, kind = $4, description = $5, vendor = $6, part_number = $7,
                          link = $8, units = $9, rotation = $10, flutes = $11, tool_material = $12,
                          tool_number = $13, dimensions = $14, cutting_params = $15,
                          material_compatibility = $16, inventory = $17, tool_life = $18,
                          updated_at = now()
         WHERE org_id = $1 AND id = $2 RETURNING *",
    )
    .bind(org_id)
    .bind(id)
    .bind(name)
    .bind(kind)
    .bind(description)
    .bind(vendor)
    .bind(part_number)
    .bind(link)
    .bind(units)
    .bind(rotation)
    .bind(flutes)
    .bind(tool_material)
    .bind(tool_number)
    .bind(dimensions)
    .bind(cutting_params)
    .bind(material_compatibility)
    .bind(inventory)
    .bind(tool_life)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn delete_tool(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<(), PdmError> {
    let res = sqlx::query("DELETE FROM tools WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound("tool".into()));
    }
    Ok(())
}

// ── Tool cutting data (speeds + feedrates per material/finish) ──────────

#[allow(clippy::too_many_arguments)]
pub async fn create_cutting_data(
    pool: &PgPool,
    tool_id: Uuid,
    label: Option<&str>,
    material: Option<&str>,
    finish: Option<&str>,
    spindle_speed: Option<f64>,
    surface_speed: Option<f64>,
    ramp_spindle_speed: Option<f64>,
    cutting_feedrate: Option<f64>,
    feed_per_tooth: Option<f64>,
    lead_in_feedrate: Option<f64>,
    lead_out_feedrate: Option<f64>,
    transition_feedrate: Option<f64>,
    ramp_feedrate: Option<f64>,
    ramp_angle: Option<f64>,
    plunge_feedrate: Option<f64>,
    plunge_feed_per_rev: Option<f64>,
) -> Result<ToolCuttingData, PdmError> {
    sqlx::query_as::<_, ToolCuttingData>(
        "INSERT INTO tool_cutting_data (tool_id, label, material, finish, spindle_speed,
             surface_speed, ramp_spindle_speed, cutting_feedrate, feed_per_tooth,
             lead_in_feedrate, lead_out_feedrate, transition_feedrate, ramp_feedrate,
             ramp_angle, plunge_feedrate, plunge_feed_per_rev)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         RETURNING *",
    )
    .bind(tool_id)
    .bind(label)
    .bind(material)
    .bind(finish)
    .bind(spindle_speed)
    .bind(surface_speed)
    .bind(ramp_spindle_speed)
    .bind(cutting_feedrate)
    .bind(feed_per_tooth)
    .bind(lead_in_feedrate)
    .bind(lead_out_feedrate)
    .bind(transition_feedrate)
    .bind(ramp_feedrate)
    .bind(ramp_angle)
    .bind(plunge_feedrate)
    .bind(plunge_feed_per_rev)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_cutting_data(
    pool: &PgPool,
    tool_id: Uuid,
) -> Result<Vec<ToolCuttingData>, PdmError> {
    sqlx::query_as::<_, ToolCuttingData>(
        "SELECT * FROM tool_cutting_data WHERE tool_id = $1 ORDER BY created_at",
    )
    .bind(tool_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn update_cutting_data(
    pool: &PgPool,
    tool_id: Uuid,
    id: Uuid,
    label: Option<&str>,
    material: Option<&str>,
    finish: Option<&str>,
    spindle_speed: Option<f64>,
    surface_speed: Option<f64>,
    ramp_spindle_speed: Option<f64>,
    cutting_feedrate: Option<f64>,
    feed_per_tooth: Option<f64>,
    lead_in_feedrate: Option<f64>,
    lead_out_feedrate: Option<f64>,
    transition_feedrate: Option<f64>,
    ramp_feedrate: Option<f64>,
    ramp_angle: Option<f64>,
    plunge_feedrate: Option<f64>,
    plunge_feed_per_rev: Option<f64>,
) -> Result<ToolCuttingData, PdmError> {
    sqlx::query_as::<_, ToolCuttingData>(
        "UPDATE tool_cutting_data SET label = $3, material = $4, finish = $5, spindle_speed = $6,
             surface_speed = $7, ramp_spindle_speed = $8, cutting_feedrate = $9, feed_per_tooth = $10,
             lead_in_feedrate = $11, lead_out_feedrate = $12, transition_feedrate = $13,
             ramp_feedrate = $14, ramp_angle = $15, plunge_feedrate = $16,
             plunge_feed_per_rev = $17, updated_at = now()
         WHERE tool_id = $1 AND id = $2 RETURNING *",
    )
    .bind(tool_id)
    .bind(id)
    .bind(label)
    .bind(material)
    .bind(finish)
    .bind(spindle_speed)
    .bind(surface_speed)
    .bind(ramp_spindle_speed)
    .bind(cutting_feedrate)
    .bind(feed_per_tooth)
    .bind(lead_in_feedrate)
    .bind(lead_out_feedrate)
    .bind(transition_feedrate)
    .bind(ramp_feedrate)
    .bind(ramp_angle)
    .bind(plunge_feedrate)
    .bind(plunge_feed_per_rev)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn delete_cutting_data(pool: &PgPool, tool_id: Uuid, id: Uuid) -> Result<(), PdmError> {
    let res = sqlx::query("DELETE FROM tool_cutting_data WHERE tool_id = $1 AND id = $2")
        .bind(tool_id)
        .bind(id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound("cutting data".into()));
    }
    Ok(())
}

// ── Tool documents ──────────────────────────────────────────────────────

pub async fn create_tool_document(
    pool: &PgPool,
    tool_id: Uuid,
    filename: &str,
    blob_id: Uuid,
    size_bytes: i64,
    content_type: Option<&str>,
) -> Result<ToolDocument, PdmError> {
    sqlx::query_as::<_, ToolDocument>(
        "INSERT INTO tool_documents (tool_id, filename, blob_id, size_bytes, content_type)
         VALUES ($1, $2, $3, $4, $5) RETURNING *",
    )
    .bind(tool_id)
    .bind(filename)
    .bind(blob_id)
    .bind(size_bytes)
    .bind(content_type)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_tool_documents(
    pool: &PgPool,
    tool_id: Uuid,
) -> Result<Vec<ToolDocument>, PdmError> {
    sqlx::query_as::<_, ToolDocument>(
        "SELECT * FROM tool_documents WHERE tool_id = $1 ORDER BY created_at",
    )
    .bind(tool_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_tool_document(
    pool: &PgPool,
    tool_id: Uuid,
    id: Uuid,
) -> Result<Option<ToolDocument>, PdmError> {
    sqlx::query_as::<_, ToolDocument>("SELECT * FROM tool_documents WHERE tool_id = $1 AND id = $2")
        .bind(tool_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

pub async fn delete_tool_document(pool: &PgPool, tool_id: Uuid, id: Uuid) -> Result<(), PdmError> {
    let res = sqlx::query("DELETE FROM tool_documents WHERE tool_id = $1 AND id = $2")
        .bind(tool_id)
        .bind(id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound("document".into()));
    }
    Ok(())
}

pub async fn list_post_processors(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<PostProcessor>, PdmError> {
    sqlx::query_as::<_, PostProcessor>(
        "SELECT * FROM post_processors WHERE org_id = $1 ORDER BY name",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn create_post_processor(
    pool: &PgPool,
    org_id: Uuid,
    name: &str,
    version: Option<&str>,
    dialect: Option<&str>,
    machine_kind: Option<&str>,
) -> Result<PostProcessor, PdmError> {
    sqlx::query_as::<_, PostProcessor>(
        "INSERT INTO post_processors (org_id, name, version, dialect, machine_kind)
         VALUES ($1, $2, $3, $4, $5) RETURNING *",
    )
    .bind(org_id)
    .bind(name)
    .bind(version)
    .bind(dialect)
    .bind(machine_kind)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Manufacturing execution chain (setup → CAM → NC → job → inspection) ─

pub async fn list_mfg_setups(pool: &PgPool, org_id: Uuid) -> Result<Vec<MfgSetup>, PdmError> {
    sqlx::query_as::<_, MfgSetup>(
        "SELECT * FROM mfg_setups WHERE org_id = $1 ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_mfg_setup(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    file_version_id: Option<Uuid>,
    name: &str,
    stock: Option<&serde_json::Value>,
    workholding: Option<&str>,
    wcs: Option<&str>,
) -> Result<MfgSetup, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let mut refs = vec![OrgRef::Item(item_id)];
    refs.extend(file_version_id.map(|version_id| OrgRef::ItemVersion {
        item_id,
        version_id,
    }));
    require_org_refs(&mut conn, org_id, &refs).await?;
    sqlx::query_as::<_, MfgSetup>(
        "INSERT INTO mfg_setups (org_id, item_id, file_version_id, name, stock, workholding, wcs)
         VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING *",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(file_version_id)
    .bind(name)
    .bind(stock)
    .bind(workholding)
    .bind(wcs)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_cam_projects(pool: &PgPool, org_id: Uuid) -> Result<Vec<CamProject>, PdmError> {
    sqlx::query_as::<_, CamProject>(
        "SELECT * FROM cam_projects WHERE org_id = $1 ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Create a CAM project under a setup. `generator` and `generator_version` name the CAM client
/// that makes its programs. Both are optional, and each is checked like an NC program's.
#[allow(clippy::too_many_arguments)]
pub async fn create_cam_project(
    pool: &PgPool,
    org_id: Uuid,
    mfg_setup_id: Uuid,
    name: &str,
    source: Option<&str>,
    tool_ids: &[Uuid],
    generator: Option<&str>,
    generator_version: Option<&str>,
) -> Result<CamProject, PdmError> {
    let prov = check_nc_provenance(&NcProgramProvenance {
        generator: generator.map(str::to_string),
        generator_version: generator_version.map(str::to_string),
        ..Default::default()
    })?;
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let mut refs = vec![OrgRef::MfgSetup(mfg_setup_id)];
    refs.extend(tool_ids.iter().copied().map(OrgRef::Tool));
    require_org_refs(&mut conn, org_id, &refs).await?;
    sqlx::query_as::<_, CamProject>(
        "INSERT INTO cam_projects (org_id, mfg_setup_id, name, source, tool_ids,
            generator, generator_version)
         VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING *",
    )
    .bind(org_id)
    .bind(mfg_setup_id)
    .bind(name)
    .bind(source)
    .bind(tool_ids)
    .bind(&prov.generator)
    .bind(&prov.generator_version)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

// ── CAM project events ──────────────────────────────────────────────────

/// The event names a CAM project event may hold.
pub const CAM_EVENTS: [&str; 2] = ["built", "refreshed"];

/// The earliest `happened_at`, Unix seconds (2020-01-01 UTC).
const CAM_EVENT_EARLIEST: i64 = 1_577_836_800;

/// A build or refresh of a CAM project as the client sends it (`POST /cam-projects/{id}/events`).
#[derive(Debug, Clone, Deserialize)]
pub struct CamProjectEventIn {
    /// Made by the client: sending it again is the same record.
    pub id: Uuid,
    /// `built` or `refreshed`.
    pub event: String,
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub sha256: String,
    /// The input versions the project used. The same shape and checks as an NC program's.
    #[serde(default)]
    pub inputs: Vec<NcProgramInputIn>,
    /// Messages the client raised while it built the project.
    #[serde(default)]
    pub warnings: Vec<String>,
    /// When the client made the event, Unix seconds.
    pub happened_at: i64,
}

/// A CAM project event as stored. `outdated` is true when the item has a newer version than the
/// event's version, or an input has a newer version than its pinned one.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct CamProjectEvent {
    pub id: Uuid,
    pub org_id: Uuid,
    pub cam_project_id: Uuid,
    pub event: String,
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub sha256: String,
    pub inputs: serde_json::Value,
    pub warnings: Vec<String>,
    pub by_user: Option<Uuid>,
    pub happened_at: DateTime<Utc>,
    pub received_at: DateTime<Utc>,
    pub outdated: bool,
}

/// The stored event with its `outdated` flag. Each version is compared with the newer versions of
/// its own file, by `seq`.
const CAM_EVENT_SELECT: &str = "SELECT e.id, e.org_id, e.cam_project_id, e.event, e.item_id,
    e.file_version_id, e.sha256, e.inputs, e.warnings, e.by_user, e.happened_at, e.received_at,
    (EXISTS (SELECT 1 FROM file_versions v WHERE v.file_id = fv.file_id AND v.seq > fv.seq)
     OR EXISTS (SELECT 1 FROM jsonb_array_elements(e.inputs) AS j
                  JOIN file_versions pv ON pv.id = (j->>'file_version_id')::uuid
                 WHERE EXISTS (SELECT 1 FROM file_versions v
                                WHERE v.file_id = pv.file_id AND v.seq > pv.seq))) AS outdated
  FROM cam_project_events e
  JOIN file_versions fv ON fv.id = e.file_version_id";

/// The 409 for a CAM project event id that another project or organization holds.
fn cam_event_id_taken() -> PdmError {
    PdmError::conflict_because("id_taken", "this CAM project event id is taken. Make a new one")
}

/// Check a CAM project event that needs no database. Returns the cleaned warnings and inputs, in
/// the same shape an NC program uses. `now` is the server time.
pub fn check_cam_project_event(
    input: &CamProjectEventIn,
    now: DateTime<Utc>,
) -> Result<NcProgramProvenance, PdmError> {
    if !CAM_EVENTS.contains(&input.event.as_str()) {
        return Err(PdmError::Validation("the event must be built or refreshed".into()));
    }
    let sha = input.sha256.to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PdmError::Validation(
            "the sha256 must be 64 hexadecimal characters".into(),
        ));
    }
    if input.happened_at < CAM_EVENT_EARLIEST
        || input.happened_at > now.timestamp() + Duration::days(1).num_seconds()
    {
        return Err(PdmError::Validation("happened_at is outside the expected range".into()));
    }
    check_nc_provenance(&NcProgramProvenance {
        id: None,
        generator: None,
        generator_version: None,
        warnings: input.warnings.clone(),
        inputs: input.inputs.clone(),
        checks: Vec::new(),
        router_sheet: None,
    })
}

/// One stored event by id, in this organization.
async fn fetch_cam_project_event(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<CamProjectEvent>, PdmError> {
    sqlx::query_as::<_, CamProjectEvent>(&format!("{CAM_EVENT_SELECT} WHERE e.org_id = $1 AND e.id = $2"))
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Record a build or refresh of a CAM project. The bool is true when this id was recorded before
/// for the same project, and then nothing changes. The version must be a version of the setup's
/// item, and its digest must be `sha256`. A refresh moves the setup to the new version. The event
/// and the setup move happen in one transaction. NotFound when the project is not in the
/// organization.
pub async fn record_cam_project_event(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
    by_user: Uuid,
    input: &CamProjectEventIn,
    now: DateTime<Utc>,
) -> Result<(CamProjectEvent, bool), PdmError> {
    let prov = check_cam_project_event(input, now)?;
    let sha = input.sha256.to_ascii_lowercase();
    let happened_at = DateTime::<Utc>::from_timestamp(input.happened_at, 0)
        .ok_or_else(|| PdmError::Validation("happened_at isn't a time".into()))?;
    if let Some(existing) = fetch_cam_project_event(pool, org_id, input.id).await? {
        return if existing.cam_project_id == project_id {
            Ok((existing, true))
        } else {
            Err(cam_event_id_taken())
        };
    }
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let setup: Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT p.mfg_setup_id, s.item_id FROM cam_projects p
           JOIN mfg_setups s ON s.id = p.mfg_setup_id
          WHERE p.org_id = $1 AND p.id = $2",
    )
    .bind(org_id)
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some((setup_id, setup_item)) = setup else {
        return Err(PdmError::NotFound(format!("CAM project {project_id}")));
    };
    if setup_item != input.item_id {
        return Err(PdmError::Validation("the version is not of the setup's item".into()));
    }
    if let Some(reason) =
        pinned_version_problem(&mut tx, org_id, input.item_id, input.file_version_id, &sha).await?
    {
        return Err(PdmError::Validation(reason.into()));
    }
    for (n, pinned) in prov.inputs.iter().enumerate() {
        check_nc_program_input(&mut tx, org_id, n + 1, pinned).await?;
    }
    let inputs: Vec<serde_json::Value> = prov
        .inputs
        .iter()
        .map(|i| {
            serde_json::json!({
                "role": i.role,
                "item_id": i.item_id,
                "file_version_id": i.file_version_id,
                "sha256": i.sha256,
            })
        })
        .collect();
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO cam_project_events (id, org_id, cam_project_id, event, item_id, file_version_id,
            sha256, inputs, warnings, by_user, happened_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
         ON CONFLICT (id) DO NOTHING RETURNING id",
    )
    .bind(input.id)
    .bind(org_id)
    .bind(project_id)
    .bind(&input.event)
    .bind(input.item_id)
    .bind(input.file_version_id)
    .bind(&sha)
    .bind(serde_json::Value::Array(inputs))
    .bind(&prov.warnings)
    .bind(by_user)
    .bind(happened_at)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if inserted.is_none() {
        // The id is stored already. Its row is read from the pool after this transaction ends.
        drop(tx);
        return match fetch_cam_project_event(pool, org_id, input.id).await? {
            Some(row) if row.cam_project_id == project_id => Ok((row, true)),
            _ => Err(cam_event_id_taken()),
        };
    }
    if input.event == "refreshed" {
        sqlx::query(
            "UPDATE mfg_setups SET file_version_id = $1, updated_at = now()
              WHERE id = $2 AND org_id = $3",
        )
        .bind(input.file_version_id)
        .bind(setup_id)
        .bind(org_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    let row = fetch_cam_project_event(pool, org_id, input.id)
        .await?
        .ok_or_else(|| PdmError::Internal("the CAM project event was not stored".into()))?;
    Ok((row, false))
}

/// The events of one CAM project, newest `happened_at` first. NotFound when the project is not in
/// the organization.
pub async fn list_cam_project_events(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Uuid,
) -> Result<Vec<CamProjectEvent>, PdmError> {
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM cam_projects WHERE org_id = $1 AND id = $2")
            .bind(org_id)
            .bind(project_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    if exists.is_none() {
        return Err(PdmError::NotFound(format!("CAM project {project_id}")));
    }
    sqlx::query_as::<_, CamProjectEvent>(&format!(
        "{CAM_EVENT_SELECT} WHERE e.org_id = $1 AND e.cam_project_id = $2
         ORDER BY e.happened_at DESC, e.received_at DESC"
    ))
    .bind(org_id)
    .bind(project_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_nc_programs(pool: &PgPool, org_id: Uuid) -> Result<Vec<NcProgram>, PdmError> {
    list_nc_programs_filtered(pool, org_id, None, None).await
}

/// The NC programs of the organization, newest first. `item_id` and `cam_project_id` keep only
/// the programs of that item or CAM project. None keeps every program.
pub async fn list_nc_programs_filtered(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Option<Uuid>,
    cam_project_id: Option<Uuid>,
) -> Result<Vec<NcProgram>, PdmError> {
    sqlx::query_as::<_, NcProgram>(
        "SELECT * FROM nc_programs
          WHERE org_id = $1
            AND ($2::uuid IS NULL OR item_id = $2)
            AND ($3::uuid IS NULL OR cam_project_id = $3)
          ORDER BY created_at DESC",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(cam_project_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Where used in manufacturing ─────────────────────────────────────────

/// The records that pin a version of one item: its NC programs, the nests that hold it and the
/// production jobs that run its NC programs. Each row names the version it uses. `version_seq`
/// is v5, and `version` and `revision` give the design change or minor update tag. An NC
/// program or a job without a recorded version has none. Each list holds the newest
/// `WHERE_USED_LIMIT` rows. Every join keeps to the organization and to the item's own versions.
#[derive(Debug, Clone, Serialize, Default)]
pub struct WhereUsed {
    pub nc_programs: Vec<WhereUsedNcProgram>,
    pub nests: Vec<WhereUsedNest>,
    pub production_jobs: Vec<WhereUsedJob>,
    /// The items whose newest version uses a version of this item.
    pub assemblies: Vec<WhereUsedAssembly>,
    /// The released parents: the releases whose version pins a version of this item.
    pub released_parents: Vec<WhereUsedRelease>,
    /// The parts that use this item as a document: the part it belongs to (issue #83 owned
    /// documents) and the parts that link to it as a shared document.
    pub document_parts: Vec<WhereUsedDocument>,
}

/// A part that uses an item as a document (issue #83): it owns the document (`owned`, the part
/// it belongs to) or links to it as a shared document (`role` is the link's role).
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WhereUsedDocument {
    pub item_id: Uuid,
    pub part_number: String,
    pub description: String,
    pub owned: bool,
    pub role: String,
}

/// An item whose newest version uses a version of the item. `version` is that version's `seq`.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WhereUsedAssembly {
    pub item_id: Uuid,
    pub item_number: String,
    pub version_id: Uuid,
    pub version: i32,
}

/// A release of a part that pins a version of an item. The JSON shows the item's newer release as
/// `newer_release`. The two raw fields hold it while the query runs.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WhereUsedRelease {
    pub revision_id: Uuid,
    pub item_id: Uuid,
    pub part_number: String,
    pub label: String,
    pub kind: String,
    pub released_at: DateTime<Utc>,
    pub state: String,
    pub version_id: Uuid,
    pub version: i32,
    pub uses_version_id: Uuid,
    pub uses_version: i32,
    pub kind_of_use: String,
    pub occurrences: i32,
    pub child_release_label: Option<String>,
    pub child_release_kind: Option<String>,
    #[serde(skip)]
    pub newer_release_label: Option<String>,
    #[serde(skip)]
    pub newer_release_version: Option<i32>,
    /// The item's newest production release, when its version is newer than the one pinned.
    #[sqlx(skip)]
    pub newer_release: Option<WhereUsedNewerRelease>,
}

/// The newer production release of an item that a released parent pins an older version of.
#[derive(Debug, Clone, Serialize)]
pub struct WhereUsedNewerRelease {
    pub label: String,
    pub version: i32,
}

/// The most rows each where-used list returns.
pub const WHERE_USED_LIMIT: i64 = 200;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WhereUsedNcProgram {
    pub id: Uuid,
    pub machine: Option<String>,
    pub released: bool,
    pub outdated: bool,
    pub created_at: DateTime<Utc>,
    pub version_seq: Option<i32>,
    pub version: Option<i32>,
    pub revision: Option<i32>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WhereUsedNest {
    pub id: Uuid,
    pub name: String,
    pub status: String,
    pub stale: bool,
    pub quantity: i64,
    pub created_at: DateTime<Utc>,
    pub version_seq: Option<i32>,
    pub version: Option<i32>,
    pub revision: Option<i32>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct WhereUsedJob {
    pub id: Uuid,
    pub nc_program_id: Uuid,
    pub machine: Option<String>,
    pub status: String,
    pub operator: Option<String>,
    pub created_at: DateTime<Utc>,
    pub version_seq: Option<i32>,
    pub version: Option<i32>,
    pub revision: Option<i32>,
}

/// Where an item of the organization is used in manufacturing, newest first.
pub async fn where_used(pool: &PgPool, org_id: Uuid, item_id: Uuid) -> Result<WhereUsed, PdmError> {
    let nc_programs = sqlx::query_as::<_, WhereUsedNcProgram>(
        "SELECT p.id, m.name AS machine, p.released, p.outdated, p.created_at,
                fv.seq AS version_seq, fv.version, fv.revision
           FROM nc_programs p
           LEFT JOIN machines m ON m.id = p.machine_id AND m.org_id = p.org_id
           LEFT JOIN files f ON f.item_id = p.item_id
           LEFT JOIN file_versions fv ON fv.id = p.file_version_id AND fv.file_id = f.id
          WHERE p.org_id = $1 AND p.item_id = $2
          ORDER BY p.created_at DESC
          LIMIT $3",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(WHERE_USED_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    // One row for each nest and version: a nest can hold two versions of the same item.
    // Filler copies count when they were placed: a filler line's quantity is only a limit.
    let nests = sqlx::query_as::<_, WhereUsedNest>(
        "SELECT n.id, n.name, n.status, n.stale,
                SUM(GREATEST(CASE WHEN np.filler THEN 0 ELSE np.quantity END,
                    (SELECT COUNT(*) FROM laser_nest_placements pl
                      WHERE pl.nest_id = np.nest_id AND pl.part_index = np.ordinal)))::BIGINT AS quantity,
                n.created_at,
                fv.seq AS version_seq, fv.version, fv.revision
           FROM laser_nest_parts np
           JOIN laser_nests n ON n.id = np.nest_id AND n.org_id = np.org_id
           LEFT JOIN files f ON f.item_id = np.item_id
           LEFT JOIN file_versions fv ON fv.id = np.file_version_id AND fv.file_id = f.id
          WHERE np.org_id = $1 AND np.item_id = $2
          GROUP BY n.id, n.name, n.status, n.stale, n.created_at, fv.seq, fv.version, fv.revision
          ORDER BY n.created_at DESC, fv.seq DESC
          LIMIT $3",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(WHERE_USED_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    // A job runs one NC program, so it uses the version that program pins.
    let production_jobs = sqlx::query_as::<_, WhereUsedJob>(
        "SELECT j.id, j.nc_program_id, m.name AS machine, j.status, j.operator, j.created_at,
                fv.seq AS version_seq, fv.version, fv.revision
           FROM production_jobs j
           JOIN nc_programs p ON p.id = j.nc_program_id AND p.org_id = j.org_id
           LEFT JOIN machines m ON m.id = j.machine_id AND m.org_id = j.org_id
           LEFT JOIN files f ON f.item_id = p.item_id
           LEFT JOIN file_versions fv ON fv.id = p.file_version_id AND fv.file_id = f.id
          WHERE j.org_id = $1 AND p.item_id = $2
          ORDER BY j.created_at DESC
          LIMIT $3",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(WHERE_USED_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    let assemblies = where_used_assemblies(pool, org_id, item_id).await?;
    let released_parents = where_used_releases(pool, org_id, item_id).await?;
    let document_parts = document_where_used(pool, org_id, item_id).await?;
    Ok(WhereUsed {
        nc_programs,
        nests,
        production_jobs,
        assemblies,
        released_parents,
        document_parts,
    })
}

/// The items of `org_id` whose newest version uses a version of `item_id`. Each item is listed
/// once, with the newest version that uses it. The list holds `WHERE_USED_LIMIT` rows, by part number.
pub async fn where_used_assemblies(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<WhereUsedAssembly>, PdmError> {
    sqlx::query_as::<_, WhereUsedAssembly>(
        "SELECT a.item_id, a.item_number, a.version_id, a.version FROM (
            SELECT DISTINCT ON (i.id) i.id AS item_id, i.part_number AS item_number,
                   hv.id AS version_id, hv.seq AS version
              FROM version_references r
              JOIN file_versions used ON used.id = r.to_version_id
              JOIN files uf ON uf.id = used.file_id
              JOIN file_versions hv ON hv.id = r.from_version_id
              JOIN files f ON f.id = hv.file_id
              JOIN items i ON i.id = f.item_id
             WHERE uf.item_id = $1 AND i.org_id = $2
               AND hv.seq = (SELECT MAX(x.seq) FROM file_versions x WHERE x.file_id = f.id)
             ORDER BY i.id, hv.seq DESC
        ) a
        ORDER BY a.item_number, a.item_id
        LIMIT $3",
    )
    .bind(item_id)
    .bind(org_id)
    .bind(WHERE_USED_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The released parents of `item_id`: each release whose version pins a version of the item. A
/// release made before the BOM table has no line here, so its child release is None. Each release
/// has one row. When it pins more than one version of the item, the row shows the newest one. The
/// list holds `WHERE_USED_LIMIT` rows: current releases first, then by part number, newest first.
pub async fn where_used_releases(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<WhereUsedRelease>, PdmError> {
    let mut rows = sqlx::query_as::<_, WhereUsedRelease>(
        "SELECT x.revision_id, x.item_id, x.part_number, x.label, x.kind, x.released_at, x.state,
                x.version_id, x.version, x.uses_version_id, x.uses_version, x.kind_of_use,
                x.occurrences, x.child_release_label, x.child_release_kind,
                x.newer_release_label, x.newer_release_version
           FROM (
             SELECT DISTINCT ON (r.id)
                    r.id AS revision_id, r.item_id,
                    COALESCE(NULLIF(r.snapshot->>'part_number', ''), pi.part_number) AS part_number,
                    r.label, r.kind, r.released_at,
                    CASE WHEN pi.lifecycle_state = 'obsolete' THEN 'obsolete'
                         WHEN r.id = (SELECT r2.id FROM file_revisions r2
                                       WHERE r2.item_id = r.item_id
                                         AND r2.kind = r.kind
                                       ORDER BY r2.released_at DESC, r2.id DESC LIMIT 1)
                         THEN 'current'
                         ELSE 'superseded' END AS state,
                    pv.id AS version_id, pv.seq AS version,
                    uv.id AS uses_version_id, uv.seq AS uses_version,
                    vr.kind AS kind_of_use, vr.occurrences,
                    bl.child_revision_label AS child_release_label,
                    bl.child_revision_kind AS child_release_kind,
                    CASE WHEN n.seq > uv.seq THEN n.label END AS newer_release_label,
                    CASE WHEN n.seq > uv.seq THEN n.seq END AS newer_release_version
               FROM file_revisions r
               JOIN items pi ON pi.id = r.item_id AND pi.org_id = $1
               JOIN file_versions pv ON pv.id = r.version_id
               JOIN version_references vr ON vr.from_version_id = pv.id
               JOIN file_versions uv ON uv.id = vr.to_version_id
               JOIN files uf ON uf.id = uv.file_id AND uf.item_id = $2
               JOIN items ci ON ci.id = uf.item_id AND ci.org_id = $1
               LEFT JOIN LATERAL (SELECT l.child_revision_label, l.child_revision_kind
                                    FROM release_bom_lines l
                                   WHERE l.revision_id = r.id AND l.child_version_id = uv.id
                                   LIMIT 1) bl ON TRUE
               LEFT JOIN LATERAL (SELECT nr.label, nv.seq
                                    FROM file_revisions nr
                                    JOIN file_versions nv ON nv.id = nr.version_id
                                   WHERE nr.item_id = $2 AND nr.kind = 'production'
                                   ORDER BY nv.seq DESC, nr.released_at DESC, nr.id DESC
                                   LIMIT 1) n ON TRUE
              ORDER BY r.id, uv.seq DESC
           ) x
          ORDER BY (x.state = 'current') DESC, x.part_number, x.released_at DESC, x.revision_id
          LIMIT $3",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(WHERE_USED_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    for row in &mut rows {
        row.newer_release = row
            .newer_release_label
            .clone()
            .zip(row.newer_release_version)
            .map(|(label, version)| WhereUsedNewerRelease { label, version });
    }
    Ok(rows)
}

/// The parts that use `item_id` as a document (issue #83): the part the document belongs to
/// (`owned`, from `items.document_of`) and the parts that link to it as a shared document
/// (`document_links`). Ordered by part number, like the other where-used lists.
pub async fn document_where_used(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<WhereUsedDocument>, PdmError> {
    sqlx::query_as::<_, WhereUsedDocument>(
        "SELECT p.id AS item_id, p.part_number, p.description, true AS owned, 'owned' AS role
           FROM items p
          WHERE p.org_id = $1 AND p.document_of = $2
          UNION ALL
          SELECT p.id, p.part_number, p.description, false, l.role
            FROM document_links l
            JOIN items p ON p.id = l.item_id
           WHERE l.org_id = $1 AND l.document_id = $2
           ORDER BY part_number, item_id
           LIMIT $3",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(WHERE_USED_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Impact view and re-link (issue #184) ─────────────────────────────────
//
// Before a rename, a move or a new revision, the portal shows what the item affects: the
// assemblies and drawings that use it, the linked manufacturing records and document parts, and
// the links that will break. After a new version, the users of the old version can be re-linked
// to it: each picked user gets a new revision of its own whose references point at the new
// version. Versions never change, so a re-link never edits an old version: it makes the next one.

/// The operation an impact view reports breaks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImpactOp {
    /// Renaming the item's part number. References point at versions and paths, not at the part
    /// number, so nothing breaks.
    Rename,
    /// Moving the item to another folder. Its path changes, so links held by name may not
    /// resolve any more.
    Move,
    /// Checking in a new version of the item. Users of the old version then point at an older
    /// version, and can be re-linked to the new one.
    Revise,
}

impl ImpactOp {
    /// The operation a `?op=` query names, or `None` for an unknown one.
    pub fn parse(s: &str) -> Option<ImpactOp> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rename" => Some(ImpactOp::Rename),
            "move" => Some(ImpactOp::Move),
            "revise" => Some(ImpactOp::Revise),
            _ => None,
        }
    }
}

/// What an item affects (issue #184): the users of its versions and the links that a planned
/// operation breaks. The manufacturing lists are the rows of [`where_used`]; the assembly rows
/// are richer: each names the version of the item the using head pins, and whether the using
/// item is released or checked out.
#[derive(Debug, Clone, Serialize)]
pub struct ItemImpact {
    /// The items whose head version uses a version of this item, one row per version it uses.
    pub assemblies: Vec<ImpactAssembly>,
    pub nc_programs: Vec<WhereUsedNcProgram>,
    pub nests: Vec<WhereUsedNest>,
    pub production_jobs: Vec<WhereUsedJob>,
    pub document_parts: Vec<WhereUsedDocument>,
    /// The head versions of the using items that hold a link to this item by name (its file
    /// name or its path), which the PDM cannot match to a version. A rename or a move can leave
    /// these unresolvable.
    pub unresolved_references: Vec<ImpactUnresolved>,
}

/// One version of one item that uses a version of the impacted item. `version_id`/`version` are
/// the using item's head version; `uses_version_id`/`uses_version` are the version of the
/// impacted item it pins. `released` says the using head has a production release, `locked` that
/// the using item has a live lease.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ImpactAssembly {
    pub item_id: Uuid,
    pub part_number: String,
    pub description: String,
    pub version_id: Uuid,
    pub version: i32,
    /// How the using head uses the impacted item: `model`, `assembly` or `drawing`.
    pub kind: String,
    pub occurrences: i32,
    pub uses_version_id: Uuid,
    pub uses_version: i32,
    pub released: bool,
    pub locked: bool,
}

/// One held link to the impacted item that the PDM holds by name only, as the head version of a
/// using item recorded it.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ImpactUnresolved {
    pub name: String,
    pub kind: String,
    pub occurrences: i32,
    pub item_id: Uuid,
    pub part_number: String,
    pub version_id: Uuid,
    pub version: i32,
}

/// The impact view of one item of the organization: its users, and the held links that name it.
/// The lists hold `WHERE_USED_LIMIT` rows each. An item with no file has no path and no held
/// links, so its unresolved list is empty.
pub async fn item_impact(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<ItemImpact, PdmError> {
    let used = where_used(pool, org_id, item_id).await?;
    // One row per version of the item that a using head pins. The using version is the head of
    // its file, so history stays out of the view.
    let assemblies = sqlx::query_as::<_, ImpactAssembly>(
        "SELECT i.id AS item_id, i.part_number, i.description,
                hv.id AS version_id, hv.seq AS version,
                r.kind, r.occurrences,
                r.to_version_id AS uses_version_id, used.seq AS uses_version,
                EXISTS (SELECT 1 FROM file_revisions fr
                         WHERE fr.version_id = hv.id AND fr.kind = 'production') AS released,
                EXISTS (SELECT 1 FROM file_locks l
                         WHERE l.item_id = i.id AND l.lease_expires_at > now()) AS locked
           FROM version_references r
           JOIN file_versions used ON used.id = r.to_version_id
           JOIN files uf ON uf.id = used.file_id
           JOIN file_versions hv ON hv.id = r.from_version_id
           JOIN files f ON f.id = hv.file_id
           JOIN items i ON i.id = f.item_id
          WHERE uf.item_id = $1 AND i.org_id = $2
            AND hv.seq = (SELECT MAX(x.seq) FROM file_versions x WHERE x.file_id = f.id)
          ORDER BY i.part_number, i.id, used.seq
          LIMIT $3",
    )
    .bind(item_id)
    .bind(org_id)
    .bind(WHERE_USED_LIMIT)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    // The links held by name: a reference whose name is the item's path, or whose last segment
    // is the item's file name (both without case, and with `\` read as `/`). This is a report,
    // not a match: two items in different folders with the same file name both show up.
    let mut unresolved_references = Vec::new();
    if let Some(file) = get_file(pool, item_id).await? {
        let path = item_path(pool, org_id, item_id).await?;
        let whole = path.unwrap_or_else(|| file.filename.clone());
        unresolved_references = sqlx::query_as::<_, ImpactUnresolved>(
            "SELECT u.name, u.kind, u.occurrences,
                    i.id AS item_id, i.part_number,
                    hv.id AS version_id, hv.seq AS version
               FROM version_unresolved_references u
               JOIN file_versions hv ON hv.id = u.from_version_id
               JOIN files f ON f.id = hv.file_id
               JOIN items i ON i.id = f.item_id
              WHERE i.org_id = $2
                AND hv.seq = (SELECT MAX(x.seq) FROM file_versions x WHERE x.file_id = f.id)
                AND (lower(replace(u.name, '\', '/')) = lower($3)
                     OR lower(reverse(split_part(reverse(replace(u.name, '\', '/')), '/', 1))) = lower($4))
              ORDER BY i.part_number, i.id, u.name
              LIMIT $5",
        )
        .bind(item_id)
        .bind(org_id)
        .bind(&whole)
        .bind(&file.filename)
        .bind(WHERE_USED_LIMIT)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)?;
    }
    Ok(ItemImpact {
        assemblies,
        nc_programs: used.nc_programs,
        nests: used.nests,
        production_jobs: used.production_jobs,
        document_parts: used.document_parts,
        unresolved_references,
    })
}

/// One link that breaks under a planned operation (issue #184). `kind` is `assembly` (the
/// reference points at an older version after a new revision), `nc_program` or `nest` (flagged
/// outdated or stale when a design change is checked in), or `unresolved_reference` (the link is
/// held by name and a rename or a move can leave it unresolvable). The id fields name what they
/// can: the using item, the record itself, the version pinned, and the name held.
#[derive(Debug, Clone, Serialize)]
pub struct ImpactBreak {
    pub kind: &'static str,
    pub item_id: Option<Uuid>,
    pub part_number: Option<String>,
    pub record_id: Option<Uuid>,
    pub uses_version_id: Option<Uuid>,
    pub uses_version: Option<i32>,
    pub name: Option<String>,
    /// What the break is, in one sentence for the portal.
    pub detail: String,
}

/// The links that break under `op`, from the impact view itself. `head_seq` is the seq of the
/// item's head version, which a revise compares the pinned versions with; `None` (an item with
/// no version yet) breaks nothing.
///
/// - `revise`: the assemblies that pin the head version, and the NC programs and nests that pin
///   it (the last two only when a design change is checked in — a minor update leaves them).
/// - `rename`: nothing. A part number is not a name a link is held by.
/// - `move`: the links held by name, which the move can leave unresolvable.
pub fn impact_breaks(
    impact: &ItemImpact,
    op: ImpactOp,
    head_seq: Option<i32>,
) -> Vec<ImpactBreak> {
    let mut breaks = Vec::new();
    match op {
        ImpactOp::Rename => {}
        ImpactOp::Move => {
            for u in &impact.unresolved_references {
                breaks.push(ImpactBreak {
                    kind: "unresolved_reference",
                    item_id: Some(u.item_id),
                    part_number: Some(u.part_number.clone()),
                    record_id: None,
                    uses_version_id: None,
                    uses_version: None,
                    name: Some(u.name.clone()),
                    detail: format!(
                        "holds the link as “{}”, which the move can leave unresolvable",
                        u.name
                    ),
                });
            }
        }
        ImpactOp::Revise => {
            if let Some(head) = head_seq {
                for a in impact.assemblies.iter().filter(|a| a.uses_version == head) {
                    breaks.push(ImpactBreak {
                        kind: "assembly",
                        item_id: Some(a.item_id),
                        part_number: Some(a.part_number.clone()),
                        record_id: None,
                        uses_version_id: Some(a.uses_version_id),
                        uses_version: Some(a.uses_version),
                        name: None,
                        detail: format!("pins v{head}; after the new version it points at an older version"),
                    });
                }
                for p in impact.nc_programs.iter().filter(|p| p.version_seq == Some(head)) {
                    breaks.push(ImpactBreak {
                        kind: "nc_program",
                        item_id: None,
                        part_number: None,
                        record_id: Some(p.id),
                        uses_version_id: None,
                        uses_version: None,
                        name: None,
                        detail: format!("pins v{head}; a design change flags it outdated"),
                    });
                }
                for n in impact.nests.iter().filter(|n| n.version_seq == Some(head)) {
                    breaks.push(ImpactBreak {
                        kind: "nest",
                        item_id: None,
                        part_number: None,
                        record_id: Some(n.id),
                        uses_version_id: None,
                        uses_version: None,
                        name: None,
                        detail: format!("pins v{head}; a design change marks it stale"),
                    });
                }
            }
        }
    }
    breaks
}

/// What a re-link was asked to point at: one version of the impacted item.
#[derive(Debug, Clone, Serialize)]
pub struct RelinkTarget {
    pub item_id: Uuid,
    pub part_number: String,
    pub version_id: Uuid,
    pub seq: i32,
    pub version: i32,
    pub revision: i32,
}

/// One item that was re-linked: its new version, and the version it replaces.
#[derive(Debug, Clone, Serialize)]
pub struct RelinkedUser {
    pub item_id: Uuid,
    pub part_number: String,
    pub from_version_id: Uuid,
    pub from_seq: i32,
    pub version_id: Uuid,
    pub seq: i32,
}

/// One item that was not re-linked, and why: `archived`, `checked_out` (a live lease — the
/// holder's base would go stale), `released` (the head has a production release; a released
/// parent moves only through a change action), `newer_pinned` (the head already pins a newer
/// version than the target), `up_to_date` (the head already pins the target), or `changed` (the
/// head moved or stopped using the item while the request ran).
#[derive(Debug, Clone, Serialize)]
pub struct RelinkSkipped {
    pub item_id: Uuid,
    pub part_number: String,
    pub reason: &'static str,
}

/// What [`relink_item`] did: the target, the items re-linked and the items skipped.
#[derive(Debug, Clone, Serialize)]
pub struct RelinkOutcome {
    pub target: RelinkTarget,
    pub relinked: Vec<RelinkedUser>,
    pub skipped: Vec<RelinkSkipped>,
}

/// The head of one item, with the facts a re-link verdict needs: the live lease, the production
/// release of the head, whether the head uses the impacted item, whether it pins the target
/// version, and the newest version of the impacted item it pins.
#[derive(Debug, Clone, sqlx::FromRow)]
struct RelinkCandidate {
    item_id: Uuid,
    part_number: String,
    archived: bool,
    head_version_id: Uuid,
    head_seq: i32,
    uses_item: bool,
    pins_target: bool,
    max_pinned_seq: Option<i32>,
    locked: bool,
    released: bool,
}

/// The SELECT of [`relink_item`]'s verdict query: the head of an item with its re-link facts.
/// `$1` is the organization, `$2` the impacted item and `$3` the target version. The list form
/// adds `WHERE i.org_id = $1 AND <uses_item>`; the per-item form adds `WHERE i.id = $4 AND
/// i.org_id = $1`.
const RELINK_CANDIDATE_BODY: &str = "SELECT i.id AS item_id, i.part_number,
               i.archived_at IS NOT NULL AS archived,
               hv.id AS head_version_id, hv.seq AS head_seq,
               EXISTS (SELECT 1 FROM version_references r
                        JOIN file_versions used ON used.id = r.to_version_id
                        JOIN files uf ON uf.id = used.file_id
                       WHERE r.from_version_id = hv.id AND uf.item_id = $2) AS uses_item,
               EXISTS (SELECT 1 FROM version_references r
                        JOIN file_versions used ON used.id = r.to_version_id
                       WHERE r.from_version_id = hv.id AND r.to_version_id = $3) AS pins_target,
               (SELECT MAX(used.seq) FROM version_references r
                 JOIN file_versions used ON used.id = r.to_version_id
                 JOIN files uf ON uf.id = used.file_id
                WHERE r.from_version_id = hv.id AND uf.item_id = $2) AS max_pinned_seq,
               EXISTS (SELECT 1 FROM file_locks l
                        WHERE l.item_id = i.id AND l.lease_expires_at > now()) AS locked,
               EXISTS (SELECT 1 FROM file_revisions fr
                        WHERE fr.version_id = hv.id AND fr.kind = 'production') AS released
          FROM items i
          JOIN files f ON f.item_id = i.id
          JOIN file_versions hv ON hv.id = (SELECT x.id FROM file_versions x
                                             WHERE x.file_id = f.id ORDER BY x.seq DESC LIMIT 1)";

/// The verdict query for every user of the impacted item, by part number.
fn relink_candidates_sql() -> String {
    format!(
        "{RELINK_CANDIDATE_BODY}
         WHERE i.org_id = $1
           AND EXISTS (SELECT 1 FROM version_references r
                        JOIN file_versions used ON used.id = r.to_version_id
                        JOIN files uf ON uf.id = used.file_id
                       WHERE r.from_version_id = hv.id AND uf.item_id = $2)
         ORDER BY i.part_number, i.id"
    )
}

/// The verdict query for one item: its head may have moved since the list was read.
fn relink_candidate_sql() -> String {
    format!("{RELINK_CANDIDATE_BODY} WHERE i.id = $4 AND i.org_id = $1")
}

/// The reason an item is not re-linked, in the order the checks run. `None` re-links it.
fn relink_skip_reason(c: &RelinkCandidate, target_seq: i32) -> Option<&'static str> {
    if c.archived {
        return Some("archived");
    }
    if !c.uses_item {
        return Some("changed");
    }
    if c.locked {
        return Some("checked_out");
    }
    if c.released {
        return Some("released");
    }
    if c.max_pinned_seq.is_some_and(|seq| seq > target_seq) {
        return Some("newer_pinned");
    }
    if c.pins_target {
        return Some("up_to_date");
    }
    None
}

/// Re-link the users of one item to one of its versions (issue #184).
///
/// Every item whose head version uses a version of `item_id` and does not already pin
/// `to_version_id` gets a new version of its own: the next revision of its head (the same bytes,
/// the same major version), whose references are the head's references with every reference to
/// `item_id` replaced by `to_version_id` (merged per version: one row per referenced version,
/// `assembly` if one use is, else `model` if one is, else `drawing`, and its count the uses that
/// are not drawings, or the drawings when the item is only drawn, as the agent counts them).
/// The unresolved references, the measurements, the thumbnail and the derived exports carry over
/// as they are: the bytes do not change. Each item is one transaction, and its row is locked
/// first, so a head that moves meanwhile is re-checked and the item skipped as `changed` when it
/// no longer qualifies.
///
/// `to_version_id` names the version to point at; `None` takes the head of `item_id`.
/// `item_ids`, when given, restricts the request to those items (each must be a user of
/// `item_id`, else the request is refused before anything is written); `None` re-links every
/// user that qualifies. The audit row is `item.relinked`, one per re-linked item.
pub async fn relink_item(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    item_id: Uuid,
    to_version_id: Option<Uuid>,
    item_ids: Option<&[Uuid]>,
) -> Result<RelinkOutcome, PdmError> {
    // The impacted item and its target version.
    let target_item = get_item(pool, item_id, org_id)
        .await?
        .ok_or_else(|| PdmError::NotFound(format!("item {item_id}")))?;
    let target = match to_version_id {
        Some(vid) => {
            let row: Option<(Uuid, i32, i32, i32)> = sqlx::query_as(
                "SELECT v.id, v.seq, v.version, v.revision
                   FROM file_versions v
                   JOIN files f ON f.id = v.file_id
                  WHERE v.id = $1 AND f.item_id = $2",
            )
            .bind(vid)
            .bind(item_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
            let (id, seq, version, revision) = row.ok_or_else(|| {
                PdmError::Validation(format!("version {vid} is not a version of this item"))
            })?;
            RelinkTarget { item_id, part_number: target_item.part_number.clone(), version_id: id, seq, version, revision }
        }
        None => {
            let file = get_file(pool, item_id)
                .await?
                .ok_or_else(|| PdmError::Validation("the item has no version to re-link to".into()))?;
            let head = get_head_version(pool, file.id)
                .await?
                .ok_or_else(|| PdmError::Validation("the item has no version to re-link to".into()))?;
            RelinkTarget {
                item_id,
                part_number: target_item.part_number.clone(),
                version_id: head.id,
                seq: head.seq,
                version: head.version,
                revision: head.revision,
            }
        }
    };
    // The users: the items of the organization whose head uses a version of the item.
    let list = sqlx::query_as::<_, RelinkCandidate>(&relink_candidates_sql())
        .bind(org_id)
        .bind(item_id)
        .bind(target.version_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)?;
    // A named list is checked before anything is written: every id must be a user of the item.
    let wanted: Vec<RelinkCandidate> = match item_ids {
        Some(ids) => {
            if ids.is_empty() {
                return Err(PdmError::Validation("item_ids is empty".into()));
            }
            let mut seen = std::collections::HashSet::new();
            for id in ids {
                if !seen.insert(*id) {
                    continue; // the same item twice in one request: it is handled once
                }
                if !list.iter().any(|c| c.item_id == *id) {
                    return Err(PdmError::Validation(format!(
                        "item {id} is not a user of this item"
                    )));
                }
            }
            list.iter()
                .filter(|c| seen.contains(&c.item_id))
                .cloned()
                .collect()
        }
        None => list,
    };
    let mut outcome = RelinkOutcome {
        target,
        relinked: Vec::new(),
        skipped: Vec::new(),
    };
    for want in wanted {
        match relink_one(pool, org_id, user_id, &outcome.target, &want).await? {
            Ok(done) => outcome.relinked.push(done),
            Err(reason) => outcome.skipped.push(RelinkSkipped {
                item_id: want.item_id,
                part_number: want.part_number,
                reason,
            }),
        }
    }
    Ok(outcome)
}

/// Re-link one item: its row is locked, its head re-read and the verdict run again, then the new
/// version, its references and its audit row are written in one transaction. `Err(reason)` is a
/// skip, not a failure: the head moved, or the item no longer qualifies.
async fn relink_one(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
    target: &RelinkTarget,
    want: &RelinkCandidate,
) -> Result<Result<RelinkedUser, &'static str>, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // The item row, so two re-links of one item (or a re-link and a delete) run one at a time.
    let gone: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM items WHERE id = $1 AND org_id = $2 FOR UPDATE")
            .bind(want.item_id)
            .bind(org_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    if gone.is_none() {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(Err("changed"));
    }
    // The head may have moved since the list was read: the verdict runs again on what is there.
    let head: Option<RelinkCandidate> =
        sqlx::query_as(&relink_candidate_sql())
            .bind(org_id)
            .bind(target.item_id)
            .bind(target.version_id)
            .bind(want.item_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    let Some(head) = head else {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(Err("changed"));
    };
    if let Some(reason) = relink_skip_reason(&head, target.seq) {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(Err(reason));
    }
    let commit_message =
        format!("Re-linked to v{} of {}", target.seq, target.part_number);
    // The new version: the next revision of the head, the same bytes. The byte-derived results
    // (measurements, thumbnail, model, derived exports) carry over; the SolidCraft job id does
    // not, it names the job that made the old version's artifact.
    let new = sqlx::query_as::<_, (Uuid, i32)>(
        "INSERT INTO file_versions (file_id, seq, version, revision, blob_id, author_id,
                commit_message, base_version_id, native_format, workstation,
                measurements, thumbnail_sha256, thumbnail_size_bytes, thumbnail_error,
                model_sha256, model_size_bytes, model_format, model_error,
                derived_step_sha256, derived_step_size_bytes,
                derived_solidcraft_sha256, derived_solidcraft_size_bytes, derived_solidcraft_error,
                references_reported, own_bodies)
         SELECT h.file_id, h.seq + 1, h.version, h.revision + 1, h.blob_id, $2, $3, h.id,
                h.native_format, NULL,
                h.measurements, h.thumbnail_sha256, h.thumbnail_size_bytes, h.thumbnail_error,
                h.model_sha256, h.model_size_bytes, h.model_format, h.model_error,
                h.derived_step_sha256, h.derived_step_size_bytes,
                h.derived_solidcraft_sha256, h.derived_solidcraft_size_bytes, h.derived_solidcraft_error,
                h.references_reported, h.own_bodies
           FROM file_versions h
          WHERE h.id = $1
         RETURNING id, seq",
    )
    .bind(head.head_version_id)
    .bind(user_id)
    .bind(&commit_message)
    .fetch_optional(&mut *tx)
    .await;
    // A check-in landed between the verdict and this insert: the seq is taken.
    let new = match new {
        Ok(v) => v,
        Err(e) if e.to_string().contains("duplicate key") => {
            tx.rollback().await.map_err(PdmError::Db)?;
            return Ok(Err("changed"));
        }
        Err(e) => return Err(PdmError::Db(e)),
    };
    let Some((new_version_id, new_seq)) = new else {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(Err("changed"));
    };
    // The references: every reference to the impacted item points at the target version, merged
    // per version. A use as an assembly or a model wins over a drawing. The rows have no order, so
    // assembly wins over model, as before. The count is the uses that are not drawings, or the
    // drawings when the item is only drawn: a drawing of a placed part adds nothing (#221).
    // Every other reference carries over as it was.
    // The BOM type counts merge as the occurrences do: each count sums over the same uses.
    sqlx::query(
        "INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences,
                                         phantom_count, reference_count, purchased_count, inseparable_count)
         SELECT $1, t.to_id,
                CASE WHEN t.to_id = $3 THEN
                        CASE WHEN bool_or(t.kind = 'assembly') THEN 'assembly'
                             WHEN bool_or(t.kind = 'model') THEN 'model'
                             ELSE 'drawing' END
                     ELSE max(t.kind) END,
                COALESCE(SUM(t.occ) FILTER (WHERE t.kind <> 'drawing'), SUM(t.occ))::int,
                COALESCE(SUM(t.p) FILTER (WHERE t.kind <> 'drawing'), SUM(t.p))::int,
                COALESCE(SUM(t.rc) FILTER (WHERE t.kind <> 'drawing'), SUM(t.rc))::int,
                COALESCE(SUM(t.pc) FILTER (WHERE t.kind <> 'drawing'), SUM(t.pc))::int,
                COALESCE(SUM(t.ic) FILTER (WHERE t.kind <> 'drawing'), SUM(t.ic))::int
           FROM (SELECT CASE WHEN uf.item_id = $4 THEN $3 ELSE r.to_version_id END AS to_id,
                        r.kind, r.occurrences AS occ,
                        r.phantom_count AS p, r.reference_count AS rc,
                        r.purchased_count AS pc, r.inseparable_count AS ic
                   FROM version_references r
                   JOIN file_versions used ON used.id = r.to_version_id
                   JOIN files uf ON uf.id = used.file_id
                  WHERE r.from_version_id = $2) t
          GROUP BY t.to_id",
    )
    .bind(new_version_id)
    .bind(head.head_version_id)
    .bind(target.version_id)
    .bind(target.item_id)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    // The unresolved references carry over as they are: the bytes do not change.
    sqlx::query(
        "INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences,
                                                    phantom_count, reference_count, purchased_count, inseparable_count)
         SELECT $1, name, kind, occurrences, phantom_count, reference_count,
                purchased_count, inseparable_count
           FROM version_unresolved_references
          WHERE from_version_id = $2",
    )
    .bind(new_version_id)
    .bind(head.head_version_id)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    record_audit_in(
        &mut tx,
        org_id,
        Some(user_id),
        "",
        "item.relinked",
        "item",
        Some(want.item_id),
        Some(serde_json::json!({
            "from_version_id": head.head_version_id,
            "from_seq": head.head_seq,
            "to_item_id": target.item_id,
            "to_version_id": target.version_id,
            "to_version_seq": target.seq,
            "new_version_id": new_version_id,
            "new_version_seq": new_seq,
        })),
    )
    .await?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(Ok(RelinkedUser {
        item_id: want.item_id,
        part_number: want.part_number.clone(),
        from_version_id: head.head_version_id,
        from_seq: head.head_seq,
        version_id: new_version_id,
        seq: new_seq,
    }))
}

// ── Part documents (issue #83) ───────────────────────────────────────────
//
// A part's documents are of two kinds. An **owned** document is an item stored under the part
// (`items.document_of`): it is hidden from the item lists, browsed from the part's file list and
// deleted with the part. A **shared** document is a regular item kept in one managed place;
// parts link to it by its id (`document_links`), so moving it keeps every link working. A
// release pins the exact version of every document of the released part (`release_documents`).

/// One document in a part's file list: owned or shared, with the head version of its file.
/// `head_version_id` is null while the document has no version yet.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct PartDocument {
    pub document_id: Uuid,
    pub part_number: String,
    pub description: String,
    pub classification: String,
    /// True when the part owns the document, false when it links to a shared one.
    pub owned: bool,
    /// The link's role for a shared document; "owned" for an owned one.
    pub role: String,
    pub filename: String,
    pub mime_type: String,
    pub head_version_id: Option<Uuid>,
    pub head_seq: Option<i32>,
    pub head_committed_at: Option<DateTime<Utc>>,
    pub head_sha256: Option<String>,
    /// How many versions the document has.
    pub versions: i64,
}

/// The documents of `item_id`: the ones it owns and the shared ones linked to it, owned first,
/// then by part number. Archived documents are left out. `head_version_id` is null while the
/// document has no version yet.
pub async fn list_part_documents(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<PartDocument>, PdmError> {
    // One shape for both halves of the union: the document, its file's head version and how
    // many versions the file has. Owned documents are marked with their role; shared ones carry
    // the link's role.
    const HEADS: &str = "COALESCE(f.filename, '') AS filename, COALESCE(f.mime_type, '') AS mime_type, \
         hv.id AS head_version_id, hv.seq AS head_seq, hv.committed_at AS head_committed_at, \
         b.sha256 AS head_sha256, \
         (SELECT count(*) FROM file_versions v WHERE v.file_id = f.id)::bigint AS versions";
    const JOINS: &str = "LEFT JOIN files f ON f.item_id = d.id \
         LEFT JOIN LATERAL ( \
             SELECT id, seq, committed_at, blob_id FROM file_versions v \
              WHERE v.file_id = f.id ORDER BY v.seq DESC LIMIT 1 \
         ) hv ON true \
         LEFT JOIN file_blobs b ON b.id = hv.blob_id";
    let sql = format!(
        "SELECT d.id AS document_id, d.part_number, d.description, d.classification, \
                 true AS owned, 'owned' AS role, {HEADS} \
           FROM items d {JOINS} \
          WHERE d.org_id = $1 AND d.document_of = $2 AND d.archived_at IS NULL \
        UNION ALL \
        SELECT d.id, d.part_number, d.description, d.classification, \
                 false, l.role, {HEADS} \
           FROM document_links l \
           JOIN items d ON d.id = l.document_id {JOINS} \
          WHERE l.org_id = $1 AND l.item_id = $2 AND d.archived_at IS NULL \
          ORDER BY owned DESC, part_number, document_id",
    );
    sqlx::query_as::<_, PartDocument>(&sql)
        .bind(org_id)
        .bind(item_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// Create a document a part owns (issue #83): the document item, its file record and its first
/// version, in one transaction. The document is stored under the part (`document_of`), in the
/// part's project and folder, with the part number the caller allocated. `blob_id` is the
/// uploaded bytes; the caller verified they exist before this call. NotFound when the part is
/// not the organization's. A document cannot own documents (Validation): documents are stored
/// under parts, not under other documents.
#[allow(clippy::too_many_arguments)]
pub async fn create_owned_document(
    pool: &PgPool,
    org_id: Uuid,
    part_id: Uuid,
    user_id: Uuid,
    part_number: &str,
    description: &str,
    classification: &str,
    filename: &str,
    mime_type: &str,
    blob_id: Uuid,
) -> Result<PartDocument, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let place: Option<(Uuid, Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
        "SELECT project_id, folder_id, document_of FROM items
          WHERE id = $1 AND org_id = $2 AND archived_at IS NULL",
    )
    .bind(part_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some((project_id, folder_id, document_of)) = place else {
        return Err(PdmError::NotFound(format!("item {part_id}")));
    };
    if document_of.is_some() {
        return Err(PdmError::Validation(
            "a document cannot own documents: upload documents to a part, not to another document"
                .into(),
        ));
    }
    let document_id: Uuid = sqlx::query_scalar(
        "INSERT INTO items (org_id, project_id, folder_id, part_number, description,
                            classification, owner_id, document_of)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         RETURNING id",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(folder_id)
    .bind(part_number)
    .bind(description)
    .bind(classification)
    .bind(user_id)
    .bind(part_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        if e.to_string().contains("duplicate key") {
            PdmError::Conflict(format!("part number {part_number} already exists"))
        } else {
            PdmError::Db(e)
        }
    })?;
    sqlx::query("INSERT INTO files (item_id, filename, mime_type) VALUES ($1, $2, $3)")
        .bind(document_id)
        .bind(filename)
        .bind(mime_type)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let native_format = std::path::Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    sqlx::query(
        "INSERT INTO file_versions (file_id, seq, version, revision, blob_id, author_id,
                                    commit_message, native_format, references_reported)
         SELECT id, 1, 1, 1, $2, $3, '', $4, false FROM files WHERE item_id = $1",
    )
    .bind(document_id)
    .bind(blob_id)
    .bind(user_id)
    .bind(&native_format)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    list_part_documents(pool, org_id, part_id)
        .await?
        .into_iter()
        .find(|d| d.document_id == document_id)
        .ok_or_else(|| PdmError::Internal("the document was not stored".into()))
}

/// Link a shared document to a part (issue #83). The document must be an item of the
/// organization that no part owns (an owned document belongs to its part; share it by creating
/// a document item instead). Conflict when the pair is already linked or the document owns
/// nothing. NotFound when the part or the document is not the organization's. A document
/// cannot link documents (Validation): documents are stored under parts, not under other
/// documents.
pub async fn link_document(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    document_id: Uuid,
    role: &str,
    user_id: Uuid,
) -> Result<(), PdmError> {
    if item_id == document_id {
        return Err(PdmError::Validation(
            "an item cannot link to itself as a document".into(),
        ));
    }
    let part: Option<(Option<Uuid>,)> = sqlx::query_as(
        "SELECT document_of FROM items WHERE id = $1 AND org_id = $2 AND archived_at IS NULL",
    )
    .bind(item_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    let Some((part_owner,)) = part else {
        return Err(PdmError::NotFound(format!("item {item_id}")));
    };
    if part_owner.is_some() {
        return Err(PdmError::Validation(
            "a document cannot link documents: link shared documents to a part, not to another document".into(),
        ));
    }
    let document: Option<(Option<Uuid>,)> = sqlx::query_as(
        "SELECT document_of FROM items WHERE id = $1 AND org_id = $2 AND archived_at IS NULL",
    )
    .bind(document_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    let Some((owner,)) = document else {
        return Err(PdmError::NotFound(format!("item {document_id}")));
    };
    if owner.is_some() {
        return Err(PdmError::Conflict(
            "that item is a document of another part; link a document item that no part owns"
                .into(),
        ));
    }
    let inserted = sqlx::query(
        "INSERT INTO document_links (org_id, item_id, document_id, role, created_by)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (item_id, document_id) DO NOTHING",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(document_id)
    .bind(role)
    .bind(user_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    if inserted.rows_affected() == 0 {
        return Err(PdmError::Conflict("that document is already linked".into()));
    }
    Ok(())
}

/// Unlink a shared document from a part. NotFound when the link does not exist. The document
/// itself stays where it is; the other parts' links are untouched.
pub async fn unlink_document(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    document_id: Uuid,
) -> Result<(), PdmError> {
    let res = sqlx::query(
        "DELETE FROM document_links WHERE org_id = $1 AND item_id = $2 AND document_id = $3",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(document_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    if res.rows_affected() == 0 {
        return Err(PdmError::NotFound(format!("document link {document_id}")));
    }
    Ok(())
}

/// The owned document `document_id` of part `item_id`, as the delete audit needs it: its part
/// number and its file's name (empty when it has no file). Archived documents are included: a
/// part can delete one of them even while the file list hides it. None when the part does not
/// own the document.
pub async fn owned_document_record(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    document_id: Uuid,
) -> Result<Option<(String, String)>, PdmError> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT d.part_number, f.filename
           FROM items d
           LEFT JOIN files f ON f.item_id = d.id
          WHERE d.org_id = $1 AND d.document_of = $2 AND d.id = $3",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(document_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(row.map(|(part_number, filename)| {
        (part_number, filename.unwrap_or_default())
    }))
}

/// The documents of a part that a release can pin (issue #83): every document it owns or
/// links, at the head version of its file, with the file's name and the version's SHA-256.
/// Documents without a version are left out: there is nothing to pin yet. Archived documents
/// are left out too: they are hidden from the part's file list, so a release must not pin
/// what no one can see or unlink. Ordered by part number. Runs on the pool or inside the
/// release's transaction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct PinableDocument {
    pub document_id: Uuid,
    pub part_number: String,
    pub role: String,
    pub shared: bool,
    pub filename: String,
    pub version_id: Uuid,
    pub seq: i32,
    pub sha256: String,
}

pub async fn pinable_documents(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<PinableDocument>, PdmError> {
    const PINNABLE_HEADS: &str = "COALESCE(f.filename, '') AS filename, \
         hv.id AS version_id, hv.seq AS seq, b.sha256 AS sha256";
    const PINNABLE_JOINS: &str = "JOIN files f ON f.item_id = d.id \
         JOIN LATERAL ( \
             SELECT id, seq, blob_id FROM file_versions v \
              WHERE v.file_id = f.id ORDER BY v.seq DESC LIMIT 1 \
         ) hv ON true \
         JOIN file_blobs b ON b.id = hv.blob_id";
    let sql = format!(
        "SELECT d.id AS document_id, d.part_number, 'owned' AS role, false AS shared, \
                 {PINNABLE_HEADS} \
           FROM items d {PINNABLE_JOINS} \
          WHERE d.org_id = $1 AND d.document_of = $2 AND d.archived_at IS NULL \
        UNION ALL \
        SELECT d.id, d.part_number, l.role, true, {PINNABLE_HEADS} \
           FROM document_links l \
           JOIN items d ON d.id = l.document_id {PINNABLE_JOINS} \
          WHERE l.org_id = $1 AND l.item_id = $2 AND d.archived_at IS NULL \
          ORDER BY part_number, document_id",
    );
    sqlx::query_as::<_, PinableDocument>(&sql)
        .bind(org_id)
        .bind(item_id)
        .fetch_all(conn)
        .await
        .map_err(PdmError::Db)
}

/// What differs between the documents a release request pinned and the part's documents now,
/// in words: each document added, removed, checked in as a new version or given another role
/// since the request. The request's documents come first, in pin order; new ones follow, in
/// pin order.
fn document_pin_changes(asked: &[PinableDocument], current: &[PinableDocument]) -> Vec<String> {
    let label = |d: &PinableDocument| {
        if d.filename.is_empty() {
            d.part_number.clone()
        } else {
            d.filename.clone()
        }
    };
    let mut changed = Vec::new();
    for asked_doc in asked {
        match current.iter().find(|d| d.document_id == asked_doc.document_id) {
            None => changed.push(format!("{} removed", label(asked_doc))),
            Some(now) => {
                if now.version_id != asked_doc.version_id {
                    changed.push(format!(
                        "{} checked in as v{} after the request",
                        label(asked_doc),
                        now.seq
                    ));
                } else if now.role != asked_doc.role {
                    changed.push(format!("{} role changed", label(asked_doc)));
                }
            }
        }
    }
    for now in current {
        if !asked.iter().any(|d| d.document_id == now.document_id) {
            changed.push(format!("{} added", label(now)));
        }
    }
    changed
}

/// What a release pinned of a part's documents (issue #83): one row per owned or shared
/// document, at the version the release froze. `label` is the revision's label.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct RevisionDocument {
    pub revision_id: Uuid,
    pub label: String,
    pub document_id: Uuid,
    pub part_number: String,
    pub role: String,
    pub shared: bool,
    pub filename: String,
    pub version_id: Uuid,
    pub seq: i32,
    pub sha256: String,
}

/// The documents pinned by the releases of `item_id`, newest release first. One query for all
/// of the item's revisions; the caller groups them by `revision_id`.
pub async fn revision_documents(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<RevisionDocument>, PdmError> {
    sqlx::query_as::<_, RevisionDocument>(
        "SELECT rd.revision_id, fr.label, rd.document_id, d.part_number, rd.role, rd.shared,
                rd.filename, rd.version_id, rd.seq, rd.sha256
           FROM release_documents rd
           JOIN file_revisions fr ON fr.id = rd.revision_id
           JOIN items d ON d.id = rd.document_id
          WHERE rd.org_id = $1 AND rd.item_id = $2
          ORDER BY fr.released_at DESC, d.part_number, rd.document_id",
    )
    .bind(org_id)
    .bind(item_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Pin the documents of a released part (issue #83): every document it owns or links, at the
/// head version it had at release time. Runs inside the release's transaction, after the
/// revision row exists. The pinned version ids are deferred foreign keys: a document whose
/// version a release pins cannot be hard-deleted alone, and a later version of the document
/// never touches this release.
async fn pin_release_documents(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
    item_id: Uuid,
) -> Result<(), PdmError> {
    let docs = pinable_documents(tx, org_id, item_id).await?;
    for doc in docs {
        sqlx::query(
            "INSERT INTO release_documents (org_id, revision_id, item_id, document_id, version_id,
                                            role, shared, filename, seq, sha256)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(org_id)
        .bind(revision_id)
        .bind(item_id)
        .bind(doc.document_id)
        .bind(doc.version_id)
        .bind(&doc.role)
        .bind(doc.shared)
        .bind(&doc.filename)
        .bind(doc.seq)
        .bind(&doc.sha256)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    Ok(())
}

/// The release of a child version as the BOM shows it: the production release if there is one,
/// else the newest preliminary release. `version_expr` is the child version column, and
/// `time_param` the time bind. A NULL bind allows all releases, so the newest one counts. Only a
/// release made at or before the time counts otherwise.
fn child_release_for(version_expr: &str, time_param: &str) -> String {
    format!(
        "LEFT JOIN LATERAL (
        SELECT fr.id, fr.label, fr.kind FROM file_revisions fr
        WHERE fr.version_id = {version_expr}
          AND ({time_param}::timestamptz IS NULL OR fr.released_at <= {time_param})
        ORDER BY (fr.kind = 'production') DESC, fr.released_at DESC
        LIMIT 1
    ) rel ON TRUE"
    )
}

/// The lines of the BOM entries of a walk, as one query over arrays. Its columns match
/// [`BOM_RELEASE_SOURCE`]. The binds are the arrays of [`EntryArrays`] in order, `$1` to `$10`,
/// then the time at `$11` (NULL for the newest release of each child).
fn bom_entry_source() -> String {
    format!(
        "SELECT ci.id AS child_item_id, k.child_version_id, cv.seq AS child_seq,
                NULL::text AS name, k.kind, k.occurrences, ci.part_number, ci.description,
                rel.id AS release_id, rel.label AS release_label, rel.kind AS release_kind,
                k.bom_type, k.counted, cv.own_bodies
           FROM unnest($1::uuid[], $2::text[], $3::text[], $4::bool[], $5::int4[])
                AS k(child_version_id, kind, bom_type, counted, occurrences)
           JOIN file_versions cv ON cv.id = k.child_version_id
           JOIN files cf ON cf.id = cv.file_id
           JOIN items ci ON ci.id = cf.item_id
           {lateral}
         UNION ALL
         SELECT NULL::uuid, NULL::uuid, NULL::integer, n.name, n.kind, n.occurrences,
                ''::text, ''::text, NULL::uuid, NULL::text, NULL::text,
                n.bom_type, n.counted, NULL::bool
           FROM unnest($6::text[], $7::text[], $8::text[], $9::bool[], $10::int4[])
                AS n(name, kind, bom_type, counted, occurrences)",
        lateral = child_release_for("k.child_version_id", "$11")
    )
}

/// The arrays that feed [`bom_entry_source`]: one entry of a walk for each position. A resolved
/// entry is in the `versions` arrays, and a name that the PDM does not hold is in the `names`
/// arrays. `occurrences` is the quantity of the entry, or 0 when it does not fit an i32.
#[derive(Default)]
struct EntryArrays {
    versions: Vec<Uuid>,
    kinds: Vec<String>,
    types: Vec<String>,
    counted: Vec<bool>,
    occurrences: Vec<i32>,
    names: Vec<String>,
    name_kinds: Vec<String>,
    name_types: Vec<String>,
    name_counted: Vec<bool>,
    name_occurrences: Vec<i32>,
}

impl EntryArrays {
    fn of(entries: &[pdm_core::BomEntry]) -> Self {
        let mut a = EntryArrays::default();
        for e in entries {
            let occurrences = i32::try_from(e.quantity).unwrap_or(0);
            match &e.name {
                Some(name) => {
                    a.names.push(name.clone());
                    a.name_kinds.push(e.kind.clone());
                    a.name_types.push(e.bom_type.as_str().to_string());
                    a.name_counted.push(e.counted);
                    a.name_occurrences.push(occurrences);
                }
                None => {
                    a.versions.push(e.child_version_id.unwrap_or_default());
                    a.kinds.push(e.kind.clone());
                    a.types.push(e.bom_type.as_str().to_string());
                    a.counted.push(e.counted);
                    a.occurrences.push(occurrences);
                }
            }
        }
        a
    }
}

/// The reason a walk refuses a BOM, as the 400 answer of a route.
fn bom_walk_refusal(error: pdm_core::BomWalkError) -> PdmError {
    PdmError::BadRequestBecause { reason: error.reason(), message: error.message() }
}

/// The edges of the versions in `versions`, one for each BOM type with a count above 0. A use
/// with no count of another type is `normal`, which is the occurrences that the others leave.
/// The name edges have no child ids. A drawing has no counts, so it is all `normal`.
async fn bom_edges_from(
    conn: &mut sqlx::PgConnection,
    versions: &[Uuid],
) -> Result<Vec<pdm_core::BomEdge>, PdmError> {
    sqlx::query_as::<_, pdm_core::BomEdge>(
        "SELECT r.from_version_id AS \"from\", ci.id AS child_item_id,
                r.to_version_id AS child_version_id, NULL::text AS name, r.kind,
                t.n AS occurrences, t.bom_type, cv.own_bodies
           FROM version_references r
           JOIN file_versions cv ON cv.id = r.to_version_id
           JOIN files cf ON cf.id = cv.file_id
           JOIN items ci ON ci.id = cf.item_id
           CROSS JOIN LATERAL (VALUES
               ('normal', r.occurrences - (r.phantom_count + r.reference_count
                                           + r.purchased_count + r.inseparable_count)),
               ('phantom', r.phantom_count), ('reference', r.reference_count),
               ('purchased', r.purchased_count), ('inseparable', r.inseparable_count)
           ) AS t(bom_type, n)
          WHERE r.from_version_id = ANY($1) AND t.n > 0
         UNION ALL
         SELECT u.from_version_id, NULL::uuid, NULL::uuid, u.name, u.kind,
                t.n, t.bom_type, NULL::bool
           FROM version_unresolved_references u
           CROSS JOIN LATERAL (VALUES
               ('normal', u.occurrences - (u.phantom_count + u.reference_count
                                           + u.purchased_count + u.inseparable_count)),
               ('phantom', u.phantom_count), ('reference', u.reference_count),
               ('purchased', u.purchased_count), ('inseparable', u.inseparable_count)
           ) AS t(bom_type, n)
          WHERE u.from_version_id = ANY($1) AND t.n > 0",
    )
    .bind(versions)
    .fetch_all(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

/// The edges of a BOM walk from `root` in `view`, one query for each level (see
/// [`pdm_core::bom_walk`]). `levels[0]` holds the edges of `root`, and `levels[n]` the edges of the
/// versions that level `n-1` leads on to. The walk stops at the first level with no edges. A level
/// beyond the most that a walk follows, with edges, gives `TooDeep`.
pub async fn bom_levels(
    conn: &mut sqlx::PgConnection,
    root: Uuid,
    view: pdm_core::BomView,
) -> Result<Result<Vec<Vec<pdm_core::BomEdge>>, pdm_core::BomWalkError>, PdmError> {
    let mut levels: Vec<Vec<pdm_core::BomEdge>> = Vec::new();
    let mut frontier = vec![root];
    while !frontier.is_empty() {
        let edges = bom_edges_from(conn, &frontier).await?;
        if edges.is_empty() {
            break;
        }
        if levels.len() == pdm_core::MAX_BOM_LEVELS {
            return Ok(Err(pdm_core::BomWalkError::TooDeep));
        }
        let mut next: Vec<Uuid> = edges
            .iter()
            .filter(|e| pdm_core::bom_leads_on(view, e))
            .filter_map(|e| e.child_version_id)
            .collect();
        next.sort_unstable();
        next.dedup();
        levels.push(edges);
        frontier = next;
    }
    Ok(Ok(levels))
}

/// The entries of a BOM walk from `root` in `view`, on the caller's connection.
async fn walk_bom_in(
    conn: &mut sqlx::PgConnection,
    root: Uuid,
    view: pdm_core::BomView,
) -> Result<Result<Vec<pdm_core::BomEntry>, pdm_core::BomWalkError>, PdmError> {
    let levels = match bom_levels(conn, root, view).await? {
        Ok(levels) => levels,
        Err(error) => return Ok(Err(error)),
    };
    Ok(pdm_core::bom_walk(root, &levels, view))
}

/// The BOM lines of the entries of a walk, read on the caller's connection. Each child shows its
/// release at `at`, or its newest release when `at` is None. The lines come back in the order of
/// [`bom_lines_sql`]. `quantity` and `level` are not set here.
async fn bom_entry_lines(
    conn: &mut sqlx::PgConnection,
    entries: &[pdm_core::BomEntry],
    at: Option<DateTime<Utc>>,
) -> Result<Vec<pdm_core::BomLine>, PdmError> {
    let a = EntryArrays::of(entries);
    sqlx::query_as::<_, pdm_core::BomLine>(&bom_lines_sql(&bom_entry_source()))
        .bind(&a.versions)
        .bind(&a.kinds)
        .bind(&a.types)
        .bind(&a.counted)
        .bind(&a.occurrences)
        .bind(&a.names)
        .bind(&a.name_kinds)
        .bind(&a.name_types)
        .bind(&a.name_counted)
        .bind(&a.name_occurrences)
        .bind(at)
        .fetch_all(&mut *conn)
        .await
        .map_err(PdmError::Db)
}

/// The lines of a flat walk: each one gets its quantity and level from its entry, and the lines
/// are in the order of the entries. A line that matches no entry is left out.
fn place_flat_lines(
    entries: &[pdm_core::BomEntry],
    lines: Vec<pdm_core::BomLine>,
) -> Vec<pdm_core::BomLine> {
    type Key = (Option<Uuid>, Option<String>, bool, pdm_core::BomType);
    let index: std::collections::HashMap<Key, usize> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| ((e.child_version_id, e.name.clone(), e.kind == "drawing", e.bom_type), i))
        .collect();
    let mut placed: Vec<(usize, pdm_core::BomLine)> = Vec::with_capacity(lines.len());
    for mut line in lines {
        let key: Key = (line.child_version_id, line.name.clone(), line.kind == "drawing", line.bom_type);
        if let Some(&i) = index.get(&key) {
            let entry = &entries[i];
            line.quantity = Some(entry.quantity);
            line.level = Some(i32::try_from(entry.level).unwrap_or(i32::MAX));
            placed.push((i, line));
        }
    }
    placed.sort_by_key(|(i, _)| *i);
    placed.into_iter().map(|(_, line)| line).collect()
}

/// Records the BOM of a release (issue #220) inside the caller's transaction. It walks the
/// version in the first-level view and writes one line for each entry, with the child's release
/// at this moment (or at `as_of`, for the BOM made later). A phantom's contents are written as
/// lines of the release, so they stay as they were at the release. Then it marks the release with
/// the time. The release transaction calls it, so the release and its BOM commit together. A walk
/// that is refused makes the release refused. Returns that time.
async fn record_release_bom(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
    version_id: Uuid,
    as_of: Option<DateTime<Utc>>,
    source: &str,
) -> Result<DateTime<Utc>, PdmError> {
    let entries = match walk_bom_in(tx, version_id, pdm_core::BomView::Level).await? {
        Ok(entries) => entries,
        Err(error) => return Err(bom_walk_refusal(error)),
    };
    if entries.iter().any(|e| i32::try_from(e.quantity).is_err()) {
        return Err(bom_walk_refusal(pdm_core::BomWalkError::Overflow));
    }
    let a = EntryArrays::of(&entries);
    let insert = format!(
        "INSERT INTO release_bom_lines (org_id, revision_id, child_item_id, child_version_id, child_seq,
                                        name, kind, occurrences, part_number, description,
                                        child_revision_id, child_revision_label, child_revision_kind,
                                        bom_type, counted)
         SELECT $12::uuid, $13::uuid, s.child_item_id, s.child_version_id, s.child_seq, s.name, s.kind,
                s.occurrences, s.part_number, s.description, s.release_id, s.release_label,
                s.release_kind, s.bom_type, s.counted
           FROM ({}) s",
        bom_entry_source()
    );
    sqlx::query(&insert)
        .bind(&a.versions)
        .bind(&a.kinds)
        .bind(&a.types)
        .bind(&a.counted)
        .bind(&a.occurrences)
        .bind(&a.names)
        .bind(&a.name_kinds)
        .bind(&a.name_types)
        .bind(&a.name_counted)
        .bind(&a.name_occurrences)
        .bind(as_of)
        .bind(org_id)
        .bind(revision_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let recorded: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE file_revisions SET bom_recorded_at = clock_timestamp(), bom_source = $2
         WHERE id = $1 RETURNING bom_recorded_at",
    )
    .bind(revision_id)
    .bind(source)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    Ok(recorded)
}

/// A release that had no BOM when the BOM table came. `lines` is the number of BOM lines it got,
/// or, in a dry run, the number it would get.
#[derive(Debug, Clone, Serialize)]
pub struct MadeLaterBom {
    pub revision_id: Uuid,
    pub part_number: String,
    pub label: String,
    pub lines: i64,
}

/// A release with no BOM, as `make_missing_release_boms` reads it.
#[derive(sqlx::FromRow)]
struct MissingReleaseBom {
    id: Uuid,
    org_id: Uuid,
    version_id: Uuid,
    released_at: DateTime<Utc>,
    part_number: String,
    label: String,
}

/// Makes the BOM of each release that has none (`bom_recorded_at` null), oldest first, for one
/// organization or for all. Each release has its own transaction and locks its row first. Its
/// lines show each child's release as of the release time. That is exact, because the version's
/// references are pinned. The part numbers are today's values. With `dry_run`, it walks each
/// version the same way and lists the line counts, and writes nothing. A walk that is refused
/// stops the run with that refusal.
pub async fn make_missing_release_boms(
    pool: &PgPool,
    org_id: Option<Uuid>,
    dry_run: bool,
) -> Result<Vec<MadeLaterBom>, PdmError> {
    let missing = sqlx::query_as::<_, MissingReleaseBom>(
        "SELECT fr.id, i.org_id, fr.version_id, fr.released_at, i.part_number, fr.label
         FROM file_revisions fr
         JOIN items i ON i.id = fr.item_id
         WHERE fr.bom_recorded_at IS NULL AND ($1::uuid IS NULL OR i.org_id = $1)
         ORDER BY fr.released_at, fr.id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    if dry_run {
        let mut listed = Vec::with_capacity(missing.len());
        let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
        for m in missing {
            let entries = match walk_bom_in(&mut conn, m.version_id, pdm_core::BomView::Level).await? {
                Ok(entries) => entries,
                Err(error) => return Err(bom_walk_refusal(error)),
            };
            listed.push(MadeLaterBom {
                revision_id: m.id,
                part_number: m.part_number,
                label: m.label,
                lines: entries.len() as i64,
            });
        }
        return Ok(listed);
    }
    let mut made = Vec::with_capacity(missing.len());
    for m in missing {
        let mut tx = pool.begin().await.map_err(PdmError::Db)?;
        let locked: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM file_revisions WHERE id = $1 AND bom_recorded_at IS NULL FOR UPDATE",
        )
        .bind(m.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        if locked.is_none() {
            // Another run made this BOM first. The transaction rolls back when it drops.
            continue;
        }
        record_release_bom(
            &mut tx,
            m.org_id,
            m.id,
            m.version_id,
            Some(m.released_at),
            "made_later",
        )
        .await?;
        let lines: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM release_bom_lines WHERE revision_id = $1 AND org_id = $2",
        )
        .bind(m.id)
        .bind(m.org_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        tx.commit().await.map_err(PdmError::Db)?;
        made.push(MadeLaterBom {
            revision_id: m.id,
            part_number: m.part_number,
            label: m.label,
            lines,
        });
    }
    Ok(made)
}

/// The header of a BOM read. For a release, `revision_id`, `label`, `kind`, `released_at` and the
/// `bom_*` fields are set, and `part_number` is the snapshot's. For a version, they are None.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct BomHeader {
    pub revision_id: Option<Uuid>,
    pub item_id: Uuid,
    pub part_number: String,
    pub label: Option<String>,
    pub kind: Option<String>,
    pub version_id: Uuid,
    pub version: i32,
    pub released_at: Option<DateTime<Utc>>,
    pub bom_recorded_at: Option<DateTime<Utc>>,
    pub bom_source: Option<String>,
    pub references_reported: Option<bool>,
}

/// The lines of a release BOM, as stored. Its columns match [`bom_entry_source`]. Binds the
/// revision id and the organization id. A line the release did not count keeps `counted` false.
const BOM_RELEASE_SOURCE: &str = "SELECT rb.child_item_id, rb.child_version_id, rb.child_seq, rb.name,
        rb.kind, rb.occurrences, rb.part_number, rb.description,
        rb.child_revision_id AS release_id, rb.child_revision_label AS release_label,
        rb.child_revision_kind AS release_kind, rb.bom_type, rb.counted, cv.own_bodies
    FROM release_bom_lines rb
    LEFT JOIN file_versions cv ON cv.id = rb.child_version_id
    WHERE rb.revision_id = $1 AND rb.org_id = $2";

/// The BOM line query over one of the sources above. It adds the computed fields: the newer
/// production release of the child, `has_children`, `references_reported` and `obsolete`. The
/// order is the resolved model and assembly lines, the drawings, then the names. Each group is
/// by part number or name, then by version. Every source has the columns `bom_type`, `counted`
/// and `own_bodies`.
fn bom_lines_sql(source: &str) -> String {
    format!(
        "SELECT s.child_item_id, s.child_version_id, s.child_seq AS version, s.name, s.kind,
                s.occurrences, s.part_number, s.description, s.release_id, s.release_label,
                s.release_kind, newer.label AS newer_release_label,
                newer.seq AS newer_release_version,
                (s.bom_type NOT IN ('purchased', 'reference')
                 AND (EXISTS (SELECT 1 FROM version_references x
                               WHERE x.from_version_id = s.child_version_id)
                      OR EXISTS (SELECT 1 FROM version_unresolved_references y
                                  WHERE y.from_version_id = s.child_version_id))) AS has_children,
                cv.references_reported,
                COALESCE(i.lifecycle_state = 'obsolete', FALSE) AS obsolete,
                s.bom_type, s.counted, s.own_bodies
         FROM ({source}) s
         LEFT JOIN file_versions cv ON cv.id = s.child_version_id
         LEFT JOIN items i ON i.id = s.child_item_id
         LEFT JOIN LATERAL (
             SELECT nr.label, nv.seq FROM file_revisions nr
             JOIN file_versions nv ON nv.id = nr.version_id
             WHERE nr.item_id = s.child_item_id AND nr.kind = 'production'
               AND nv.seq > s.child_seq
             ORDER BY nv.seq DESC
             LIMIT 1
         ) newer ON TRUE
         ORDER BY (s.name IS NOT NULL), (s.name IS NULL AND s.kind = 'drawing'), s.part_number, s.name,
                  s.child_seq,
                  array_position(ARRAY['normal', 'phantom', 'reference', 'purchased', 'inseparable']::text[],
                                 s.bom_type)"
    )
}

/// The BOM of a release: its header and its lines, with the computed fields as they are now.
/// None when no release of the organization has the id. The lines are not paged.
pub async fn release_bom(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<(BomHeader, Vec<pdm_core::BomLine>)>, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    release_bom_in(&mut conn, org_id, revision_id).await
}

/// The header of a release, as a BOM read shows it. None when no release of the organization has
/// the id.
async fn release_header_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<BomHeader>, PdmError> {
    sqlx::query_as::<_, BomHeader>(
        "SELECT fr.id AS revision_id, i.id AS item_id,
                COALESCE(NULLIF(fr.snapshot->>'part_number', ''), i.part_number) AS part_number,
                fr.label, fr.kind, fv.id AS version_id, fv.seq AS version, fr.released_at,
                fr.bom_recorded_at, fr.bom_source, fv.references_reported
         FROM file_revisions fr
         JOIN items i ON i.id = fr.item_id
         JOIN file_versions fv ON fv.id = fr.version_id
         WHERE fr.id = $1 AND i.org_id = $2",
    )
    .bind(revision_id)
    .bind(org_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

/// `release_bom` on the caller's connection, so a release can read its own lines inside its
/// transaction.
async fn release_bom_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<(BomHeader, Vec<pdm_core::BomLine>)>, PdmError> {
    let Some(header) = release_header_in(conn, org_id, revision_id).await? else {
        return Ok(None);
    };
    let lines = sqlx::query_as::<_, pdm_core::BomLine>(&bom_lines_sql(BOM_RELEASE_SOURCE))
        .bind(revision_id)
        .bind(org_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(PdmError::Db)?;
    Ok(Some((header, lines)))
}

/// The BOM of a version now: the first-level lines of its walk, with each child's current
/// release. The lines that are not counted are in the same list, with `counted` false. None when
/// the version is not of the organization.
pub async fn version_bom(
    pool: &PgPool,
    org_id: Uuid,
    version_id: Uuid,
) -> Result<Option<(BomHeader, Vec<pdm_core::BomLine>)>, PdmError> {
    let header = sqlx::query_as::<_, BomHeader>(
        "SELECT NULL::uuid AS revision_id, i.id AS item_id, i.part_number,
                NULL::text AS label, NULL::text AS kind, fv.id AS version_id, fv.seq AS version,
                NULL::timestamptz AS released_at, NULL::timestamptz AS bom_recorded_at,
                NULL::text AS bom_source, fv.references_reported
         FROM file_versions fv
         JOIN files f ON f.id = fv.file_id
         JOIN items i ON i.id = f.item_id
         WHERE fv.id = $1 AND i.org_id = $2",
    )
    .bind(version_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    let Some(header) = header else {
        return Ok(None);
    };
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let entries = match walk_bom_in(&mut conn, version_id, pdm_core::BomView::Level).await? {
        Ok(entries) => entries,
        Err(error) => return Err(bom_walk_refusal(error)),
    };
    let lines = bom_entry_lines(&mut conn, &entries, None).await?;
    Ok(Some((header, lines)))
}

/// The part number of a version, for the parent column of a CSV. None when the version is not of
/// the organization.
pub async fn version_part_number(
    pool: &PgPool,
    org_id: Uuid,
    version_id: Uuid,
) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar::<_, String>(
        "SELECT i.part_number FROM file_versions fv
           JOIN files f ON f.id = fv.file_id
           JOIN items i ON i.id = f.item_id
          WHERE fv.id = $1 AND i.org_id = $2",
    )
    .bind(version_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The flat BOM of a release: its header, and its flat list as lines with `quantity` and `level`.
/// Only counted rows are in it. The walk from the release's version is refused with a
/// `BomWalkError` when it is too deep, too large or overflows. The child releases are as they
/// stood at the release. None when no release of the organization has the id.
pub async fn release_bom_flat(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<
    Option<(BomHeader, Result<Vec<pdm_core::BomLine>, pdm_core::BomWalkError>)>,
    PdmError,
> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let Some(header) = release_header_in(&mut conn, org_id, revision_id).await? else {
        return Ok(None);
    };
    let at = header
        .released_at
        .ok_or_else(|| PdmError::Internal("the release has no time".into()))?;
    let entries = match walk_bom_in(&mut conn, header.version_id, pdm_core::BomView::Flat).await? {
        Ok(entries) => entries,
        Err(error) => return Ok(Some((header, Err(error)))),
    };
    if entries.is_empty() {
        return Ok(Some((header, Ok(Vec::new()))));
    }
    let lines = bom_entry_lines(&mut conn, &entries, Some(at)).await?;
    Ok(Some((header, Ok(place_flat_lines(&entries, lines)))))
}

/// The lines of one version under a release. They are the first-level lines of the walk from
/// `parent_version_id`, with each child release as it stood at the release, and today's part
/// numbers. None when the release is not of the organization, or `parent_version_id` is not a
/// version of the organization.
pub async fn release_bom_below(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
    parent_version_id: Uuid,
) -> Result<Option<(BomHeader, Vec<pdm_core::BomLine>)>, PdmError> {
    // This read takes a connection of its own, so it runs before the walk takes one.
    if version_part_number(pool, org_id, parent_version_id).await?.is_none() {
        return Ok(None);
    }
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let Some(header) = release_header_in(&mut conn, org_id, revision_id).await? else {
        return Ok(None);
    };
    let at = header
        .released_at
        .ok_or_else(|| PdmError::Internal("the release has no time".into()))?;
    let entries = match walk_bom_in(&mut conn, parent_version_id, pdm_core::BomView::Level).await? {
        Ok(entries) => entries,
        Err(error) => return Err(bom_walk_refusal(error)),
    };
    let lines = bom_entry_lines(&mut conn, &entries, Some(at)).await?;
    Ok(Some((header, lines)))
}

/// The reason a strict organization refuses a production release, or None when no line refuses.
/// A reference line never refuses. A name line refuses when the PDM does not hold it, also when it
/// is purchased. A resolved `model` or `assembly` line refuses when its child has no release, or
/// when its child has only a preliminary release. With `skip_purchased`, a resolved purchased line
/// does not refuse. A drawing line never refuses. The message lists the refusing lines in order.
pub fn bom_release_refusal(lines: &[pdm_core::BomLine], skip_purchased: bool) -> Option<String> {
    let mut parts = Vec::new();
    for line in lines {
        if line.kind != "model" && line.kind != "assembly" {
            continue;
        }
        if line.bom_type == pdm_core::BomType::Reference {
            continue;
        }
        if let Some(name) = &line.name {
            parts.push(format!("{name} (not in the PDM)"));
        } else if skip_purchased && line.bom_type == pdm_core::BomType::Purchased {
            continue;
        } else if line.release_id.is_none() {
            parts.push(format!(
                "{} v{} (no release)",
                line.part_number,
                line.version.unwrap_or_default()
            ));
        } else if line.release_kind.as_deref() == Some("preliminary") {
            parts.push(format!(
                "{} v{} (preliminary)",
                line.part_number,
                line.version.unwrap_or_default()
            ));
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "{} part(s) of this version are not released: {}",
        parts.len(),
        parts.join(", ")
    ))
}

/// Whether the organization's purchased parts need no production release (the setting
/// `release_bom_skip_purchased`). Missing means false.
pub async fn release_bom_skip_purchased(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
) -> Result<bool, PdmError> {
    sqlx::query_scalar(
        "SELECT COALESCE((settings->>$1)::bool, false) FROM organizations WHERE id = $2",
    )
    .bind(RELEASE_BOM_SKIP_PURCHASED_KEY)
    .bind(org_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

/// The organization's required properties (`settings->'release_required_properties'`). Missing
/// means every kind is off.
pub async fn required_properties(
    pool: impl sqlx::PgExecutor<'_>,
    org_id: Uuid,
) -> Result<pdm_core::RequiredProperties, PdmError> {
    let v: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT settings->$1 FROM organizations WHERE id = $2",
    )
    .bind(RELEASE_REQUIRED_PROPERTIES_KEY)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?
    .flatten();
    Ok(pdm_core::RequiredProperties::from_stored(v.as_ref()))
}

/// Store the rules of the named kinds and keep the others. One UPDATE merges the named kinds into
/// the stored object, so two admins who save two kinds at once keep both. Returns the stored rules
/// of all three kinds.
pub async fn set_required_properties(
    pool: &PgPool,
    org_id: Uuid,
    changes: &std::collections::BTreeMap<pdm_core::DesignKind, pdm_core::KindRule>,
) -> Result<pdm_core::RequiredProperties, PdmError> {
    if changes.is_empty() {
        return required_properties(pool, org_id).await;
    }
    let changes: serde_json::Map<String, serde_json::Value> = changes
        .iter()
        .map(|(kind, rule)| {
            serde_json::to_value(rule).map(|v| (kind.as_str().to_string(), v))
        })
        .collect::<Result<_, _>>()
        .map_err(|e| PdmError::Internal(e.to_string()))?;
    let stored: Option<serde_json::Value> = sqlx::query_scalar(
        "UPDATE organizations
            SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), ARRAY[$1::text],
                                     COALESCE(settings->$1, '{}'::jsonb) || $3::jsonb, true)
          WHERE id = $2
          RETURNING settings->$1",
    )
    .bind(RELEASE_REQUIRED_PROPERTIES_KEY)
    .bind(org_id)
    .bind(serde_json::Value::Object(changes))
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?
    .flatten();
    Ok(pdm_core::RequiredProperties::from_stored(stored.as_ref()))
}

/// The distinct property keys of the organization's items, sorted, at most 500.
pub async fn used_property_keys(pool: &PgPool, org_id: Uuid) -> Result<Vec<String>, PdmError> {
    sqlx::query_scalar(
        "SELECT DISTINCT p.prop_key FROM properties p
           JOIN items i ON i.id = p.item_id
          WHERE i.org_id = $1
          ORDER BY p.prop_key
          LIMIT 500",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The required-properties check of one version of the organization, against its rules. With
/// `snapshot`, the check reads it. Without, it reads the item's values now. None when the version
/// is not the organization's. The kind comes from the file name, and from the uses that the
/// version stored at check-in (one query).
pub async fn check_release_properties(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    version_id: Uuid,
    snapshot: Option<&serde_json::Value>,
) -> Result<Option<pdm_core::RequiredPropertiesCheck>, PdmError> {
    type Evidence = (String, String, Uuid, Option<bool>, Option<bool>, bool, bool);
    let evidence: Option<Evidence> = sqlx::query_as(
        "SELECT f.filename, v.native_format, f.item_id, v.own_bodies, v.references_reported,
                EXISTS (SELECT 1 FROM version_references r
                         WHERE r.from_version_id = v.id AND r.kind IN ('model', 'assembly')
                           AND r.occurrences > r.reference_count)
                OR EXISTS (SELECT 1 FROM version_unresolved_references u
                            WHERE u.from_version_id = v.id AND u.kind IN ('model', 'assembly')
                              AND u.occurrences > u.reference_count) AS uses_design,
                EXISTS (SELECT 1 FROM version_references r
                         WHERE r.from_version_id = v.id AND r.kind = 'drawing')
                OR EXISTS (SELECT 1 FROM version_unresolved_references u
                            WHERE u.from_version_id = v.id AND u.kind = 'drawing') AS draws_design
           FROM file_versions v
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
          WHERE v.id = $1 AND i.org_id = $2",
    )
    .bind(version_id)
    .bind(org_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    let Some((filename, native_format, item_id, own_bodies, references_reported, uses_design, draws_design)) =
        evidence
    else {
        return Ok(None);
    };
    let found = pdm_core::release_properties::design_kind_of_version(
        &filename,
        &native_format,
        uses_design,
        draws_design,
        own_bodies,
        references_reported,
    );
    let rules = required_properties(&mut *conn, org_id).await?;
    let current;
    let snapshot = match snapshot {
        Some(s) => s,
        None => {
            // The item can be deleted after the first query. Its snapshot is then null.
            let read: Option<serde_json::Value> =
                sqlx::query_scalar(&format!("SELECT {}", item_snapshot_sql("$1")))
                    .bind(item_id)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(PdmError::Db)?;
            let Some(read) = read else {
                return Ok(None);
            };
            current = read;
            &current
        }
    };
    let name = pdm_core::version_filename(&filename, &native_format);
    Ok(Some(pdm_core::release_properties::check_required_properties(&rules, found, &name, snapshot)))
}

/// The part number of a release snapshot, or an empty text when it has none.
pub(crate) fn snapshot_part_number(snapshot: Option<&serde_json::Value>) -> String {
    snapshot
        .and_then(|s| s.get("part_number"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

#[cfg(test)]
mod bom_release_refusal_tests {
    use super::*;
    use pdm_core::BomType;

    /// A resolved line of `kind` for a child part `pn`, version 1, with the given release kind.
    fn resolved(kind: &str, pn: &str, release_kind: Option<&str>) -> pdm_core::BomLine {
        pdm_core::BomLine {
            child_item_id: Some(Uuid::nil()),
            child_version_id: Some(Uuid::nil()),
            version: Some(1),
            name: None,
            kind: kind.to_string(),
            occurrences: 1,
            part_number: pn.to_string(),
            description: String::new(),
            release_id: release_kind.map(|_| Uuid::nil()),
            release_label: release_kind.map(|_| "A".to_string()),
            release_kind: release_kind.map(str::to_string),
            newer_release_label: None,
            newer_release_version: None,
            has_children: false,
            references_reported: Some(true),
            obsolete: false,
            quantity: None,
            level: None,
            bom_type: BomType::Normal,
            counted: true,
            own_bodies: None,
        }
    }

    fn name_line(kind: &str, name: &str) -> pdm_core::BomLine {
        pdm_core::BomLine {
            child_item_id: None,
            child_version_id: None,
            version: None,
            name: Some(name.to_string()),
            kind: kind.to_string(),
            occurrences: 1,
            part_number: String::new(),
            description: String::new(),
            release_id: None,
            release_label: None,
            release_kind: None,
            newer_release_label: None,
            newer_release_version: None,
            has_children: false,
            references_reported: None,
            obsolete: false,
            quantity: None,
            level: None,
            bom_type: BomType::Normal,
            counted: true,
            own_bodies: None,
        }
    }

    #[test]
    fn no_lines_and_released_children_do_not_refuse() {
        assert_eq!(bom_release_refusal(&[], false), None);
        let lines = [resolved("model", "CH-1", Some("production"))];
        assert_eq!(bom_release_refusal(&lines, false), None);
    }

    #[test]
    fn a_child_with_no_release_refuses() {
        let lines = [resolved("assembly", "CH-2", None)];
        assert_eq!(
            bom_release_refusal(&lines, false).as_deref(),
            Some("1 part(s) of this version are not released: CH-2 v1 (no release)")
        );
    }

    #[test]
    fn a_child_with_only_a_preliminary_release_refuses() {
        let lines = [resolved("model", "CH-3", Some("preliminary"))];
        assert_eq!(
            bom_release_refusal(&lines, false).as_deref(),
            Some("1 part(s) of this version are not released: CH-3 v1 (preliminary)")
        );
    }

    #[test]
    fn a_name_the_pdm_does_not_hold_refuses() {
        let lines = [name_line("model", "far.sc")];
        assert_eq!(
            bom_release_refusal(&lines, false).as_deref(),
            Some("1 part(s) of this version are not released: far.sc (not in the PDM)")
        );
    }

    #[test]
    fn a_drawing_never_refuses() {
        let lines = [resolved("drawing", "DW-1", None), name_line("drawing", "sheet.pdf")];
        assert_eq!(bom_release_refusal(&lines, false), None);
    }

    #[test]
    fn an_obsolete_child_refuses_only_without_a_production_release() {
        let mut line = resolved("model", "CH-4", None);
        line.obsolete = true;
        assert_eq!(
            bom_release_refusal(&[line], false).as_deref(),
            Some("1 part(s) of this version are not released: CH-4 v1 (no release)")
        );
        let mut preliminary = resolved("assembly", "CH-4", Some("preliminary"));
        preliminary.obsolete = true;
        assert_eq!(
            bom_release_refusal(&[preliminary], false).as_deref(),
            Some("1 part(s) of this version are not released: CH-4 v1 (preliminary)")
        );
        let mut released = resolved("model", "CH-5", Some("production"));
        released.obsolete = true;
        assert_eq!(bom_release_refusal(&[released], false), None);
        let mut drawing = resolved("drawing", "DW-2", None);
        drawing.obsolete = true;
        assert_eq!(bom_release_refusal(&[drawing], false), None);
    }

    #[test]
    fn the_message_lists_the_refusing_lines_in_order() {
        let lines = [
            resolved("model", "CH-1", Some("production")),
            resolved("model", "CH-2", None),
            resolved("drawing", "DW-1", None),
            name_line("assembly", "far.sc"),
        ];
        assert_eq!(
            bom_release_refusal(&lines, false).as_deref(),
            Some(
                "2 part(s) of this version are not released: CH-2 v1 (no release), far.sc (not in the PDM)"
            )
        );
    }

    #[test]
    fn a_reference_never_refuses() {
        let mut reference = resolved("model", "CH-6", None);
        reference.bom_type = BomType::Reference;
        reference.counted = false;
        let mut reference_name = name_line("model", "far.sc");
        reference_name.bom_type = BomType::Reference;
        reference_name.counted = false;
        assert_eq!(bom_release_refusal(&[reference, reference_name], false), None);
    }

    #[test]
    fn a_purchased_part_needs_no_release_only_with_the_setting() {
        let mut purchased = resolved("model", "CH-7", None);
        purchased.bom_type = BomType::Purchased;
        assert!(bom_release_refusal(std::slice::from_ref(&purchased), false).is_some());
        assert_eq!(bom_release_refusal(std::slice::from_ref(&purchased), true), None);
        // A purchased name that the PDM does not hold still refuses.
        let mut purchased_name = name_line("model", "gear.sc");
        purchased_name.bom_type = BomType::Purchased;
        assert!(bom_release_refusal(&[purchased_name], true).is_some());
    }

    #[test]
    fn a_phantom_without_a_row_is_checked_by_its_release() {
        let mut phantom = resolved("model", "CH-8", None);
        phantom.bom_type = BomType::Phantom;
        phantom.counted = false;
        assert!(bom_release_refusal(&[phantom], false).is_some());
    }
}

/// The CAM client that made an NC program, the messages it raised, and the input versions it
/// used. A route fills it from the request. `Default` is a program with none of these.
#[derive(Debug, Clone, Default)]
pub struct NcProgramProvenance {
    pub router_sheet: Option<RouterSheetInput>,
    /// Made by the client: sending it again returns the stored program. None lets the server
    /// make one.
    pub id: Option<Uuid>,
    pub generator: Option<String>,
    pub generator_version: Option<String>,
    pub warnings: Vec<String>,
    pub inputs: Vec<NcProgramInputIn>,
    /// The checks the client ran on the program. Empty when none.
    pub checks: Vec<NcCheckIn>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RouterSheetInput {
    pub nest_id: Uuid,
    pub sheet_index: i32,
    pub stage: u8,
}

/// One check that the CAM client ran on an NC program, as the client sends it.
#[derive(Debug, Clone, Deserialize)]
pub struct NcCheckIn {
    /// The check name: 1 to 64 characters of a-z, 0-9 and underscore.
    pub name: String,
    pub passed: bool,
    /// What the check found. Optional.
    #[serde(default)]
    pub detail: Option<String>,
}

/// One check as a program stores it. `detail` is empty when none was given.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NcCheck {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

/// The most checks one program holds.
pub const NC_CHECKS_MAX: usize = 50;
/// The longest check name, in characters.
pub const NC_CHECK_NAME_MAX_CHARS: usize = 64;
/// The longest check detail, in characters.
pub const NC_CHECK_DETAIL_MAX_CHARS: usize = 2000;

/// Check the checks of one NC program and return them as stored. The names are unique in the
/// program. A detail keeps its line breaks and loses its outer spaces.
pub fn check_nc_checks(checks: &[NcCheckIn]) -> Result<Vec<NcCheck>, PdmError> {
    if checks.len() > NC_CHECKS_MAX {
        return Err(PdmError::Validation(format!(
            "a program holds at most {NC_CHECKS_MAX} checks"
        )));
    }
    let mut stored: Vec<NcCheck> = Vec::with_capacity(checks.len());
    for (n, check) in checks.iter().enumerate() {
        let no = n + 1;
        let name = check.name.as_str();
        let name_len = name.chars().count();
        if name_len == 0
            || name_len > NC_CHECK_NAME_MAX_CHARS
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(PdmError::Validation(format!(
                "check {no}: the name must hold 1 to {NC_CHECK_NAME_MAX_CHARS} characters of a-z, 0-9 and underscore"
            )));
        }
        if stored.iter().any(|other| other.name == name) {
            return Err(PdmError::Validation(format!(
                "check {no}: the name is already a check of this program"
            )));
        }
        let detail = check.detail.as_deref().unwrap_or("").trim();
        if detail.chars().count() > NC_CHECK_DETAIL_MAX_CHARS {
            return Err(PdmError::Validation(format!(
                "check {no}: the detail may hold at most {NC_CHECK_DETAIL_MAX_CHARS} characters"
            )));
        }
        if detail.chars().any(|c| c.is_control() && c != '\n' && c != '\r') {
            return Err(PdmError::Validation(format!(
                "check {no}: the detail may not hold control characters except line breaks"
            )));
        }
        stored.push(NcCheck {
            name: name.to_string(),
            passed: check.passed,
            detail: detail.to_string(),
        });
    }
    Ok(stored)
}

/// One input version that a program was made from, as the client sends it.
#[derive(Debug, Clone, Deserialize)]
pub struct NcProgramInputIn {
    pub role: String,
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub sha256: String,
}

/// The roles an input can have.
pub const NC_INPUT_ROLES: [&str; 5] = ["post", "machine", "tool_library", "template", "setup"];
/// The longest generator name or version, in characters.
pub const NC_GENERATOR_MAX_CHARS: usize = 100;
/// The most warnings one program holds.
pub const NC_WARNINGS_MAX: usize = 64;
/// The longest warning, in characters.
pub const NC_WARNING_MAX_CHARS: usize = 2000;
/// The most inputs one program holds.
pub const NC_INPUTS_MAX: usize = 32;

/// Check the provenance fields that need no database. Returns the cleaned copy: trimmed text,
/// empty text as None, and lower-case digests.
pub fn check_nc_provenance(prov: &NcProgramProvenance) -> Result<NcProgramProvenance, PdmError> {
    let generator = clean_nc_text("the generator", prov.generator.as_deref(), NC_GENERATOR_MAX_CHARS)?;
    let generator_version = clean_nc_text(
        "the generator version",
        prov.generator_version.as_deref(),
        NC_GENERATOR_MAX_CHARS,
    )?;
    if prov.warnings.len() > NC_WARNINGS_MAX {
        return Err(PdmError::Validation(format!(
            "a program holds at most {NC_WARNINGS_MAX} warnings"
        )));
    }
    let mut warnings = Vec::with_capacity(prov.warnings.len());
    for warning in &prov.warnings {
        let trimmed = warning.trim();
        if trimmed.is_empty() {
            return Err(PdmError::Validation("a warning may not be empty".into()));
        }
        if trimmed.chars().count() > NC_WARNING_MAX_CHARS {
            return Err(PdmError::Validation(format!(
                "a warning holds at most {NC_WARNING_MAX_CHARS} characters"
            )));
        }
        if trimmed.chars().any(|c| c.is_control() && c != '\n' && c != '\r') {
            return Err(PdmError::Validation(
                "a warning may not hold control characters except line breaks".into(),
            ));
        }
        warnings.push(trimmed.to_string());
    }
    if prov.inputs.len() > NC_INPUTS_MAX {
        return Err(PdmError::Validation(format!(
            "a program holds at most {NC_INPUTS_MAX} inputs"
        )));
    }
    let mut inputs: Vec<NcProgramInputIn> = Vec::with_capacity(prov.inputs.len());
    for (n, input) in prov.inputs.iter().enumerate() {
        let no = n + 1;
        if !NC_INPUT_ROLES.contains(&input.role.as_str()) {
            return Err(PdmError::Validation(format!(
                "input {no}: the role must be post, machine, tool_library, template or setup"
            )));
        }
        let sha = input.sha256.to_ascii_lowercase();
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(PdmError::Validation(format!(
                "input {no} ({}): the sha256 must be 64 hexadecimal characters",
                input.role
            )));
        }
        if inputs
            .iter()
            .any(|other| other.role == input.role && other.item_id == input.item_id)
        {
            return Err(PdmError::Validation(format!(
                "input {no} ({}): the item is already an input in this role",
                input.role
            )));
        }
        inputs.push(NcProgramInputIn {
            role: input.role.clone(),
            item_id: input.item_id,
            file_version_id: input.file_version_id,
            sha256: sha,
        });
    }
    let checks = check_nc_checks(&prov.checks)?
        .into_iter()
        .map(|c| NcCheckIn { name: c.name, passed: c.passed, detail: Some(c.detail) })
        .collect();
    Ok(NcProgramProvenance {
        id: prov.id,
        router_sheet: prov.router_sheet.clone(),
        generator,
        generator_version,
        warnings,
        inputs,
        checks,
    })
}

/// Trim an optional text field and check its length and control characters. Empty text is None.
fn clean_nc_text(field: &str, value: Option<&str>, max_chars: usize) -> Result<Option<String>, PdmError> {
    let trimmed = value.unwrap_or("").trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > max_chars {
        return Err(PdmError::Validation(format!(
            "{field} may hold at most {max_chars} characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(PdmError::Validation(format!("{field} may not hold control characters")));
    }
    Ok(Some(trimmed.to_string()))
}

/// The 409 for an NC program id that another item or organization holds.
fn nc_program_id_taken() -> PdmError {
    PdmError::conflict_because("id_taken", "this NC program id is taken. Make a new one")
}

async fn router_sheet_provenance(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: Uuid,
    file_version_id: Option<Uuid>,
    sheet: &RouterSheetInput,
) -> Result<serde_json::Value, PdmError> {
    if !(1..=3).contains(&sheet.stage) {
        return Err(PdmError::Validation("router program stage must be 1, 2 or 3".into()));
    }
    let source_versions = sqlx::query_scalar::<_, serde_json::Value>(
        r#"SELECT COALESCE(
               (SELECT jsonb_agg(to_jsonb(src) ORDER BY src.item_id, src.file_version_id)
                FROM (SELECT DISTINCT pl.item_id, pl.file_version_id
                      FROM laser_nest_placements pl
                      WHERE pl.sheet_id = sh.id AND pl.org_id = sh.org_id) src),
               '[]'::jsonb)
           FROM laser_nest_sheets sh
           JOIN laser_nests nest ON nest.id = sh.nest_id AND nest.org_id = sh.org_id
           JOIN file_versions v ON v.id = $4
           JOIN file_blobs b ON b.id = v.blob_id AND b.org_id = sh.org_id
           WHERE sh.org_id = $1 AND sh.nest_id = $2 AND sh.sheet_index = $3
             AND nest.status = 'completed' AND sh.dxf_sha = b.sha256"#,
    )
    .bind(org_id)
    .bind(sheet.nest_id)
    .bind(sheet.sheet_index)
    .bind(file_version_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::Validation("the pinned DXF version does not match the nest sheet".into()))?;
    Ok(serde_json::json!({
        "nest_id": sheet.nest_id, "sheet_index": sheet.sheet_index,
        "stage": sheet.stage, "source_versions": source_versions,
    }))
}

/// Record an NC program with its provenance and inputs, in one transaction. The bool is true
/// when the program id was stored before for the same item, and then nothing changes. `by_user`
/// is the user who records the program.
#[allow(clippy::too_many_arguments)]
pub async fn create_nc_program(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    file_version_id: Option<Uuid>,
    mfg_setup_id: Option<Uuid>,
    cam_project_id: Option<Uuid>,
    machine_id: Option<Uuid>,
    post_processor_id: Option<Uuid>,
    post_processor_version: Option<&str>,
    gcode_sha256: Option<&str>,
    file_name: Option<&str>,
    prov: &NcProgramProvenance,
    by_user: Uuid,
) -> Result<(NcProgram, bool), PdmError> {
    let file_name = file_name.map(clean_nc_file_name).transpose()?;
    let gcode_sha256 = gcode_sha256.map(str::to_ascii_lowercase);
    let prov = check_nc_provenance(prov)?;
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let mut refs = vec![OrgRef::Item(item_id)];
    refs.extend(file_version_id.map(|version_id| OrgRef::ItemVersion {
        item_id,
        version_id,
    }));
    refs.extend(mfg_setup_id.map(OrgRef::MfgSetup));
    refs.extend(cam_project_id.map(OrgRef::CamProject));
    refs.extend(machine_id.map(OrgRef::Machine));
    refs.extend(post_processor_id.map(OrgRef::PostProcessor));
    require_org_refs(&mut tx, org_id, &refs).await?;
    let checks = check_nc_checks(&prov.checks)?;
    let checks_json =
        serde_json::to_value(&checks).map_err(|e| PdmError::Internal(e.to_string()))?;
    let failed_checks = checks.iter().filter(|c| !c.passed).count() as i32;
    let router_sheet = match &prov.router_sheet {
        Some(sheet) => Some(router_sheet_provenance(&mut tx, org_id, file_version_id, sheet).await?),
        None => None,
    };
    let inserted = sqlx::query_as::<_, NcProgram>(
        "INSERT INTO nc_programs (id, org_id, item_id, file_version_id, mfg_setup_id, cam_project_id,
            machine_id, post_processor_id, post_processor_version, gcode_sha256, file_name,
            generator, generator_version, warnings, created_by, checks, failed_checks, router_sheet)
         VALUES (COALESCE($1::uuid, gen_random_uuid()), $2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18)
         ON CONFLICT (id) DO NOTHING RETURNING *",
    )
    .bind(prov.id)
    .bind(org_id)
    .bind(item_id)
    .bind(file_version_id)
    .bind(mfg_setup_id)
    .bind(cam_project_id)
    .bind(machine_id)
    .bind(post_processor_id)
    .bind(post_processor_version)
    .bind(gcode_sha256)
    .bind(file_name)
    .bind(&prov.generator)
    .bind(&prov.generator_version)
    .bind(&prov.warnings)
    .bind(by_user)
    .bind(checks_json)
    .bind(failed_checks)
    .bind(router_sheet)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some(program) = inserted else {
        // The id is stored already. It is a duplicate only for the same item in this organization.
        // Another organization's row is never read here.
        let stored = match prov.id {
            Some(id) => sqlx::query_as::<_, NcProgram>(
                "SELECT * FROM nc_programs WHERE org_id = $1 AND id = $2",
            )
            .bind(org_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?,
            None => None,
        };
        return match stored {
            Some(row) if row.item_id == item_id => Ok((row, true)),
            _ => Err(nc_program_id_taken()),
        };
    };
    for (n, input) in prov.inputs.iter().enumerate() {
        check_nc_program_input(&mut tx, org_id, n + 1, input).await?;
        sqlx::query(
            "INSERT INTO nc_program_inputs (nc_program_id, role, item_id, file_version_id, sha256)
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(program.id)
        .bind(&input.role)
        .bind(input.item_id)
        .bind(input.file_version_id)
        .bind(&input.sha256)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok((program, false))
}

/// Check one input against the database: its item is in the organization, the version belongs
/// to the item, and the version's blob digest is `sha256`. Each message names the input.
async fn check_nc_program_input(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    no: usize,
    input: &NcProgramInputIn,
) -> Result<(), PdmError> {
    let item_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM items WHERE org_id = $1 AND id = $2)")
            .bind(org_id)
            .bind(input.item_id)
            .fetch_one(&mut *conn)
            .await
            .map_err(PdmError::Db)?;
    if !item_exists {
        return Err(PdmError::Validation(format!(
            "input {no} ({}): the item is not in this organization",
            input.role
        )));
    }
    match pinned_version_problem(conn, org_id, input.item_id, input.file_version_id, &input.sha256)
        .await?
    {
        Some(reason) => Err(PdmError::Validation(format!("input {no} ({}): {reason}", input.role))),
        None => Ok(()),
    }
}

/// Why a pinned version is not right, or None when it is a version of the item in this
/// organization and its blob digest is `sha256`. The text names the problem, not the input.
async fn pinned_version_problem(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    item_id: Uuid,
    version_id: Uuid,
    sha256: &str,
) -> Result<Option<&'static str>, PdmError> {
    let digest: Option<String> = sqlx::query_scalar(
        "SELECT b.sha256 FROM file_versions fv
           JOIN files f ON f.id = fv.file_id
           JOIN file_blobs b ON b.id = fv.blob_id
          WHERE fv.id = $1 AND f.item_id = $2 AND b.org_id = $3",
    )
    .bind(version_id)
    .bind(item_id)
    .bind(org_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    Ok(match digest {
        None => Some("the version is not a version of the item"),
        Some(d) if d.to_ascii_lowercase() != sha256 => Some("the sha256 is not the digest of the version"),
        Some(_) => None,
    })
}

/// One input of an NC program, with whether its item has a newer version than the pinned one.
/// `current_version_id` is the item's newest version, NULL when the item has no file.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct NcProgramInput {
    pub role: String,
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub sha256: String,
    pub version_seq: Option<i32>,
    pub current_version_id: Option<Uuid>,
    pub outdated: bool,
}

/// The inputs of one NC program, by role, then item. NotFound when the program is not in the
/// organization.
pub async fn list_nc_program_inputs(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Vec<NcProgramInput>, PdmError> {
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM nc_programs WHERE org_id = $1 AND id = $2")
            .bind(org_id)
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    if exists.is_none() {
        return Err(PdmError::NotFound(format!("NC program {id}")));
    }
    sqlx::query_as::<_, NcProgramInput>(
        "SELECT i.role, i.item_id, i.file_version_id, i.sha256, fv.seq AS version_seq,
                cur.id AS current_version_id, COALESCE(cur.seq > fv.seq, FALSE) AS outdated
           FROM nc_program_inputs i
           LEFT JOIN file_versions fv ON fv.id = i.file_version_id
           LEFT JOIN files f ON f.item_id = i.item_id
           LEFT JOIN LATERAL (
               SELECT v.id, v.seq FROM file_versions v
                WHERE v.file_id = f.id ORDER BY v.seq DESC LIMIT 1
           ) cur ON TRUE
          WHERE i.nc_program_id = $1
          ORDER BY i.role, i.item_id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The longest NC program file name, in characters.
pub const NC_FILE_NAME_MAX_CHARS: usize = 255;

/// Trim an NC program file name and check it. The name holds 1 to 255 characters and no slash,
/// backslash or control character.
pub fn clean_nc_file_name(name: &str) -> Result<String, PdmError> {
    let trimmed = name.trim();
    let len = trimmed.chars().count();
    if len == 0 || len > NC_FILE_NAME_MAX_CHARS {
        return Err(PdmError::Validation(format!(
            "the file name must hold 1 to {NC_FILE_NAME_MAX_CHARS} characters"
        )));
    }
    if trimmed.chars().any(|c| c == '/' || c == '\\' || c.is_control()) {
        return Err(PdmError::Validation(
            "the file name may not hold a slash, a backslash or a control character".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// One NC program of the organization, or None.
pub async fn get_nc_program(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<NcProgram>, PdmError> {
    sqlx::query_as::<_, NcProgram>("SELECT * FROM nc_programs WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// One row of the pull log: a download of an NC program's G-code file.
/// `by_name` is the user's display name, or NULL when the user no longer exists.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct NcProgramPull {
    pub id: i64,
    pub sha256: String,
    pub by_user: Option<Uuid>,
    pub by_name: Option<String>,
    pub at: DateTime<Utc>,
}

/// Add one pull row for a download of an NC program's G-code file.
pub async fn record_nc_program_pull(
    pool: &PgPool,
    org_id: Uuid,
    nc_program_id: Uuid,
    sha256: &str,
    by_user: Option<Uuid>,
) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO nc_program_pulls (org_id, nc_program_id, sha256, by_user)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(org_id)
    .bind(nc_program_id)
    .bind(sha256)
    .bind(by_user)
    .execute(pool)
    .await
    .map(|_| ())
    .map_err(PdmError::Db)
}

/// The pull log of one NC program, newest first. NotFound when the program is not in the
/// organization.
pub async fn list_nc_program_pulls(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Vec<NcProgramPull>, PdmError> {
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM nc_programs WHERE org_id = $1 AND id = $2")
            .bind(org_id)
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    if exists.is_none() {
        return Err(PdmError::NotFound(format!("NC program {id}")));
    }
    sqlx::query_as::<_, NcProgramPull>(
        "SELECT p.id, p.sha256, p.by_user, u.display_name AS by_name, p.at
         FROM nc_program_pulls p
         LEFT JOIN users u ON u.id = p.by_user AND u.org_id = p.org_id
         WHERE p.org_id = $1 AND p.nc_program_id = $2
         ORDER BY p.id DESC",
    )
    .bind(org_id)
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The most changed lines in one floor edit.
pub const NC_FLOOR_EDIT_MAX_LINES: usize = 2000;

/// The longest changed line, in characters.
pub const NC_FLOOR_EDIT_LINE_MAX_CHARS: usize = 2000;

/// The earliest `noticed_at`, Unix seconds (2020-01-01 UTC).
const NC_FLOOR_EDIT_EARLIEST: i64 = 1_577_836_800;

/// One changed line of a floor edit. `op` is `-` for a line of the pulled copy or `+` for a line
/// of the edited copy. `at` is the line number in that copy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NcFloorEditLine {
    pub at: i64,
    pub op: String,
    pub text: String,
}

/// A floor edit as the client sends it (`POST /nc-programs/{id}/floor-edits`).
#[derive(Debug, Clone, Deserialize)]
pub struct NcFloorEditIn {
    /// Made by the client: sending it again is the same record.
    pub id: Uuid,
    pub sha256_before: String,
    pub sha256_after: String,
    pub size_after: i64,
    #[serde(default)]
    pub lines: Option<Vec<NcFloorEditLine>>,
    #[serde(default)]
    pub lines_added: Option<i32>,
    #[serde(default)]
    pub lines_removed: Option<i32>,
    #[serde(default)]
    pub note: String,
    /// When the client noticed the change, Unix seconds.
    pub noticed_at: i64,
    /// The computer that made the edit. Optional.
    #[serde(default)]
    pub workstation: Option<String>,
    /// The user on that computer. Optional.
    #[serde(default)]
    pub os_user: Option<String>,
    /// The name of the edited file, not its path. Optional.
    #[serde(default)]
    pub file_name: Option<String>,
    /// When the edited file was last changed, as an RFC 3339 time. Optional.
    #[serde(default)]
    pub file_modified_at: Option<DateTime<Utc>>,
}

/// A floor edit as stored. `recorded_by_name` is NULL when the user no longer exists.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct NcProgramFloorEdit {
    pub id: Uuid,
    pub nc_program_id: Uuid,
    pub sha256_before: String,
    pub sha256_after: String,
    pub size_after: i64,
    pub lines: Option<serde_json::Value>,
    pub lines_added: Option<i32>,
    pub lines_removed: Option<i32>,
    pub note: String,
    pub noticed_at: DateTime<Utc>,
    pub recorded_by: Option<Uuid>,
    pub recorded_by_name: Option<String>,
    pub received_at: DateTime<Utc>,
    /// The computer that made the edit. Empty when not given.
    pub workstation: String,
    /// The user on that computer. Empty when not given.
    pub os_user: String,
    /// The name of the edited file. Empty when not given.
    pub file_name: String,
    /// When the edited file was last changed. NULL when not given.
    pub file_modified_at: Option<DateTime<Utc>>,
}

/// Check the computer, the user and the file name of a floor edit. Returns them trimmed, as
/// (workstation, os_user, file_name). The text checks are the lease checks. An empty file name
/// is allowed.
pub fn check_nc_floor_edit_origin(input: &NcFloorEditIn) -> Result<(String, String, String), PdmError> {
    let workstation = lease_text(input.workstation.as_deref(), "the workstation")?;
    let os_user = lease_text(input.os_user.as_deref(), "the OS user")?;
    let file_name = input.file_name.as_deref().unwrap_or("").trim().to_string();
    if file_name.chars().count() > NC_FILE_NAME_MAX_CHARS {
        return Err(PdmError::Validation(format!(
            "the file name may hold at most {NC_FILE_NAME_MAX_CHARS} characters"
        )));
    }
    if file_name.chars().any(|c| c == '/' || c == '\\' || c.is_control()) {
        return Err(PdmError::Validation(
            "the file name may not hold a slash, a backslash or a control character".into(),
        ));
    }
    Ok((workstation, os_user, file_name))
}

/// Check a floor edit that needs no database. Returns the trimmed note. `now` is the server time.
pub fn check_nc_floor_edit(input: &NcFloorEditIn, now: DateTime<Utc>) -> Result<String, PdmError> {
    let hex = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if !hex(&input.sha256_before) || !hex(&input.sha256_after) {
        return Err(PdmError::Validation(
            "both digests must be 64 hexadecimal characters".into(),
        ));
    }
    if input.size_after < 0 {
        return Err(PdmError::Validation("the size after the edit can't be negative".into()));
    }
    if input.lines_added.is_some_and(|n| n < 0) || input.lines_removed.is_some_and(|n| n < 0) {
        return Err(PdmError::Validation("line counts can't be negative".into()));
    }
    if let Some(lines) = &input.lines {
        if lines.len() > NC_FLOOR_EDIT_MAX_LINES {
            return Err(PdmError::Validation(format!(
                "a floor edit lists at most {NC_FLOOR_EDIT_MAX_LINES} changed lines"
            )));
        }
        for line in lines {
            if line.at < 1 {
                return Err(PdmError::Validation("a changed line's line number starts at 1".into()));
            }
            if line.op != "-" && line.op != "+" {
                return Err(PdmError::Validation("a changed line's op is - or +".into()));
            }
            if line.text.chars().count() > NC_FLOOR_EDIT_LINE_MAX_CHARS
                || line.text.chars().any(|c| c.is_control() && c != '\t')
            {
                return Err(PdmError::Validation(format!(
                    "a changed line holds at most {NC_FLOOR_EDIT_LINE_MAX_CHARS} characters and no control character except tab"
                )));
            }
        }
    }
    if input.noticed_at < NC_FLOOR_EDIT_EARLIEST
        || input.noticed_at > now.timestamp() + Duration::days(1).num_seconds()
    {
        return Err(PdmError::Validation("noticed_at is outside the expected range".into()));
    }
    clean_nc_release_note(&input.note)
}

const NC_FLOOR_EDIT_SELECT: &str = "SELECT f.id, f.nc_program_id, f.sha256_before, f.sha256_after,
        f.size_after, f.lines, f.lines_added, f.lines_removed, f.note, f.noticed_at, f.recorded_by,
        u.display_name AS recorded_by_name, f.received_at, f.workstation, f.os_user, f.file_name,
        f.file_modified_at
   FROM nc_program_floor_edits f
   LEFT JOIN users u ON u.id = f.recorded_by AND u.org_id = f.org_id";

/// One floor edit of the organization, or None.
pub async fn get_nc_program_floor_edit(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<NcProgramFloorEdit>, PdmError> {
    sqlx::query_as::<_, NcProgramFloorEdit>(&format!(
        "{NC_FLOOR_EDIT_SELECT} WHERE f.org_id = $1 AND f.id = $2"
    ))
    .bind(org_id)
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Record a floor edit of a pulled NC program. The bool is true when this id was recorded before,
/// and then nothing changes. `sha256_before` must be a digest that the program had when a client
/// pulled it. NotFound when the program is not in the organization.
pub async fn record_nc_program_floor_edit(
    pool: &PgPool,
    org_id: Uuid,
    program_id: Uuid,
    by_user: Uuid,
    input: &NcFloorEditIn,
) -> Result<(NcProgramFloorEdit, bool), PdmError> {
    let note = check_nc_floor_edit(input, Utc::now())?;
    let (workstation, os_user, file_name) = check_nc_floor_edit_origin(input)?;
    let noticed_at = DateTime::<Utc>::from_timestamp(input.noticed_at, 0)
        .ok_or_else(|| PdmError::Validation("noticed_at isn't a time".into()))?;
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM nc_programs WHERE org_id = $1 AND id = $2")
            .bind(org_id)
            .bind(program_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    if exists.is_none() {
        return Err(PdmError::NotFound(format!("NC program {program_id}")));
    }
    if let Some(existing) = get_nc_program_floor_edit(pool, org_id, input.id).await? {
        return if existing.nc_program_id == program_id {
            Ok((existing, true))
        } else {
            Err(floor_edit_id_taken())
        };
    }
    let sha_before = input.sha256_before.to_ascii_lowercase();
    let pulled: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM nc_program_pulls
          WHERE org_id = $1 AND nc_program_id = $2 AND sha256 = $3)",
    )
    .bind(org_id)
    .bind(program_id)
    .bind(&sha_before)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)?;
    if !pulled {
        return Err(PdmError::Validation(
            "sha256_before is not a digest that was pulled for this program".into(),
        ));
    }
    let lines = match &input.lines {
        Some(l) => Some(serde_json::to_value(l).map_err(|e| PdmError::Internal(e.to_string()))?),
        None => None,
    };
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO nc_program_floor_edits (id, org_id, nc_program_id, sha256_before, sha256_after,
            size_after, lines, lines_added, lines_removed, note, noticed_at, recorded_by,
            workstation, os_user, file_name, file_modified_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT (id) DO NOTHING RETURNING id",
    )
    .bind(input.id)
    .bind(org_id)
    .bind(program_id)
    .bind(&sha_before)
    .bind(input.sha256_after.to_ascii_lowercase())
    .bind(input.size_after)
    .bind(lines)
    .bind(input.lines_added)
    .bind(input.lines_removed)
    .bind(&note)
    .bind(noticed_at)
    .bind(by_user)
    .bind(workstation)
    .bind(os_user)
    .bind(file_name)
    .bind(input.file_modified_at)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    match (inserted, get_nc_program_floor_edit(pool, org_id, input.id).await?) {
        (Some(_), Some(row)) => Ok((row, false)),
        (None, Some(row)) if row.nc_program_id == program_id => Ok((row, true)),
        // Another program of this organization holds the id, or another organization does. The
        // other organization's row is never read here.
        _ => Err(floor_edit_id_taken()),
    }
}

/// The 409 for a floor-edit id that another program or organization holds.
fn floor_edit_id_taken() -> PdmError {
    PdmError::conflict_because("id_taken", "this floor edit id is taken. Make a new one")
}

/// The floor-edit log of one NC program, newest `noticed_at` first. NotFound when the program is
/// not in the organization.
pub async fn list_nc_program_floor_edits(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Vec<NcProgramFloorEdit>, PdmError> {
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM nc_programs WHERE org_id = $1 AND id = $2")
            .bind(org_id)
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    if exists.is_none() {
        return Err(PdmError::NotFound(format!("NC program {id}")));
    }
    sqlx::query_as::<_, NcProgramFloorEdit>(&format!(
        "{NC_FLOOR_EDIT_SELECT} WHERE f.org_id = $1 AND f.nc_program_id = $2
         ORDER BY f.noticed_at DESC, f.received_at DESC"
    ))
    .bind(org_id)
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

#[cfg(test)]
mod nc_floor_edit_tests {
    use super::*;

    fn valid() -> NcFloorEditIn {
        NcFloorEditIn {
            id: Uuid::nil(),
            sha256_before: "a".repeat(64),
            sha256_after: "b".repeat(64),
            size_after: 10,
            lines: Some(vec![
                NcFloorEditLine { at: 2, op: "-".into(), text: "G0 X1".into() },
                NcFloorEditLine { at: 2, op: "+".into(), text: "G0 X2\tok".into() },
            ]),
            lines_added: Some(1),
            lines_removed: Some(1),
            note: "  fixed the lead-in\n".into(),
            noticed_at: Utc::now().timestamp(),
            workstation: None,
            os_user: None,
            file_name: None,
            file_modified_at: None,
        }
    }

    fn one_line(at: i64, op: &str, text: &str) -> Option<Vec<NcFloorEditLine>> {
        Some(vec![NcFloorEditLine { at, op: op.into(), text: text.into() }])
    }

    fn refused(input: &NcFloorEditIn) -> bool {
        matches!(check_nc_floor_edit(input, Utc::now()), Err(PdmError::Validation(_)))
    }

    #[test]
    fn a_valid_floor_edit_passes_and_keeps_the_trimmed_note() {
        assert_eq!(check_nc_floor_edit(&valid(), Utc::now()).ok().as_deref(), Some("fixed the lead-in"));
    }

    #[test]
    fn a_digest_must_be_64_hex_characters() {
        let mut short = valid();
        short.sha256_before = "a".repeat(63);
        assert!(refused(&short));
        let mut not_hex = valid();
        not_hex.sha256_after = "g".repeat(64);
        assert!(refused(&not_hex));
    }

    #[test]
    fn a_line_op_is_minus_or_plus() {
        let mut input = valid();
        input.lines = one_line(2, "~", "G0 X1");
        assert!(refused(&input));
    }

    #[test]
    fn a_line_number_starts_at_one() {
        let mut input = valid();
        input.lines = one_line(0, "-", "G0 X1");
        assert!(refused(&input));
    }

    #[test]
    fn a_line_holds_no_control_character_except_tab() {
        let mut input = valid();
        input.lines = one_line(2, "-", "G0\u{7}");
        assert!(refused(&input));
        let mut tab = valid();
        tab.lines = one_line(2, "-", "G0\tX1");
        assert!(!refused(&tab));
    }

    #[test]
    fn a_floor_edit_lists_at_most_2000_lines() {
        let mut input = valid();
        input.lines = Some(
            (0..NC_FLOOR_EDIT_MAX_LINES)
                .map(|_| NcFloorEditLine { at: 1, op: "+".into(), text: String::new() })
                .collect(),
        );
        assert!(!refused(&input));
        input.lines = Some(
            (0..=NC_FLOOR_EDIT_MAX_LINES)
                .map(|_| NcFloorEditLine { at: 1, op: "+".into(), text: String::new() })
                .collect(),
        );
        assert!(refused(&input));
    }

    #[test]
    fn noticed_at_is_from_2020_and_at_most_a_day_ahead() {
        let mut early = valid();
        early.noticed_at = 1_577_836_799;
        assert!(refused(&early));
        let mut two_days = valid();
        two_days.noticed_at = Utc::now().timestamp() + 2 * 86_400;
        assert!(refused(&two_days));
        let mut ahead = valid();
        ahead.noticed_at = Utc::now().timestamp() + 3_600;
        assert!(!refused(&ahead));
    }

    #[test]
    fn a_note_holds_no_control_character_except_line_breaks() {
        let mut input = valid();
        input.note = "a\u{7}b".into();
        assert!(refused(&input));
    }

    #[test]
    fn counts_and_size_are_not_negative() {
        let mut size = valid();
        size.size_after = -1;
        assert!(refused(&size));
        let mut count = valid();
        count.lines_removed = Some(-1);
        assert!(refused(&count));
    }
}

#[cfg(test)]
mod nc_file_name_tests {
    use super::*;

    #[test]
    fn file_name_is_trimmed_and_keeps_spaces_inside() {
        assert_eq!(clean_nc_file_name("  bracket 01.nc ").ok().as_deref(), Some("bracket 01.nc"));
    }

    #[test]
    fn file_name_holds_1_to_255_characters() {
        assert!(matches!(clean_nc_file_name(""), Err(PdmError::Validation(_))));
        assert!(matches!(clean_nc_file_name("   "), Err(PdmError::Validation(_))));
        let max = "a".repeat(NC_FILE_NAME_MAX_CHARS);
        assert!(clean_nc_file_name(&max).is_ok());
        let too_long = "a".repeat(NC_FILE_NAME_MAX_CHARS + 1);
        assert!(matches!(clean_nc_file_name(&too_long), Err(PdmError::Validation(_))));
        // The limit counts characters, not bytes.
        let wide = "é".repeat(NC_FILE_NAME_MAX_CHARS);
        assert!(clean_nc_file_name(&wide).is_ok());
    }

    #[test]
    fn file_name_refuses_separators_and_control_characters() {
        assert!(matches!(clean_nc_file_name("a/b.nc"), Err(PdmError::Validation(_))));
        assert!(matches!(clean_nc_file_name("a\\b.nc"), Err(PdmError::Validation(_))));
        assert!(matches!(clean_nc_file_name("a\nb.nc"), Err(PdmError::Validation(_))));
        assert!(matches!(clean_nc_file_name("a\tb.nc"), Err(PdmError::Validation(_))));
    }
}

#[cfg(test)]
mod nc_checks_tests {
    use super::*;

    fn check(name: &str, passed: bool, detail: Option<&str>) -> NcCheckIn {
        NcCheckIn { name: name.into(), passed, detail: detail.map(str::to_string) }
    }

    #[test]
    fn a_check_name_holds_lower_case_letters_digits_and_underscore() {
        assert!(check_nc_checks(&[check("bore_depth_2", true, None)]).is_ok());
        assert!(matches!(check_nc_checks(&[check("", true, None)]), Err(PdmError::Validation(_))));
        assert!(matches!(check_nc_checks(&[check("Bore", true, None)]), Err(PdmError::Validation(_))));
        assert!(matches!(check_nc_checks(&[check("bore-depth", true, None)]), Err(PdmError::Validation(_))));
        assert!(matches!(check_nc_checks(&[check("bore depth", true, None)]), Err(PdmError::Validation(_))));
        assert!(matches!(check_nc_checks(&[check("bore.depth", true, None)]), Err(PdmError::Validation(_))));
    }

    #[test]
    fn a_check_name_holds_at_most_64_characters() {
        assert!(check_nc_checks(&[check(&"a".repeat(64), true, None)]).is_ok());
        assert!(matches!(
            check_nc_checks(&[check(&"a".repeat(65), true, None)]),
            Err(PdmError::Validation(_))
        ));
    }

    #[test]
    fn check_names_are_unique_in_one_program() {
        let twice = [check("tab_depth", true, None), check("tab_depth", false, None)];
        assert!(matches!(check_nc_checks(&twice), Err(PdmError::Validation(_))));
        let two = [check("tab_depth", true, None), check("tab_width", true, None)];
        assert!(check_nc_checks(&two).is_ok());
    }

    #[test]
    fn a_program_holds_at_most_50_checks() {
        let fifty: Vec<NcCheckIn> = (0..50).map(|n| check(&format!("c{n}"), true, None)).collect();
        assert!(check_nc_checks(&fifty).is_ok());
        let mut more = fifty;
        more.push(check("extra", true, None));
        assert!(matches!(check_nc_checks(&more), Err(PdmError::Validation(_))));
    }

    #[test]
    fn a_detail_holds_at_most_2000_characters_and_no_control_character() {
        assert!(check_nc_checks(&[check("a", false, Some(&"x".repeat(2000)))]).is_ok());
        assert!(matches!(
            check_nc_checks(&[check("a", false, Some(&"x".repeat(2001)))]),
            Err(PdmError::Validation(_))
        ));
        assert!(matches!(
            check_nc_checks(&[check("a", false, Some("bad\u{7}"))]),
            Err(PdmError::Validation(_))
        ));
    }

    #[test]
    fn a_detail_keeps_line_breaks_and_loses_outer_spaces() {
        let stored = check_nc_checks(&[check("a", false, Some("  line 1\nline 2 \n"))]).ok();
        assert_eq!(stored.and_then(|s| s.first().map(|c| c.detail.clone())).as_deref(), Some("line 1\nline 2"));
        let none = check_nc_checks(&[check("a", true, None)]).ok();
        assert_eq!(none.and_then(|s| s.first().map(|c| c.detail.clone())).as_deref(), Some(""));
    }

    #[test]
    fn a_floor_edit_origin_is_checked_and_trimmed() {
        let mut input = NcFloorEditIn {
            id: Uuid::nil(),
            sha256_before: "a".repeat(64),
            sha256_after: "b".repeat(64),
            size_after: 1,
            lines: None,
            lines_added: None,
            lines_removed: None,
            note: String::new(),
            noticed_at: Utc::now().timestamp(),
            workstation: Some(" PC-3 ".into()),
            os_user: Some("shop".into()),
            file_name: Some(" bracket.nc ".into()),
            file_modified_at: None,
        };
        let origin = check_nc_floor_edit_origin(&input).ok();
        assert_eq!(
            origin.as_ref().map(|(ws, user, file)| (ws.as_str(), user.as_str(), file.as_str())),
            Some(("PC-3", "shop", "bracket.nc"))
        );
        input.workstation = Some("PC\u{7}3".into());
        assert!(matches!(check_nc_floor_edit_origin(&input), Err(PdmError::Validation(_))));
        input.workstation = Some("x".repeat(201));
        assert!(matches!(check_nc_floor_edit_origin(&input), Err(PdmError::Validation(_))));
        input.workstation = None;
        input.os_user = Some("a\nb".into());
        assert!(matches!(check_nc_floor_edit_origin(&input), Err(PdmError::Validation(_))));
        input.os_user = None;
        input.file_name = Some("dir/bracket.nc".into());
        assert!(matches!(check_nc_floor_edit_origin(&input), Err(PdmError::Validation(_))));
        input.file_name = Some("x".repeat(256));
        assert!(matches!(check_nc_floor_edit_origin(&input), Err(PdmError::Validation(_))));
        input.file_name = None;
        assert_eq!(check_nc_floor_edit_origin(&input).ok().map(|t| t.2).as_deref(), Some(""));
    }
}

/// The longest release or withdrawal note, in characters.
pub const NC_RELEASE_NOTE_MAX_CHARS: usize = 2000;

/// One event in the release log of an NC program: a release or a withdrawal.
/// `by_name` is the user's display name, or NULL when the user no longer exists.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct NcProgramRelease {
    pub id: i64,
    pub nc_program_id: Uuid,
    pub action: String,
    pub note: String,
    pub by_user: Option<Uuid>,
    pub by_name: Option<String>,
    pub at: DateTime<Utc>,
}

/// Trim a release or withdrawal note and check it. The note holds at most
/// `NC_RELEASE_NOTE_MAX_CHARS` characters and no control characters except line breaks.
pub fn clean_nc_release_note(note: &str) -> Result<String, PdmError> {
    let trimmed = note.trim();
    if trimmed.chars().count() > NC_RELEASE_NOTE_MAX_CHARS {
        return Err(PdmError::Validation(format!(
            "the note may hold at most {NC_RELEASE_NOTE_MAX_CHARS} characters"
        )));
    }
    if trimmed.chars().any(|c| c.is_control() && c != '\n' && c != '\r') {
        return Err(PdmError::Validation(
            "the note may not hold control characters except line breaks".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Lock one NC program of the organization for the rest of the transaction.
async fn lock_nc_program(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org_id: Uuid,
    id: Uuid,
) -> Result<NcProgram, PdmError> {
    sqlx::query_as::<_, NcProgram>(
        "SELECT * FROM nc_programs WHERE org_id = $1 AND id = $2 FOR UPDATE",
    )
    .bind(org_id)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(PdmError::Db)?
    .ok_or_else(|| PdmError::NotFound(format!("NC program {id}")))
}

/// Release an NC program. An outdated program, one with warnings or one with a failed check needs
/// `acknowledge`. The release and its log row are one transaction.
pub async fn release_nc_program(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    by_user: Uuid,
    note: &str,
    acknowledge: bool,
) -> Result<NcProgram, PdmError> {
    let note = clean_nc_release_note(note)?;
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let current = lock_nc_program(&mut tx, org_id, id).await?;
    if current.released {
        return Err(PdmError::conflict_because(
            "already_released",
            "this program is released already",
        ));
    }
    let failed = current.failed_checks.max(0);
    if (current.outdated || !current.warnings.is_empty() || failed > 0) && !acknowledge {
        let mut causes = Vec::new();
        if current.outdated {
            causes.push("the source or an input has a newer version".to_string());
        }
        let warnings = current.warnings.len();
        if warnings > 0 {
            let noun = if warnings == 1 { "warning" } else { "warnings" };
            causes.push(format!("the program has {warnings} {noun}"));
        }
        if failed > 0 {
            let noun = if failed == 1 { "check" } else { "checks" };
            causes.push(format!("the program has {failed} failed {noun}"));
        }
        return Err(PdmError::conflict_because(
            "needs_acknowledge",
            format!("{}. Send acknowledge to release it anyway", causes.join(", and ")),
        ));
    }
    let program = sqlx::query_as::<_, NcProgram>(
        "UPDATE nc_programs SET released = TRUE, released_at = now()
         WHERE org_id = $1 AND id = $2 RETURNING *",
    )
    .bind(org_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    sqlx::query(
        "INSERT INTO nc_program_releases (org_id, nc_program_id, action, note, by_user)
         VALUES ($1, $2, 'released', $3, $4)",
    )
    .bind(org_id)
    .bind(id)
    .bind(&note)
    .bind(by_user)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(program)
}

/// Withdraw a released NC program. `released_at` keeps the time of the last release.
pub async fn withdraw_nc_program(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    by_user: Uuid,
    note: &str,
) -> Result<NcProgram, PdmError> {
    let note = clean_nc_release_note(note)?;
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let current = lock_nc_program(&mut tx, org_id, id).await?;
    if !current.released {
        return Err(PdmError::conflict_because("not_released", "this program is not released"));
    }
    let program = sqlx::query_as::<_, NcProgram>(
        "UPDATE nc_programs SET released = FALSE WHERE org_id = $1 AND id = $2 RETURNING *",
    )
    .bind(org_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    sqlx::query(
        "INSERT INTO nc_program_releases (org_id, nc_program_id, action, note, by_user)
         VALUES ($1, $2, 'withdrawn', $3, $4)",
    )
    .bind(org_id)
    .bind(id)
    .bind(&note)
    .bind(by_user)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(program)
}

/// The release log of one NC program, oldest first. NotFound when the program is not in the
/// organization.
pub async fn list_nc_program_releases(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Vec<NcProgramRelease>, PdmError> {
    let exists: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM nc_programs WHERE org_id = $1 AND id = $2")
            .bind(org_id)
            .bind(id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    if exists.is_none() {
        return Err(PdmError::NotFound(format!("NC program {id}")));
    }
    sqlx::query_as::<_, NcProgramRelease>(
        "SELECT r.id, r.nc_program_id, r.action, r.note, r.by_user, u.display_name AS by_name, r.at
         FROM nc_program_releases r
         LEFT JOIN users u ON u.id = r.by_user AND u.org_id = r.org_id
         WHERE r.org_id = $1 AND r.nc_program_id = $2
         ORDER BY r.id",
    )
    .bind(org_id)
    .bind(id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Mark this item's NC programs that are **not** based on `new_version_id` as potentially
/// outdated — the source design just changed. The programs that pin an older version of this
/// item as an input are marked too. Best-effort (returns the number flagged).
pub async fn flag_outdated_nc_programs(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    new_version_id: Uuid,
) -> Result<u64, PdmError> {
    // A program is outdated when its source or one of its inputs pins an older version.
    let res = sqlx::query(
        "UPDATE nc_programs p SET outdated = TRUE WHERE p.org_id = $1 AND (
           (p.item_id = $2 AND (p.file_version_id IS NULL OR p.file_version_id <> $3))
           OR p.id IN (SELECT i.nc_program_id FROM nc_program_inputs i
                        WHERE i.item_id = $2 AND i.file_version_id <> $3))",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(new_version_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(res.rows_affected())
}

pub async fn list_production_jobs(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<ProductionJob>, PdmError> {
    sqlx::query_as::<_, ProductionJob>(
        "SELECT * FROM production_jobs WHERE org_id = $1 ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn create_production_job(
    pool: &PgPool,
    org_id: Uuid,
    nc_program_id: Uuid,
    machine_id: Option<Uuid>,
    operator: Option<&str>,
) -> Result<ProductionJob, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let mut refs = vec![OrgRef::NcProgram(nc_program_id)];
    refs.extend(machine_id.map(OrgRef::Machine));
    require_org_refs(&mut conn, org_id, &refs).await?;
    sqlx::query_as::<_, ProductionJob>(
        "INSERT INTO production_jobs (org_id, nc_program_id, machine_id, operator) VALUES ($1,$2,$3,$4) RETURNING *",
    )
    .bind(org_id)
    .bind(nc_program_id)
    .bind(machine_id)
    .bind(operator)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

pub async fn set_production_job_status(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    status: &str,
) -> Result<ProductionJob, PdmError> {
    sqlx::query_as::<_, ProductionJob>(
        "UPDATE production_jobs SET status = $3,
               completed_at = CASE WHEN $3 = 'done' THEN now() ELSE completed_at END
         WHERE org_id = $1 AND id = $2 RETURNING *",
    )
    .bind(org_id)
    .bind(id)
    .bind(status)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_inspections(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<InspectionRecord>, PdmError> {
    sqlx::query_as::<_, InspectionRecord>(
        "SELECT * FROM inspection_records WHERE org_id = $1 ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn create_inspection(
    pool: &PgPool,
    org_id: Uuid,
    production_job_id: Option<Uuid>,
    item_id: Option<Uuid>,
    passed: Option<bool>,
    notes: Option<&str>,
    measured: Option<&serde_json::Value>,
) -> Result<InspectionRecord, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let refs: Vec<OrgRef> = production_job_id
        .map(OrgRef::ProductionJob)
        .into_iter()
        .chain(item_id.map(OrgRef::Item))
        .collect();
    require_org_refs(&mut conn, org_id, &refs).await?;
    sqlx::query_as::<_, InspectionRecord>(
        "INSERT INTO inspection_records (org_id, production_job_id, item_id, passed, notes, measured)
         VALUES ($1,$2,$3,$4,$5,$6) RETURNING *",
    )
    .bind(org_id)
    .bind(production_job_id)
    .bind(item_id)
    .bind(passed)
    .bind(notes)
    .bind(measured)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

// ── 3D printing + sheet metal (MFG/CAM remaining domains) ───────────────

pub async fn list_print_jobs(pool: &PgPool, org_id: Uuid) -> Result<Vec<PrintJob>, PdmError> {
    sqlx::query_as::<_, PrintJob>(
        "SELECT * FROM print_jobs WHERE org_id = $1 ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_print_job(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    file_version_id: Option<Uuid>,
    printer_id: Option<Uuid>,
    material: Option<&str>,
    slicer_profile: Option<&str>,
    orientation: Option<&str>,
    supports: bool,
    layer_height_mm: Option<f64>,
    estimated_minutes: Option<i32>,
    machine_file_sha: Option<&str>,
) -> Result<PrintJob, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let mut refs = vec![OrgRef::Item(item_id)];
    refs.extend(file_version_id.map(|version_id| OrgRef::ItemVersion {
        item_id,
        version_id,
    }));
    refs.extend(printer_id.map(OrgRef::Machine));
    require_org_refs(&mut conn, org_id, &refs).await?;
    sqlx::query_as::<_, PrintJob>(
        "INSERT INTO print_jobs (org_id, item_id, file_version_id, printer_id, material, slicer_profile,
                                 orientation, supports, layer_height_mm, estimated_minutes, machine_file_sha)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) RETURNING *",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(file_version_id)
    .bind(printer_id)
    .bind(material)
    .bind(slicer_profile)
    .bind(orientation)
    .bind(supports)
    .bind(layer_height_mm)
    .bind(estimated_minutes)
    .bind(machine_file_sha)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

pub async fn set_print_job_status(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    status: &str,
) -> Result<PrintJob, PdmError> {
    sqlx::query_as::<_, PrintJob>(
        "UPDATE print_jobs SET status = $3 WHERE org_id = $1 AND id = $2 RETURNING *",
    )
    .bind(org_id)
    .bind(id)
    .bind(status)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_sheet_metal(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Vec<SheetMetalSpec>, PdmError> {
    sqlx::query_as::<_, SheetMetalSpec>(
        "SELECT * FROM sheet_metal_specs WHERE org_id = $1 ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_sheet_metal(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    file_version_id: Option<Uuid>,
    material: Option<&str>,
    thickness_mm: Option<f64>,
    bend_radius_mm: Option<f64>,
    k_factor: Option<f64>,
    bend_table: Option<&serde_json::Value>,
    flat_pattern_sha: Option<&str>,
    cutting_operation: Option<&str>,
    forming_operation: Option<&str>,
) -> Result<SheetMetalSpec, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    let mut refs = vec![OrgRef::Item(item_id)];
    refs.extend(file_version_id.map(|version_id| OrgRef::ItemVersion {
        item_id,
        version_id,
    }));
    require_org_refs(&mut conn, org_id, &refs).await?;
    sqlx::query_as::<_, SheetMetalSpec>(
        "INSERT INTO sheet_metal_specs (org_id, item_id, file_version_id, material, thickness_mm, bend_radius_mm,
                                        k_factor, bend_table, flat_pattern_sha, cutting_operation, forming_operation)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) RETURNING *",
    )
    .bind(org_id)
    .bind(item_id)
    .bind(file_version_id)
    .bind(material)
    .bind(thickness_mm)
    .bind(bend_radius_mm)
    .bind(k_factor)
    .bind(bend_table)
    .bind(flat_pattern_sha)
    .bind(cutting_operation)
    .bind(forming_operation)
    .fetch_one(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

/// Auto-flag an item as a sheet-metal part after analysis found sheet-metal
/// features in its design. Creates an empty spec row only when the item has
/// none yet, so it never overwrites a spec an engineer has filled in.
/// Returns `true` when a spec was created.
pub async fn auto_flag_sheet_metal(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<bool, PdmError> {
    if get_item_sheet_metal(pool, org_id, item_id).await?.is_some() {
        return Ok(false);
    }
    create_sheet_metal(
        pool, org_id, item_id, None, None, None, None, None, None, None, None, None,
    )
    .await?;
    Ok(true)
}

/// The item's most recent sheet-metal spec, if it has one.
pub async fn get_item_sheet_metal(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Option<SheetMetalSpec>, PdmError> {
    sqlx::query_as::<_, SheetMetalSpec>(
        "SELECT * FROM sheet_metal_specs
         WHERE org_id = $1 AND item_id = $2
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(org_id)
    .bind(item_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Set (or create) the item's sheet-metal spec. Updates the most recent
/// existing row when one is present; otherwise inserts a new row.
pub async fn upsert_item_sheet_metal(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    material: Option<&str>,
    thickness_mm: Option<f64>,
    bend_radius_mm: Option<f64>,
    k_factor: Option<f64>,
) -> Result<SheetMetalSpec, PdmError> {
    match get_item_sheet_metal(pool, org_id, item_id).await? {
        Some(s) => sqlx::query_as::<_, SheetMetalSpec>(
            "UPDATE sheet_metal_specs
                 SET material = $3, thickness_mm = $4, bend_radius_mm = $5, k_factor = $6,
                     updated_at = now()
                 WHERE id = $1 RETURNING *",
        )
        .bind(s.id)
        .bind(org_id)
        .bind(material)
        .bind(thickness_mm)
        .bind(bend_radius_mm)
        .bind(k_factor)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db),
        None => sqlx::query_as::<_, SheetMetalSpec>(
            "INSERT INTO sheet_metal_specs
                    (org_id, item_id, material, thickness_mm, bend_radius_mm, k_factor)
                 VALUES ($1, $2, $3, $4, $5, $6) RETURNING *",
        )
        .bind(org_id)
        .bind(item_id)
        .bind(material)
        .bind(thickness_mm)
        .bind(bend_radius_mm)
        .bind(k_factor)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db),
    }
}

/// Fill in the item's sheet-metal spec from a source that read the model
/// (a recognized flat pattern's thickness, an Onshape part's material):
/// only fields the spec does not already carry are set, so a value a person
/// entered is never overwritten. Creates the spec row when the item has
/// none and a value is given.
pub async fn fill_sheet_metal_spec_missing(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    material: Option<&str>,
    thickness_mm: Option<f64>,
) -> Result<(), PdmError> {
    let material = material.filter(|m| !m.trim().is_empty());
    let thickness_mm = thickness_mm.filter(|t| t.is_finite() && *t > 0.0);
    if material.is_none() && thickness_mm.is_none() {
        return Ok(());
    }
    match get_item_sheet_metal(pool, org_id, item_id).await? {
        Some(spec) => {
            let can_fill_material = material.is_some()
                && (spec.material.is_none()
                    || spec.material.as_deref().is_some_and(|m| m.trim().is_empty()));
            let can_fill_thickness = thickness_mm.is_some() && spec.thickness_mm.is_none();
            if !can_fill_material && !can_fill_thickness {
                return Ok(());
            }
            // Fill only the missing fields, in one conditional update.
            sqlx::query(
                "UPDATE sheet_metal_specs
                  SET material = CASE WHEN material IS NULL OR material = '' THEN $3 ELSE material END,
                      thickness_mm = CASE WHEN thickness_mm IS NULL THEN $4 ELSE thickness_mm END,
                      updated_at = now()
                  WHERE id = $1 AND org_id = $2",
            )
            .bind(spec.id)
            .bind(org_id)
            .bind(material)
            .bind(thickness_mm)
            .execute(pool)
            .await
            .map_err(PdmError::Db)?;
            Ok(())
        }
        None => {
            // No spec row yet: create one carrying only the sourced values.
            sqlx::query(
                "INSERT INTO sheet_metal_specs (org_id, item_id, material, thickness_mm)
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(org_id)
            .bind(item_id)
            .bind(material)
            .bind(thickness_mm)
            .execute(pool)
            .await
            .map_err(PdmError::Db)?;
            Ok(())
        }
    }
}

/// Record a flat-pattern DXF (content-addressed sha) on the item's
/// sheet-metal spec, creating the spec row when missing.
pub async fn set_item_flat_pattern(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    flat_pattern_sha: &str,
) -> Result<SheetMetalSpec, PdmError> {
    match get_item_sheet_metal(pool, org_id, item_id).await? {
        Some(s) => sqlx::query_as::<_, SheetMetalSpec>(
            "UPDATE sheet_metal_specs SET flat_pattern_sha = $3, updated_at = now()
                 WHERE id = $1 RETURNING *",
        )
        .bind(s.id)
        .bind(org_id)
        .bind(flat_pattern_sha)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db),
        None => sqlx::query_as::<_, SheetMetalSpec>(
            "INSERT INTO sheet_metal_specs (org_id, item_id, flat_pattern_sha)
                 VALUES ($1, $2, $3) RETURNING *",
        )
        .bind(org_id)
        .bind(item_id)
        .bind(flat_pattern_sha)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db),
    }
}

/// Clear the flat pattern from the item's sheet-metal spec.
pub async fn clear_item_flat_pattern(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Option<SheetMetalSpec>, PdmError> {
    match get_item_sheet_metal(pool, org_id, item_id).await? {
        Some(s) => {
            let updated = sqlx::query_as::<_, SheetMetalSpec>(
                "UPDATE sheet_metal_specs SET flat_pattern_sha = NULL, updated_at = now()
                 WHERE id = $1 RETURNING *",
            )
            .bind(s.id)
            .bind(org_id)
            .fetch_one(pool)
            .await
            .map_err(PdmError::Db)?;
            Ok(Some(updated))
        }
        None => Ok(None),
    }
}

/// Resolve several items' flat patterns at once: for each item in order,
/// its part number, production revision label (preliminary releases are left out), and the
/// flat-pattern blob (if present).
#[derive(Debug, sqlx::FromRow)]
pub struct FlatPatternEntry {
    pub item_id: Uuid,
    pub part_number: String,
    pub revision: Option<String>,
    pub flat_pattern_sha: Option<String>,
    pub flat_pattern_size: Option<i64>,
}

pub async fn list_flat_patterns(
    pool: &PgPool,
    org_id: Uuid,
    item_ids: &[Uuid],
) -> Result<Vec<FlatPatternEntry>, PdmError> {
    if item_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders: Vec<String> = item_ids
        .iter()
        .enumerate()
        .map(|(i, _)| format!("${}", i + 1))
        .collect();
    let org_param = item_ids.len() + 1;
    let spec_sha_sql = format!(
        "(SELECT sm.flat_pattern_sha FROM sheet_metal_specs sm
          WHERE sm.item_id = i.id AND sm.org_id = ${org_param}
          ORDER BY sm.created_at DESC LIMIT 1)"
    );
    let sql = format!(
        "SELECT i.id AS item_id, i.part_number,
                (SELECT fr.label FROM file_revisions fr WHERE fr.item_id = i.id AND fr.kind = 'production'
                 ORDER BY fr.released_at DESC, length(fr.label) DESC, fr.label DESC LIMIT 1) AS revision,
                {spec_sha_sql} AS flat_pattern_sha,
                (SELECT fb.size_bytes FROM file_blobs fb
                 WHERE fb.org_id = ${org_param} AND fb.sha256 = {spec_sha_sql}) AS flat_pattern_size
         FROM items i
         WHERE i.org_id = ${org_param} AND i.id IN ({placeholders})",
        placeholders = placeholders.join(", ")
    );
    let mut q = sqlx::query_as::<_, FlatPatternEntry>(&sql);
    for id in item_ids {
        q = q.bind(*id);
    }
    q = q.bind(org_id).bind(org_id);
    q.fetch_all(pool).await.map_err(PdmError::Db)
}

// ── Laser nesting (Sparrow integration) ─────────────────────────────────

/// Inputs for creating a nesting run (the settings snapshot).
#[derive(Debug, Clone)]
pub struct LaserNestParams {
    pub name: String,
    pub project_id: Option<Uuid>,
    pub machine_id: Option<Uuid>,
    pub material: Option<String>,
    pub thickness_mm: Option<f64>,
    pub stock_width_mm: f64,
    pub stock_height_mm: f64,
    pub edge_margin_mm: f64,
    pub part_gap_mm: f64,
    pub spacing_x_mm: f64,
    pub spacing_y_mm: f64,
    pub grain_direction: String,
    pub nesting_corner: String,
    pub origin_x_mm: f64,
    pub origin_y_mm: f64,
    pub sheet_sheet_distance_mm: f64,
    pub guillotine: bool,
    pub add_part_labels: bool,
    pub fill_direction: String,
    pub auto_sheet_origins: bool,
    pub fill_all_sheets: bool,
    pub optimized_pairs: bool,
    pub nest_in_cutouts: bool,
    pub sheet_defs: Vec<pdm_core::SheetDef>,
    pub chord_tol_mm: f64,
    pub join_tol_mm: f64,
    pub default_part_unit: String,
    pub allowed_rotations: Vec<f64>,
    pub time_budget_sec: i32,
    pub attempt_limit_sec: i32,
    pub max_sheets: i32,
    pub seed: Option<i64>,
    pub solver_version: Option<String>,
    pub engine_build: Option<String>,
    pub created_by: Option<Uuid>,
    pub parent_nest_id: Option<Uuid>,
}

/// A source part for a nesting run (exact version + flat-pattern snapshot).
#[derive(Debug, Clone)]
pub struct LaserNestPartInput {
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub artifact_id: Option<Uuid>,
    pub dxf_sha: String,
    pub dxf_size: i64,
    pub part_number: String,
    pub revision_label: Option<String>,
    pub quantity: i32,
    pub layer_cut: String,
    pub layers_mark: Vec<String>,
    pub layer_roles: Option<Vec<pdm_core::NestLayerRole>>,
    pub unit: String,
    pub mirror: bool,
    pub allow_mirror: bool,
    pub part_grain: String,
    pub ordinal: i32,
    pub step_angle: f64,
    pub priority: i32,
    pub label: String,
    pub use_bounding_box: bool,
    pub common_edge: bool,
    pub min_qty: i32,
    pub filler_qty: i32,
    /// Not demand: `quantity` is the most copies placed in leftover space.
    pub filler: bool,
}

/// Create a nesting run: the nest row, its part snapshots, and the queued
/// `laser.nest` job — atomically. Returns the nest and the job.
pub async fn create_laser_nest_run(
    pool: &PgPool,
    org_id: Uuid,
    params: &LaserNestParams,
    parts: &[LaserNestPartInput],
) -> Result<(pdm_core::LaserNest, pdm_core::Job), PdmError> {
    if parts.is_empty() {
        return Err(PdmError::Validation(
            "a nest needs at least one part".into(),
        ));
    }
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let refs: Vec<OrgRef> = params
        .project_id
        .map(OrgRef::Project)
        .into_iter()
        .chain(params.machine_id.map(OrgRef::Machine))
        .collect();
    require_org_refs(&mut tx, org_id, &refs).await?;

    let nest: pdm_core::LaserNest = sqlx::query_as(
        r#"INSERT INTO laser_nests (
              org_id, project_id, name, machine_id, material, thickness_mm,
              stock_width_mm, stock_height_mm, edge_margin_mm, part_gap_mm,
              spacing_x_mm, spacing_y_mm, grain_direction,
              nesting_corner, origin_x_mm, origin_y_mm, sheet_sheet_distance_mm,
              guillotine, add_part_labels, fill_direction, auto_sheet_origins,
              fill_all_sheets, optimized_pairs, nest_in_cutouts, sheet_defs,
              chord_tol_mm, join_tol_mm, default_part_unit, allowed_rotations,
              time_budget_sec, attempt_limit_sec, max_sheets, seed,
              solver_version, engine_build, created_by, parent_nest_id)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,
                   $18,$19,$20,$21,$22,$23,$24,$25,$26,$27,$28,$29,$30,$31,$32,$33,$34,$35,$36,$37)
           RETURNING *"#,
    )
    .bind(org_id)
    .bind(params.project_id)
    .bind(&params.name)
    .bind(params.machine_id)
    .bind(&params.material)
    .bind(params.thickness_mm)
    .bind(params.stock_width_mm)
    .bind(params.stock_height_mm)
    .bind(params.edge_margin_mm)
    .bind(params.part_gap_mm)
    .bind(params.spacing_x_mm)
    .bind(params.spacing_y_mm)
    .bind(&params.grain_direction)
    .bind(&params.nesting_corner)
    .bind(params.origin_x_mm)
    .bind(params.origin_y_mm)
    .bind(params.sheet_sheet_distance_mm)
    .bind(params.guillotine)
    .bind(params.add_part_labels)
    .bind(&params.fill_direction)
    .bind(params.auto_sheet_origins)
    .bind(params.fill_all_sheets)
    .bind(params.optimized_pairs)
    .bind(params.nest_in_cutouts)
    .bind(serde_json::json!(params.sheet_defs))
    .bind(params.chord_tol_mm)
    .bind(params.join_tol_mm)
    .bind(&params.default_part_unit)
    .bind(serde_json::json!(params.allowed_rotations))
    .bind(params.time_budget_sec)
    .bind(params.attempt_limit_sec)
    .bind(params.max_sheets)
    .bind(params.seed)
    .bind(&params.solver_version)
    .bind(&params.engine_build)
    .bind(params.created_by)
    .bind(params.parent_nest_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;

    for p in parts {
        sqlx::query(
            r#"INSERT INTO laser_nest_parts (
                 nest_id, org_id, item_id, file_version_id, artifact_id,
                 dxf_sha, dxf_size, part_number, revision_label, quantity,
                 layer_cut, layers_mark, layer_roles, unit, mirror, allow_mirror,
                 part_grain, ordinal,
                 step_angle, priority, label, use_bounding_box, common_edge, min_qty, filler_qty,
                 filler)
              VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,
                      $18,$19,$20,$21,$22,$23,$24,$25,$26)"#,
        )
        .bind(nest.id)
        .bind(org_id)
        .bind(p.item_id)
        .bind(p.file_version_id)
        .bind(p.artifact_id)
        .bind(&p.dxf_sha)
        .bind(p.dxf_size)
        .bind(&p.part_number)
        .bind(&p.revision_label)
        .bind(p.quantity)
        .bind(&p.layer_cut)
        .bind(serde_json::json!(p.layers_mark))
        .bind(p.layer_roles.as_ref().map(|r| serde_json::json!(r)))
        .bind(&p.unit)
        .bind(p.mirror)
        .bind(p.allow_mirror)
        .bind(&p.part_grain)
        .bind(p.ordinal)
        .bind(p.step_angle)
        .bind(p.priority)
        .bind(&p.label)
        .bind(p.use_bounding_box)
        .bind(p.common_edge)
        .bind(p.min_qty)
        .bind(p.filler_qty)
        .bind(p.filler)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    }

    let payload = serde_json::json!({ "nest_id": nest.id });
    let job: pdm_core::Job = sqlx::query_as(&format!(
        "INSERT INTO jobs (org_id, kind, payload) VALUES ($1, 'laser.nest', $2)
         RETURNING {JOB_COLS}"
    ))
    .bind(org_id)
    .bind(&payload)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;

    sqlx::query("UPDATE laser_nests SET job_id = $2 WHERE id = $1")
        .bind(nest.id)
        .bind(job.id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;

    tx.commit().await.map_err(PdmError::Db)?;
    let mut nest = nest;
    nest.job_id = Some(job.id);
    Ok((nest, job))
}

pub async fn get_laser_nest(
    pool: &PgPool,
    id: Uuid,
    org_id: Uuid,
) -> Result<Option<pdm_core::LaserNest>, PdmError> {
    sqlx::query_as::<_, pdm_core::LaserNest>(
        "SELECT * FROM laser_nests WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_laser_nests(
    pool: &PgPool,
    org_id: Uuid,
    project_id: Option<Uuid>,
    limit: i32,
) -> Result<Vec<pdm_core::LaserNest>, PdmError> {
    let sql = format!(
        "SELECT * FROM laser_nests WHERE org_id = $1 {} ORDER BY created_at DESC LIMIT ${}",
        if project_id.is_some() {
            "AND project_id = $2"
        } else {
            ""
        },
        if project_id.is_some() { 3 } else { 2 }
    );
    let mut q = sqlx::query_as::<_, pdm_core::LaserNest>(&sql).bind(org_id);
    if let Some(p) = project_id {
        q = q.bind(p);
    }
    q = q.bind(limit);
    q.fetch_all(pool).await.map_err(PdmError::Db)
}

/// Transition a nest's status. `completed` sets completed_at. Idempotent-safe:
/// a terminal nest (completed/cancelled) is not overwritten by running/queued.
/// Record the hash of a finished run's manifest blob (`pdm.laserNestManifest`).
pub async fn set_laser_nest_manifest(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    manifest_sha: &str,
) -> Result<(), PdmError> {
    sqlx::query("UPDATE laser_nests SET manifest_sha = $3 WHERE org_id = $1 AND id = $2")
        .bind(org_id)
        .bind(id)
        .bind(manifest_sha)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

pub async fn set_laser_nest_status(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    status: &str,
    error: Option<&str>,
) -> Result<Option<pdm_core::LaserNest>, PdmError> {
    let terminal = matches!(status, "completed" | "failed" | "cancelled");
    // Never overwrite a user-cancelled nest; a terminal target may settle a
    // queued/running/failed nest, a non-terminal one may only advance it.
    sqlx::query_as::<_, pdm_core::LaserNest>(
        r#"UPDATE laser_nests SET
             status = $3,
             error = CASE WHEN $4::text IS NOT NULL THEN $4 ELSE error END,
             completed_at = CASE WHEN $3 IN ('completed','failed') THEN now() ELSE completed_at END
          WHERE org_id = $1 AND id = $2
            AND status <> 'cancelled'
            AND ($5 OR status NOT IN ('completed','failed'))
          RETURNING *"#,
    )
    .bind(org_id)
    .bind(id)
    .bind(status)
    .bind(error)
    .bind(terminal)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Mark nests that reference a given CAD version as stale (a newer revision or
/// a replaced flat pattern invalidates the result, but does not rewrite it).
pub async fn mark_laser_nests_stale_for_version(
    pool: &PgPool,
    org_id: Uuid,
    version_id: Uuid,
    reason: &str,
) -> Result<u64, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    stale_nests_for_version(&mut conn, org_id, version_id, reason).await
}

async fn stale_nests_for_version(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    version_id: Uuid,
    reason: &str,
) -> Result<u64, PdmError> {
    let res = sqlx::query(
        r#"UPDATE laser_nests SET stale = TRUE, stale_reason = $3
          WHERE org_id = $1 AND status NOT IN ('cancelled')
            AND id IN (
               SELECT nest_id FROM laser_nest_parts
               WHERE org_id = $1 AND file_version_id = $2
            )"#,
    )
    .bind(org_id)
    .bind(version_id)
    .bind(reason)
    .execute(conn)
    .await
    .map_err(PdmError::Db)?;
    Ok(res.rows_affected())
}

pub async fn list_laser_nest_parts(
    pool: &PgPool,
    nest_id: Uuid,
    org_id: Uuid,
) -> Result<Vec<pdm_core::LaserNestPart>, PdmError> {
    sqlx::query_as::<_, pdm_core::LaserNestPart>(
        "SELECT * FROM laser_nest_parts WHERE nest_id = $1 AND org_id = $2
         ORDER BY ordinal, item_id",
    )
    .bind(nest_id)
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The texts SolidCraft wrote when it rebuilt the design of each flat pattern, keyed by
/// (item, source version, DXF sha). A key matches only the newest generated flat-pattern output
/// with the same item, source version and sha, so a later flat pattern of the same bytes is read
/// on its own. A hand-attached DXF has no texts of SolidCraft, so it is not read. Only keys whose
/// output has SolidCraft's texts are in the map.
pub async fn flat_pattern_rebuilt_texts(
    pool: &PgPool,
    org_id: Uuid,
    keys: &[(Uuid, Uuid, String)],
) -> Result<std::collections::HashMap<(Uuid, Uuid, String), (Vec<String>, Vec<String>)>, PdmError>
{
    use sqlx::Row;
    let mut out = std::collections::HashMap::new();
    if keys.is_empty() {
        return Ok(out);
    }
    let item_ids: Vec<Uuid> = keys.iter().map(|k| k.0).collect();
    let version_ids: Vec<Uuid> = keys.iter().map(|k| k.1).collect();
    let shas: Vec<String> = keys.iter().map(|k| k.2.clone()).collect();
    let rows = sqlx::query(
        "SELECT k.item_id, k.version_id, k.sha, o.inputs
         FROM unnest($2::uuid[], $3::uuid[], $4::text[]) AS k(item_id, version_id, sha)
         CROSS JOIN LATERAL (
             SELECT inputs FROM item_outputs o
             WHERE o.org_id = $1 AND o.kind = 'flat_pattern_dxf' AND o.origin = 'generated'
               AND o.item_id = k.item_id AND o.source_version_id = k.version_id AND o.sha256 = k.sha
             ORDER BY o.created_at DESC, o.id DESC LIMIT 1) o",
    )
    .bind(org_id)
    .bind(item_ids)
    .bind(version_ids)
    .bind(shas)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    for row in rows {
        let item_id: Uuid = row.try_get("item_id").map_err(PdmError::Db)?;
        let version_id: Uuid = row.try_get("version_id").map_err(PdmError::Db)?;
        let sha: String = row.try_get("sha").map_err(PdmError::Db)?;
        let inputs: serde_json::Value = row.try_get("inputs").map_err(PdmError::Db)?;
        let (all, bodies) = pdm_core::rebuilt_texts(&inputs);
        if all.is_empty() {
            continue;
        }
        out.insert((item_id, version_id, sha), (all, bodies));
    }
    Ok(out)
}

/// The nest parts whose flat pattern SolidCraft rebuilt with another body shape, by nest id.
/// A part counts only when the newest generated flat-pattern output of its item, source version
/// and DXF sha has a changed body. One entry per (item, version) in a nest, in part order.
pub async fn laser_nest_rebuilt_parts(
    pool: &PgPool,
    org_id: Uuid,
    nest_ids: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, Vec<pdm_core::RebuiltNestPart>>, PdmError> {
    use sqlx::Row;
    let mut out: std::collections::HashMap<Uuid, Vec<pdm_core::RebuiltNestPart>> =
        std::collections::HashMap::new();
    if nest_ids.is_empty() {
        return Ok(out);
    }
    let rows = sqlx::query(
        "SELECT p.nest_id, p.item_id, p.file_version_id, p.part_number, o.inputs
         FROM laser_nest_parts p
         CROSS JOIN LATERAL (
             SELECT inputs FROM item_outputs o
             WHERE o.org_id = p.org_id AND o.kind = 'flat_pattern_dxf' AND o.origin = 'generated'
               AND o.item_id = p.item_id AND o.source_version_id = p.file_version_id
               AND o.sha256 = p.dxf_sha
             ORDER BY o.created_at DESC, o.id DESC LIMIT 1) o
         WHERE p.org_id = $1 AND p.nest_id = ANY($2)
           AND jsonb_typeof(o.inputs->'rebuilt_bodies') = 'array'
           AND jsonb_array_length(o.inputs->'rebuilt_bodies') > 0
         ORDER BY p.nest_id, p.ordinal, p.item_id",
    )
    .bind(org_id)
    .bind(nest_ids.to_vec())
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    for row in rows {
        let nest_id: Uuid = row.try_get("nest_id").map_err(PdmError::Db)?;
        let item_id: Uuid = row.try_get("item_id").map_err(PdmError::Db)?;
        let file_version_id: Uuid = row.try_get("file_version_id").map_err(PdmError::Db)?;
        let part_number: String = row.try_get("part_number").map_err(PdmError::Db)?;
        let inputs: serde_json::Value = row.try_get("inputs").map_err(PdmError::Db)?;
        let (all, bodies) = pdm_core::rebuilt_texts(&inputs);
        if bodies.is_empty() {
            continue;
        }
        let parts = out.entry(nest_id).or_default();
        if parts
            .iter()
            .any(|p| p.item_id == item_id && p.file_version_id == file_version_id)
        {
            continue;
        }
        parts.push(pdm_core::RebuiltNestPart {
            item_id,
            file_version_id,
            part_number,
            rebuilt_differently: all,
            rebuilt_bodies: bodies,
        });
    }
    Ok(out)
}

pub async fn list_laser_nest_sheets(
    pool: &PgPool,
    nest_id: Uuid,
    org_id: Uuid,
) -> Result<Vec<pdm_core::LaserNestSheet>, PdmError> {
    sqlx::query_as::<_, pdm_core::LaserNestSheet>(
        "SELECT * FROM laser_nest_sheets WHERE nest_id = $1 AND org_id = $2 ORDER BY sheet_index",
    )
    .bind(nest_id)
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_laser_nest_sheet(
    pool: &PgPool,
    nest_id: Uuid,
    org_id: Uuid,
    sheet_index: i32,
) -> Result<Option<pdm_core::LaserNestSheet>, PdmError> {
    sqlx::query_as::<_, pdm_core::LaserNestSheet>(
        "SELECT * FROM laser_nest_sheets WHERE nest_id = $1 AND org_id = $2 AND sheet_index = $3",
    )
    .bind(nest_id)
    .bind(org_id)
    .bind(sheet_index)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_laser_nest_placements(
    pool: &PgPool,
    nest_id: Uuid,
    org_id: Uuid,
) -> Result<Vec<pdm_core::LaserNestPlacement>, PdmError> {
    sqlx::query_as::<_, pdm_core::LaserNestPlacement>(
        r#"SELECT pl.* FROM laser_nest_placements pl
           JOIN laser_nest_sheets sh ON sh.id = pl.sheet_id
           WHERE pl.nest_id = $1 AND pl.org_id = $2
           ORDER BY sh.sheet_index, pl.part_index, pl.copy_index"#,
    )
    .bind(nest_id)
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The full nest detail (nest + parts + sheets + placements).
pub async fn get_laser_nest_detail(
    pool: &PgPool,
    nest_id: Uuid,
    org_id: Uuid,
) -> Result<Option<pdm_core::LaserNestDetail>, PdmError> {
    let nest = match get_laser_nest(pool, nest_id, org_id).await? {
        Some(n) => n,
        None => return Ok(None),
    };
    let parts = list_laser_nest_parts(pool, nest_id, org_id).await?;
    let sheets = list_laser_nest_sheets(pool, nest_id, org_id).await?;
    let placements = list_laser_nest_placements(pool, nest_id, org_id).await?;
    Ok(Some(pdm_core::LaserNestDetail {
        nest,
        parts,
        sheets,
        placements,
    }))
}

// Sheet outputs (written by the worker after a validated solve).

pub async fn create_laser_nest_sheet(
    pool: &PgPool,
    org_id: Uuid,
    nest_id: Uuid,
    sheet_index: i32,
) -> Result<pdm_core::LaserNestSheet, PdmError> {
    sqlx::query_as::<_, pdm_core::LaserNestSheet>(
        r#"INSERT INTO laser_nest_sheets (nest_id, org_id, sheet_index)
           VALUES ($1,$2,$3) RETURNING *"#,
    )
    .bind(nest_id)
    .bind(org_id)
    .bind(sheet_index)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn set_laser_nest_sheet_output(
    pool: &PgPool,
    org_id: Uuid,
    sheet_id: Uuid,
    dxf_sha: &str,
    dxf_size: i64,
    preview_sha: Option<&str>,
    strip_width_mm: Option<f64>,
    utilization: Option<f64>,
    solver_input_sha: Option<&str>,
    solver_output_sha: Option<&str>,
    placed_count: i32,
) -> Result<(), PdmError> {
    sqlx::query(
        r#"UPDATE laser_nest_sheets SET
             dxf_sha = $3, dxf_size = $4, preview_sha = $5,
             strip_width_mm = $6, utilization = $7,
             solver_input_sha = $8, solver_output_sha = $9, placed_count = $10
          WHERE org_id = $1 AND id = $2"#,
    )
    .bind(org_id)
    .bind(sheet_id)
    .bind(dxf_sha)
    .bind(dxf_size)
    .bind(preview_sha)
    .bind(strip_width_mm)
    .bind(utilization)
    .bind(solver_input_sha)
    .bind(solver_output_sha)
    .bind(placed_count)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_laser_nest_placement(
    pool: &PgPool,
    org_id: Uuid,
    sheet_id: Uuid,
    nest_id: Uuid,
    part_index: i32,
    copy_index: i32,
    item_id: Uuid,
    file_version_id: Uuid,
    reflected: bool,
    rotation_deg: f64,
    tx: f64,
    ty: f64,
    host_part_index: Option<i32>,
    host_copy_index: Option<i32>,
    host_hole_index: Option<i32>,
) -> Result<(), PdmError> {
    sqlx::query(
        r#"INSERT INTO laser_nest_placements
             (sheet_id, nest_id, org_id, part_index, copy_index,
              item_id, file_version_id, reflected, rotation_deg, tx, ty,
              host_part_index, host_copy_index, host_hole_index)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)"#,
    )
    .bind(sheet_id)
    .bind(nest_id)
    .bind(org_id)
    .bind(part_index)
    .bind(copy_index)
    .bind(item_id)
    .bind(file_version_id)
    .bind(reflected)
    .bind(rotation_deg)
    .bind(tx)
    .bind(ty)
    .bind(host_part_index)
    .bind(host_copy_index)
    .bind(host_hole_index)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

// Revision-bound flat-pattern artifacts.

#[allow(clippy::too_many_arguments)]
pub async fn create_flat_pattern_artifact(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    file_version_id: Uuid,
    sha256: &str,
    size_bytes: i64,
    source_kind: &str,
    generator: &str,
    unit: &str,
    notes: &str,
) -> Result<pdm_core::FlatPatternArtifact, PdmError> {
    sqlx::query_as::<_, pdm_core::FlatPatternArtifact>(
        r#"INSERT INTO flat_pattern_artifacts
             (org_id, item_id, file_version_id, sha256, size_bytes,
              source_kind, generator, unit, notes)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING *"#,
    )
    .bind(org_id)
    .bind(item_id)
    .bind(file_version_id)
    .bind(sha256)
    .bind(size_bytes)
    .bind(source_kind)
    .bind(generator)
    .bind(unit)
    .bind(notes)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_flat_pattern_artifact(
    pool: &PgPool,
    id: Uuid,
    org_id: Uuid,
) -> Result<Option<pdm_core::FlatPatternArtifact>, PdmError> {
    sqlx::query_as::<_, pdm_core::FlatPatternArtifact>(
        "SELECT * FROM flat_pattern_artifacts WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The newest artifact for an item's exact version (for nest part resolution).
pub async fn latest_flat_pattern_artifact(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    file_version_id: Uuid,
) -> Result<Option<pdm_core::FlatPatternArtifact>, PdmError> {
    sqlx::query_as::<_, pdm_core::FlatPatternArtifact>(
        r#"SELECT * FROM flat_pattern_artifacts
           WHERE org_id = $1 AND item_id = $2 AND file_version_id = $3
           ORDER BY created_at DESC LIMIT 1"#,
    )
    .bind(org_id)
    .bind(item_id)
    .bind(file_version_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_flat_pattern_artifacts(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<pdm_core::FlatPatternArtifact>, PdmError> {
    sqlx::query_as::<_, pdm_core::FlatPatternArtifact>(
        "SELECT * FROM flat_pattern_artifacts WHERE org_id = $1 AND item_id = $2 ORDER BY created_at DESC",
    )
    .bind(org_id)
    .bind(item_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Generated output registry (issue #86) ────────────────────────────────

/// Record one generated output on an item (its `outputs/` folder). Append-only
/// like the rest of the provenance data: regenerating writes a new row, so a
/// row pinned to a released version is never rewritten.
#[allow(clippy::too_many_arguments)]
pub async fn create_item_output(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    kind: &str,
    sha256: &str,
    size_bytes: i64,
    source_version_id: Uuid,
    origin: &str,
    generator: &str,
    inputs: &serde_json::Value,
) -> Result<pdm_core::ItemOutput, PdmError> {
    sqlx::query_as::<_, pdm_core::ItemOutput>(
        r#"INSERT INTO item_outputs
             (org_id, item_id, kind, sha256, size_bytes, source_version_id,
              origin, generator, inputs)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING *"#,
    )
    .bind(org_id)
    .bind(item_id)
    .bind(kind)
    .bind(sha256)
    .bind(size_bytes)
    .bind(source_version_id)
    .bind(origin)
    .bind(generator)
    .bind(inputs)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn get_item_output(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
) -> Result<Option<pdm_core::ItemOutput>, PdmError> {
    sqlx::query_as::<_, pdm_core::ItemOutput>(
        "SELECT * FROM item_outputs WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

pub async fn list_item_outputs(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
) -> Result<Vec<pdm_core::ItemOutput>, PdmError> {
    sqlx::query_as::<_, pdm_core::ItemOutput>(
        "SELECT * FROM item_outputs WHERE org_id = $1 AND item_id = $2 ORDER BY created_at DESC",
    )
    .bind(org_id)
    .bind(item_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Record the fixed PDF of one drawing made at a release. Returns `None` when
/// that release, source version and drawing already have a row (the unique
/// index makes a second write a no-op).
#[allow(clippy::too_many_arguments)]
pub async fn create_release_drawing(
    pool: &PgPool,
    org_id: Uuid,
    item_id: Uuid,
    sha256: &str,
    size_bytes: i64,
    source_version_id: Uuid,
    revision_id: Uuid,
    drawing: &str,
    generator: &str,
    inputs: &serde_json::Value,
) -> Result<Option<pdm_core::ItemOutput>, PdmError> {
    sqlx::query_as::<_, pdm_core::ItemOutput>(
        r#"INSERT INTO item_outputs
             (org_id, item_id, kind, sha256, size_bytes, source_version_id,
              origin, generator, inputs, revision_id, drawing)
           VALUES ($1,$2,'pdf',$3,$4,$5,'generated',$6,$7,$8,$9)
           ON CONFLICT (revision_id, source_version_id, drawing) WHERE revision_id IS NOT NULL
           DO NOTHING
           RETURNING *"#,
    )
    .bind(org_id)
    .bind(item_id)
    .bind(sha256)
    .bind(size_bytes)
    .bind(source_version_id)
    .bind(generator)
    .bind(inputs)
    .bind(revision_id)
    .bind(drawing)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Whether a release PDF already exists for this release, source version and
/// drawing.
pub async fn release_drawing_exists(
    pool: &PgPool,
    revision_id: Uuid,
    source_version_id: Uuid,
    drawing: &str,
) -> Result<bool, PdmError> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM item_outputs
          WHERE revision_id = $1 AND source_version_id = $2 AND drawing = $3)",
    )
    .bind(revision_id)
    .bind(source_version_id)
    .bind(drawing)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// The release PDFs of one release, oldest first.
pub async fn list_release_drawings(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Vec<pdm_core::ItemOutput>, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    list_release_drawings_in(&mut conn, org_id, revision_id).await
}

/// [`list_release_drawings`] on the caller's connection.
pub async fn list_release_drawings_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Vec<pdm_core::ItemOutput>, PdmError> {
    sqlx::query_as::<_, pdm_core::ItemOutput>(
        "SELECT * FROM item_outputs WHERE org_id = $1 AND revision_id = $2 ORDER BY created_at",
    )
    .bind(org_id)
    .bind(revision_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(PdmError::Db)
}

/// The name a release PDF has in its download name: the drawing's name, or "" when it has none.
pub fn release_drawing_name(out: &pdm_core::ItemOutput) -> &str {
    out.inputs
        .get("drawing")
        .and_then(|d| d.get("name"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}

/// The release PDFs of one release as the API and the release messages carry them, oldest first.
pub async fn release_drawings_json(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Vec<serde_json::Value>, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    release_drawings_json_in(&mut conn, org_id, revision_id).await
}

/// [`release_drawings_json`] on the caller's connection.
pub async fn release_drawings_json_in(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Vec<serde_json::Value>, PdmError> {
    let rows = list_release_drawings_in(conn, org_id, revision_id).await?;
    Ok(rows
        .iter()
        .map(|o| {
            serde_json::json!({
                "output_id": o.id,
                "drawing": o.drawing,
                "name": release_drawing_name(o),
                "source_version_id": o.source_version_id,
                "sha256": o.sha256,
                "size_bytes": o.size_bytes,
                "created_at": o.created_at,
                "made_later": o.inputs.get("made_later").and_then(serde_json::Value::as_bool).unwrap_or(false),
                "url": format!("/releases/{revision_id}/drawings/{}", o.id),
            })
        })
        .collect())
}

/// What a release PDF shows: the release, its part, and who released it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReleaseDrawingContext {
    pub revision_id: Uuid,
    pub item_id: Uuid,
    /// The released version.
    pub version_id: Uuid,
    pub label: String,
    /// 'production' or 'preliminary'.
    pub kind: String,
    pub released_at: DateTime<Utc>,
    /// The part number at release (the snapshot), else the item's part number.
    pub part_number: String,
    /// The releaser's display name, else the releaser's email.
    pub released_by_name: String,
    /// The released version's blob SHA-256.
    pub version_sha256: String,
    /// The file of the released version.
    pub file_id: Uuid,
}

/// The release context of one release in an organization, or `None`.
pub async fn release_drawing_context(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<ReleaseDrawingContext>, PdmError> {
    sqlx::query_as::<_, ReleaseDrawingContext>(
        "SELECT r.id AS revision_id, r.item_id, r.version_id, r.label, r.kind, r.released_at,
                COALESCE(r.snapshot->>'part_number', i.part_number) AS part_number,
                CASE WHEN COALESCE(u.display_name, '') <> '' THEN u.display_name
                     ELSE COALESCE(u.email, '') END AS released_by_name,
                b.sha256 AS version_sha256, v.file_id
           FROM file_revisions r
           JOIN items i ON i.id = r.item_id
           JOIN file_versions v ON v.id = r.version_id
           JOIN file_blobs b ON b.id = v.blob_id
           LEFT JOIN users u ON u.id = r.released_by
          WHERE r.id = $1 AND i.org_id = $2",
    )
    .bind(revision_id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// One file that a release PDF draws from: a drawing of the released part, a
/// document of the release, or a drawing that uses the released version.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DrawingTarget {
    /// The item that holds the drawing file.
    pub item_id: Uuid,
    pub part_number: String,
    pub version_id: Uuid,
    pub filename: String,
    pub sha256: String,
    /// The author's display name, else the author's email.
    pub author_name: String,
    /// 'released' | 'document' | 'drawn_from'.
    pub role: String,
}

/// The drawing files of a release, each version once, in this order: the
/// released version, the release's documents, then the drawings that use the
/// released version (at most 50 items).
pub async fn release_drawing_targets(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Vec<DrawingTarget>, PdmError> {
    const AUTHOR: &str = "CASE WHEN COALESCE(u.display_name, '') <> '' THEN u.display_name
                               ELSE COALESCE(u.email, '') END";
    const DRAWING_EXT: &str = "(lower(f.filename) LIKE '%.scdwg' OR lower(f.filename) LIKE '%.sc'
                               OR lower(f.filename) LIKE '%.scprt' OR lower(f.filename) LIKE '%.scasm')";

    let released: Vec<DrawingTarget> = sqlx::query_as(&format!(
        "SELECT i.id AS item_id, i.part_number, v.id AS version_id, f.filename, b.sha256,
                {AUTHOR} AS author_name, 'released' AS role
           FROM file_revisions r
           JOIN file_versions v ON v.id = r.version_id
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
           JOIN file_blobs b ON b.id = v.blob_id
           JOIN users u ON u.id = v.author_id
          WHERE r.id = $1 AND i.org_id = $2 AND {DRAWING_EXT}"
    ))
    .bind(revision_id)
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;

    let documents: Vec<DrawingTarget> = sqlx::query_as(&format!(
        "SELECT i.id AS item_id, i.part_number, v.id AS version_id, f.filename, b.sha256,
                {AUTHOR} AS author_name, 'document' AS role
           FROM release_documents d
           JOIN file_versions v ON v.id = d.version_id
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
           JOIN file_blobs b ON b.id = v.blob_id
           JOIN users u ON u.id = v.author_id
          WHERE d.revision_id = $1 AND d.org_id = $2 AND {DRAWING_EXT}
          ORDER BY d.seq"
    ))
    .bind(revision_id)
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;

    let mut seen: Vec<Uuid> = Vec::new();
    let mut targets: Vec<DrawingTarget> = Vec::new();
    for target in released.into_iter().chain(documents) {
        if !seen.contains(&target.version_id) {
            seen.push(target.version_id);
            targets.push(target);
        }
    }

    // A drawing keeps its reference to an older version of the part when only the part's model
    // changes, so the reference may name any version of the released item's file.
    // A drawing file that the release already draws, as a document or in an earlier PDF of this
    // release, gives no second PDF from a newer version (a `.scdwg` holds one drawing). The
    // conditions compare by file, not by item, because one item can hold more than one file.
    let used_by: Vec<DrawingTarget> = sqlx::query_as(&format!(
        "SELECT DISTINCT i.id AS item_id, i.part_number, v.id AS version_id, f.filename, b.sha256,
                {AUTHOR} AS author_name, 'drawn_from' AS role
           FROM file_revisions r
           JOIN file_versions rv ON rv.id = r.version_id
           JOIN items ri ON ri.id = r.item_id AND ri.org_id = $2
           JOIN version_references vr ON vr.kind = 'drawing'
           JOIN file_versions tv ON tv.id = vr.to_version_id AND tv.file_id = rv.file_id
           JOIN file_versions v ON v.id = vr.from_version_id
           JOIN files f ON f.id = v.file_id
           JOIN items i ON i.id = f.item_id
           JOIN file_blobs b ON b.id = v.blob_id
           JOIN users u ON u.id = v.author_id
          WHERE r.id = $1 AND i.org_id = $2
            AND lower(f.filename) LIKE '%.scdwg'
            AND v.id = (SELECT newest.id FROM file_versions newest
                         WHERE newest.file_id = f.id
                         ORDER BY newest.seq DESC LIMIT 1)
            AND NOT EXISTS (SELECT 1 FROM file_versions sv
                             WHERE sv.id = ANY($3::uuid[]) AND sv.file_id = f.id)
            AND NOT EXISTS (SELECT 1 FROM item_outputs o
                              JOIN file_versions ov ON ov.id = o.source_version_id
                             WHERE o.revision_id = r.id AND ov.file_id = f.id)
          ORDER BY i.part_number, i.id
          LIMIT 50"
    ))
    .bind(revision_id)
    .bind(org_id)
    .bind(&seen)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;

    for target in used_by {
        if !seen.contains(&target.version_id) {
            seen.push(target.version_id);
            targets.push(target);
        }
    }
    Ok(targets)
}

/// One file version that another version references.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReferenceFile {
    pub version_id: Uuid,
    pub file_id: Uuid,
    pub filename: String,
    pub sha256: String,
}

/// The files that one version references. At most 5000 rows.
pub async fn version_reference_files(
    pool: &PgPool,
    version_id: Uuid,
) -> Result<Vec<ReferenceFile>, PdmError> {
    sqlx::query_as::<_, ReferenceFile>(
        "SELECT vr.to_version_id AS version_id, v.file_id, f.filename, b.sha256
           FROM version_references vr
           JOIN file_versions v ON v.id = vr.to_version_id
           JOIN files f ON f.id = v.file_id
           JOIN file_blobs b ON b.id = v.blob_id
          WHERE vr.from_version_id = $1
          ORDER BY vr.to_version_id
          LIMIT 5000",
    )
    .bind(version_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Queue a `drawing.pdf` job for one release. The caller passes its own
/// connection, so a release can queue the job inside its transaction.
pub async fn enqueue_release_drawings(
    conn: &mut sqlx::PgConnection,
    org_id: Uuid,
    revision_id: Uuid,
    made_later: bool,
) -> Result<Uuid, PdmError> {
    sqlx::query_scalar(
        "INSERT INTO jobs (org_id, kind, payload, max_attempts)
         VALUES ($1, 'drawing.pdf', jsonb_build_object('revision_id', $2::text, 'made_later', $3), 2)
         RETURNING id",
    )
    .bind(org_id)
    .bind(revision_id.to_string())
    .bind(made_later)
    .fetch_one(conn)
    .await
    .map_err(PdmError::Db)
}

/// The queued or running `drawing.pdf` job of one release, if any.
pub async fn active_release_drawings_job(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<Uuid>, PdmError> {
    sqlx::query_scalar(
        "SELECT id FROM jobs
          WHERE org_id = $1 AND kind = 'drawing.pdf'
            AND status IN ('queued', 'running')
            AND payload->>'revision_id' = $2
          ORDER BY created_at
          LIMIT 1",
    )
    .bind(org_id)
    .bind(revision_id.to_string())
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The newest `drawing.pdf` job of one release: id, status and last error.
pub async fn latest_release_drawings_job(
    pool: &PgPool,
    org_id: Uuid,
    revision_id: Uuid,
) -> Result<Option<(Uuid, String, String)>, PdmError> {
    sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT id, status, last_error FROM jobs
          WHERE org_id = $1 AND kind = 'drawing.pdf'
            AND payload->>'revision_id' = $2
          ORDER BY created_at DESC
          LIMIT 1",
    )
    .bind(org_id)
    .bind(revision_id.to_string())
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Sheet-metal standards library (MFG reference data) ──────────────────

/// Idempotently seed an organization's sheet-metal standards library from the
/// global template catalog. Safe to call on every read; copies nothing when
/// the organization already has rows for a material x thickness.
pub async fn ensure_sheet_material_standards(pool: &PgPool, org_id: Uuid) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO sheet_material_standards (org_id, material_group, material, thickness_mm,
                                               thickness_gauge, density_g_cm3, min_bend_radius_mm,
                                               k_factor, bend_deduction_mm, bend_allowance_mm, notes)
         SELECT $1, material_group, material, thickness_mm, thickness_gauge, density_g_cm3,
                min_bend_radius_mm, k_factor, bend_deduction_mm, bend_allowance_mm, notes
         FROM sheet_material_standard_templates
         ON CONFLICT (org_id, material, thickness_mm) DO NOTHING",
    )
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// List the organization's sheet-metal standards. `unit` filters by unit
/// system: `Some("saes")` (or `"imperial"`) returns only rows that carry a US
/// gauge label (`thickness_gauge IS NOT NULL`), i.e. the SAE/imperial set;
/// `Some("metric")` or `None` returns the full catalog (thicknesses are
/// always stored in millimetres, gauge labels being the SAE view of the same
/// physical thicknesses).
pub async fn list_sheet_material_standards(
    pool: &PgPool,
    org_id: Uuid,
    unit: Option<&str>,
) -> Result<Vec<SheetMaterialStandard>, PdmError> {
    let saes = matches!(
        unit.map(str::to_ascii_lowercase).as_deref(),
        Some("saes") | Some("imperial") | Some("in")
    );
    let sql = if saes {
        "SELECT * FROM sheet_material_standards
         WHERE org_id = $1 AND thickness_gauge IS NOT NULL
         ORDER BY material_group, material, thickness_mm"
    } else {
        "SELECT * FROM sheet_material_standards WHERE org_id = $1
         ORDER BY material_group, material, thickness_mm"
    };
    sqlx::query_as::<_, SheetMaterialStandard>(sql)
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

#[allow(clippy::too_many_arguments)]
pub async fn create_sheet_material_standard(
    pool: &PgPool,
    org_id: Uuid,
    material_group: &str,
    material: &str,
    thickness_mm: f64,
    thickness_gauge: Option<&str>,
    density_g_cm3: Option<f64>,
    min_bend_radius_mm: Option<f64>,
    k_factor: Option<f64>,
    bend_deduction_mm: Option<f64>,
    bend_allowance_mm: Option<f64>,
    notes: Option<&str>,
) -> Result<SheetMaterialStandard, PdmError> {
    let note = notes.unwrap_or("");
    sqlx::query_as::<_, SheetMaterialStandard>(
        "INSERT INTO sheet_material_standards (org_id, material_group, material, thickness_mm,
                                               thickness_gauge, density_g_cm3, min_bend_radius_mm,
                                               k_factor, bend_deduction_mm, bend_allowance_mm, notes)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) RETURNING *",
    )
    .bind(org_id)
    .bind(material_group)
    .bind(material)
    .bind(thickness_mm)
    .bind(thickness_gauge)
    .bind(density_g_cm3)
    .bind(min_bend_radius_mm)
    .bind(k_factor)
    .bind(bend_deduction_mm)
    .bind(bend_allowance_mm)
    .bind(note)
    .fetch_one(pool)
    .await
    .map_err(|e| {
        if e.to_string().contains("duplicate key") {
            PdmError::Conflict(format!(
                "standard for {material} at {thickness_mm} mm already exists"
            ))
        } else {
            PdmError::Db(e)
        }
    })
}

// ── Client settings ─────────────────────────────────────────────────────

/// The client app's settings for a user (SolidCraft's Prefs JSON), if any.
pub async fn get_client_settings(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<Option<serde_json::Value>, PdmError> {
    sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT payload FROM client_settings WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Upsert the client app's settings for a user (one row per user, last write wins).
pub async fn put_client_settings(
    pool: &PgPool,
    user_id: Uuid,
    payload: &serde_json::Value,
) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO client_settings (user_id, payload) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE SET payload = EXCLUDED.payload, updated_at = now()",
    )
    .bind(user_id)
    .bind(payload)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

// ── Organization units and per-user overrides ──────────────────────────

/// The org's default units (`settings->'units'`); unset or unreadable fields read as the
/// defaults (see `pdm_core::units::UnitSettings::from_stored`).
pub async fn get_org_units(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<pdm_core::units::UnitSettings, PdmError> {
    let v: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT settings->'units' FROM organizations WHERE id = $1")
            .bind(org_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?
            .flatten();
    Ok(pdm_core::units::UnitSettings::from_stored(v.as_ref()))
}

/// Apply a partial update to the org's default units (`UnitSettings::apply_patch`) and store it,
/// holding the organization row locked from read to write so two admins' saves cannot overwrite
/// each other. Returns the stored settings.
pub async fn update_org_units(
    pool: &PgPool,
    org_id: Uuid,
    patch: &serde_json::Value,
) -> Result<pdm_core::units::UnitSettings, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let row: Option<Option<serde_json::Value>> = sqlx::query_scalar(
        "SELECT settings->'units' FROM organizations WHERE id = $1 FOR UPDATE",
    )
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some(current) = row else {
        return Err(PdmError::NotFound("organization".into()));
    };
    let mut settings = pdm_core::units::UnitSettings::from_stored(current.as_ref());
    settings.apply_patch(patch)?;
    let json = serde_json::to_value(&settings).map_err(|e| PdmError::Internal(e.to_string()))?;
    sqlx::query(
        "UPDATE organizations SET settings = jsonb_set(COALESCE(settings, '{}'::jsonb), '{units}', $1, true) WHERE id = $2",
    )
    .bind(json)
    .bind(org_id)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(settings)
}

/// A user's own unit overrides (`None` fields follow the organization default). No row: none.
pub async fn get_user_unit_prefs(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<pdm_core::units::UserUnitPrefs, PdmError> {
    let row: Option<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT display, export FROM user_unit_prefs WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    Ok(match row {
        Some((display, export)) => pdm_core::units::UserUnitPrefs {
            display: display
                .as_deref()
                .and_then(|s| pdm_core::units::LengthUnit::parse(s).ok()),
            export: export
                .as_deref()
                .and_then(|s| pdm_core::units::LengthUnit::parse(s).ok()),
        },
        None => pdm_core::units::UserUnitPrefs::default(),
    })
}

/// Upsert a user's unit overrides (one row per user; a `None` field follows the organization).
pub async fn set_user_unit_prefs(
    pool: &PgPool,
    user_id: Uuid,
    prefs: &pdm_core::units::UserUnitPrefs,
) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO user_unit_prefs (user_id, display, export) VALUES ($1, $2, $3)
         ON CONFLICT (user_id) DO UPDATE SET display = EXCLUDED.display, export = EXCLUDED.export, updated_at = now()",
    )
    .bind(user_id)
    .bind(prefs.display.map(|u| u.label().to_string()))
    .bind(prefs.export.map(|u| u.label().to_string()))
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

// ── Each person's own menu ──────────────────────────────────────────────

/// A user's own sidebar menu (`None`: the default) and whether opening a group closes the others.
pub async fn get_user_menu(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<(Option<serde_json::Value>, bool), PdmError> {
    let row: Option<(Option<serde_json::Value>, bool)> =
        sqlx::query_as("SELECT items, close_others FROM user_menu WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    Ok(row.unwrap_or((None, false)))
}

/// Store a user's menu (`None` puts the default back). The close option stays as it is.
pub async fn set_user_menu_items(
    pool: &PgPool,
    user_id: Uuid,
    items: Option<&serde_json::Value>,
) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO user_menu (user_id, items) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE SET items = EXCLUDED.items, updated_at = now()",
    )
    .bind(user_id)
    .bind(items)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Store a user's menu and the close option together, in one statement.
pub async fn set_user_menu(
    pool: &PgPool,
    user_id: Uuid,
    items: Option<&serde_json::Value>,
    close_others: bool,
) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO user_menu (user_id, items, close_others) VALUES ($1, $2, $3)
         ON CONFLICT (user_id) DO UPDATE SET items = EXCLUDED.items,
             close_others = EXCLUDED.close_others, updated_at = now()",
    )
    .bind(user_id)
    .bind(items)
    .bind(close_others)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Store whether opening a group closes the user's other groups. The menu stays as it is.
pub async fn set_user_menu_close_others(
    pool: &PgPool,
    user_id: Uuid,
    close_others: bool,
) -> Result<(), PdmError> {
    sqlx::query(
        "INSERT INTO user_menu (user_id, close_others) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE SET close_others = EXCLUDED.close_others, updated_at = now()",
    )
    .bind(user_id)
    .bind(close_others)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

// ── First-run setup ───────────────────────────────────────────────────────

/// Whether the server has any account at all. While it has none, the portal offers the
/// first-run setup page instead of sign-in (see the `setup` module of pdm-api).
pub async fn any_users(pool: &PgPool) -> Result<bool, PdmError> {
    sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM users LIMIT 1)")
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)
}

/// The lock that keeps two first-run setups — a browser and a `pdm-cli` run at the same time —
/// from both making accounts. A fixed key, like [`HOST_ADMIN_LOCK`].
const FIRST_RUN_LOCK: i64 = 0x4652_5331; // "FRS1"

/// What a completed first-run setup made.
pub struct FirstRunMade {
    pub org: Organization,
    pub user: User,
    pub project: Option<Project>,
}

/// The first-run setup in one transaction: while the server has no accounts at all, make the
/// organization, its first admin and an optional first project. The admin is also the server's
/// first host admin, the way `pdm-cli create-user --role admin` on a new server makes one.
///
/// The organization is the oldest one that already exists (an org made with
/// `pdm-cli create-org` but no user yet); `org_name` names a new one only when none exists.
/// Returns `None` when the server already has accounts: the setup locks itself after the
/// first admin, so a second call changes nothing.
pub async fn complete_first_run(
    pool: &PgPool,
    org_name: &str,
    email: &str,
    display_name: &str,
    password_hash: &str,
    project_name: Option<&str>,
) -> Result<Option<FirstRunMade>, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(FIRST_RUN_LOCK)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let has_users: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users LIMIT 1)")
            .fetch_one(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    if has_users {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(None);
    }
    let org = match sqlx::query_as::<_, Organization>(
        "SELECT id, name, created_at FROM organizations ORDER BY created_at, id LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    {
        Some(org) => org,
        None => {
            let org = sqlx::query_as::<_, Organization>(
                "INSERT INTO organizations (name) VALUES ($1) RETURNING id, name, created_at",
            )
            .bind(org_name)
            .fetch_one(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
            seed_standard_lifecycle_in(&mut tx, org.id).await?;
            org
        }
    };
    let user = sqlx::query_as::<_, User>(
        "INSERT INTO users (org_id, email, display_name, role, password_hash, is_host_admin)
         VALUES ($1, $2, $3, 'admin', $4, true)
         RETURNING id, org_id, email, display_name, role, active, is_host_admin, created_at, password_hash",
    )
    .bind(org.id)
    .bind(email)
    .bind(display_name)
    .bind(password_hash)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let project = match project_name {
        Some(name) => Some(
            sqlx::query_as::<_, Project>(&format!(
                "INSERT INTO projects (org_id, name, description) VALUES ($1, $2, '') RETURNING {PROJECT_COLS}"
            ))
            .bind(org.id)
            .bind(name)
            .fetch_one(&mut *tx)
            .await
            .map_err(PdmError::Db)?,
        ),
        None => None,
    };
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(Some(FirstRunMade { org, user, project }))
}

// ── Server secrets ──────────────────────────────────────────────────────

/// The server-wide secret `name`: `len` random bytes, made by whichever process asks first and
/// then kept in the database, so every API process on this database gets the same value and it
/// survives restarts. Deleting the row makes a new one at the next start.
pub async fn server_secret(pool: &PgPool, name: &str, len: usize) -> Result<Vec<u8>, PdmError> {
    use rand::RngCore;
    let mut fresh = vec![0u8; len];
    rand::rng().fill_bytes(&mut fresh);
    sqlx::query(
        "INSERT INTO server_secrets (name, secret) VALUES ($1, $2) ON CONFLICT (name) DO NOTHING",
    )
    .bind(name)
    .bind(&fresh)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    sqlx::query_scalar("SELECT secret FROM server_secrets WHERE name = $1")
        .bind(name)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)
}

/// The stored secret `name`, without making one when it is missing (unlike [`server_secret`]).
pub async fn server_secret_value(pool: &PgPool, name: &str) -> Result<Option<Vec<u8>>, PdmError> {
    sqlx::query_scalar("SELECT secret FROM server_secrets WHERE name = $1")
        .bind(name)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Store the secret `name` when it is not stored yet. Returns whether a new one was stored,
/// so two processes asking at once agree on the value the first one stored.
pub async fn store_server_secret(pool: &PgPool, name: &str, secret: &[u8]) -> Result<bool, PdmError> {
    let done = sqlx::query(
        "INSERT INTO server_secrets (name, secret) VALUES ($1, $2) ON CONFLICT (name) DO NOTHING",
    )
    .bind(name)
    .bind(secret)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Delete the stored secret `name`, so the next start makes a new one (the one-time setup code).
pub async fn delete_server_secret(pool: &PgPool, name: &str) -> Result<(), PdmError> {
    sqlx::query("DELETE FROM server_secrets WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    #[test]
    fn pagination_offset_fits_for_the_largest_page() {
        for limit_in in [None, Some(1), Some(50), Some(200), Some(u32::MAX)] {
            let (page, limit) = pagination(Some(u32::MAX), limit_in);
            assert!(page >= 1 && (1..=200).contains(&limit));
            // The offset the list queries compute must not overflow.
            assert!(page.checked_sub(1).and_then(|p| p.checked_mul(limit)).is_some(), "limit {limit}");
        }
        assert_eq!(pagination(Some(u32::MAX), None), (u32::MAX / 50, 50));
        assert_eq!(pagination(Some(0), None), (1, 50));
        assert_eq!(pagination(None, Some(200)), (1, 200));
    }

    /// The property audit rows of one item, oldest id first: (id, action, detail, at).
    async fn property_audit_rows(
        pool: &PgPool,
        org_id: Uuid,
        item_id: Uuid,
    ) -> Result<Vec<(i64, String, serde_json::Value, DateTime<Utc>)>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, action, detail, at FROM audit_events
              WHERE org_id = $1 AND object_id = $2 AND action LIKE 'item.property_%'
              ORDER BY id",
        )
        .bind(org_id)
        .bind(item_id)
        .fetch_all(pool)
        .await
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn property_set_and_delete_record_one_audit_row_each()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("prop-audit-{stamp}")).await?;
        let other = create_org(&pool, &format!("prop-audit-other-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "pa@test.invalid", "PA", "editor", None).await?;
        let project = create_project(&pool, org.id, "P", "").await?;
        let item = create_item(&pool, org.id, project.id, None, "PD-1", "", "BE", None).await?;

        // 1. A new key records one row with no old value.
        let set = set_property(
            &pool,
            org.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("oak"),
            Some(editor.id),
        )
        .await?;
        assert_eq!(set.value, serde_json::json!("oak"));
        let rows = property_audit_rows(&pool, org.id, item.id).await?;
        assert_eq!(rows.len(), 1, "rows after the first set: {rows:?}");
        assert_eq!(rows[0].1, "item.property_set");
        assert_eq!(rows[0].2["key"], serde_json::json!("material"));
        assert!(rows[0].2["old_value"].is_null(), "rows: {rows:?}");
        assert_eq!(rows[0].2["new_value"], serde_json::json!("oak"));
        assert_eq!(rows[0].2["value_type"], serde_json::json!("text"));
        assert_eq!(rows[0].2["part_number"], serde_json::json!("PD-1"));
        assert_eq!(
            rows[0].2["project_id"],
            serde_json::json!(project.id.to_string())
        );

        // 2. The same value and type records nothing.
        set_property(
            &pool,
            org.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("oak"),
            Some(editor.id),
        )
        .await?;
        assert_eq!(property_audit_rows(&pool, org.id, item.id).await?.len(), 1);

        // 3. The same value with a new type records one row.
        set_property(
            &pool,
            org.id,
            item.id,
            "material",
            "string",
            &serde_json::json!("oak"),
            Some(editor.id),
        )
        .await?;
        let rows = property_audit_rows(&pool, org.id, item.id).await?;
        assert_eq!(rows.len(), 2, "rows: {rows:?}");
        assert_eq!(rows[1].2["old_value"], serde_json::json!("oak"));
        assert_eq!(rows[1].2["new_value"], serde_json::json!("oak"));
        assert_eq!(rows[1].2["value_type"], serde_json::json!("string"));

        // 4. A new value records one row.
        set_property(
            &pool,
            org.id,
            item.id,
            "material",
            "string",
            &serde_json::json!("ash"),
            Some(editor.id),
        )
        .await?;
        let rows = property_audit_rows(&pool, org.id, item.id).await?;
        assert_eq!(rows.len(), 3, "rows: {rows:?}");
        assert_eq!(rows[2].2["old_value"], serde_json::json!("oak"));
        assert_eq!(rows[2].2["new_value"], serde_json::json!("ash"));

        // 5. The import path writes the value and records nothing.
        let imported = upsert_property(
            &pool,
            org.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("elm"),
        )
        .await?;
        assert_eq!(imported.value, serde_json::json!("elm"));
        assert_eq!(property_audit_rows(&pool, org.id, item.id).await?.len(), 3);

        // 6. A delete records one row with the old value.
        let removed = delete_property(&pool, org.id, item.id, "material", Some(editor.id)).await?;
        assert_eq!(removed.value, serde_json::json!("elm"));
        let rows = property_audit_rows(&pool, org.id, item.id).await?;
        assert_eq!(rows.len(), 4, "rows: {rows:?}");
        assert_eq!(rows[3].1, "item.property_deleted");
        assert_eq!(rows[3].2["old_value"], serde_json::json!("elm"));
        assert_eq!(rows[3].2["value_type"], serde_json::json!("text"));
        assert_eq!(rows[3].2["part_number"], serde_json::json!("PD-1"));
        let left = list_properties(&pool, item.id).await?;
        assert!(left.iter().all(|p| p.prop_key != "material"));

        // 7. A second delete finds nothing and records nothing.
        let again = delete_property(&pool, org.id, item.id, "material", Some(editor.id)).await;
        assert!(matches!(again, Err(PdmError::NotFound(_))), "second delete");
        assert_eq!(property_audit_rows(&pool, org.id, item.id).await?.len(), 4);

        // 8. Another org's writes are refused and record nothing.
        let r = set_property(
            &pool,
            other.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("x"),
            Some(editor.id),
        )
        .await;
        assert!(matches!(r, Err(PdmError::NotFound(_))), "set across orgs");
        let r = delete_property(&pool, other.id, item.id, "material", Some(editor.id)).await;
        assert!(
            matches!(r, Err(PdmError::NotFound(_))),
            "delete across orgs"
        );
        let r = upsert_property(
            &pool,
            other.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("x"),
        )
        .await;
        assert!(matches!(r, Err(PdmError::NotFound(_))), "write across orgs");
        assert_eq!(property_audit_rows(&pool, org.id, item.id).await?.len(), 4);
        Ok(())
    }

    /// The host's task limit is per worker: a worker at its limit claims no
    /// more, and another worker still has its own budget — a remote worker
    /// adds capacity instead of eating the server box's slots (issue #135
    /// review). The worker names carry this run's stamp: jobs an earlier run
    /// left behind lock under their own names and must not shrink this run's
    /// budget.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn worker_task_cap_is_per_worker() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("cap-{stamp}")).await?;
        let worker_a = format!("cap-a-{stamp}");
        let worker_b = format!("cap-b-{stamp}");
        // The claim stays inside this test's kind: the queue is shared with
        // the other tests, and an unfiltered claim could take their jobs.
        let kinds = vec!["e2e.test.cap".to_string()];

        for _ in 0..3 {
            enqueue_job(&pool, org.id, "e2e.test.cap", &serde_json::json!({})).await?;
        }
        // Worker A claims up to its cap of 2 …
        let a1 = claim_jobs(&pool, &worker_a, Some(&kinds), 5, 2).await?;
        assert_eq!(a1.len(), 2, "A claims up to its cap: {a1:?}");
        // … and stays at the cap while its jobs run …
        let a2 = claim_jobs(&pool, &worker_a, Some(&kinds), 5, 2).await?;
        assert!(a2.is_empty(), "A is at its cap: {a2:?}");
        // … but worker B has its own budget, so the third job is claimable.
        let b1 = claim_jobs(&pool, &worker_b, Some(&kinds), 5, 2).await?;
        assert_eq!(b1.len(), 1, "B has its own cap: {b1:?}");
        let b_ids: Vec<Uuid> = b1.iter().map(|j| j.id).collect();
        let locked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs WHERE id = ANY($1) AND locked_by = $2",
        )
        .bind(&b_ids)
        .bind(&worker_b)
        .fetch_one(&pool)
        .await?;
        assert_eq!(locked, 1, "B's job is locked by B");

        sqlx::query("DELETE FROM jobs WHERE org_id = $1 AND kind = 'e2e.test.cap'")
            .bind(org.id)
            .execute(&pool)
            .await?;
        Ok(())
    }

    /// A worker that stopped beating has its running jobs put back in the
    /// queue (or failed when the attempts run out); a beating worker's jobs
    /// and jobs of a worker the registry does not know are left alone.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn stale_worker_jobs_return_to_the_queue() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("sweep-{stamp}")).await?;
        let kinds = vec!["e2e.test.sweep".to_string()];
        // Stamp-unique names: a job an earlier run left behind locks under
        // its own name and must not shrink this run's budgets.
        let stale_worker = format!("sweep-stale-{stamp}");
        let live_worker = format!("sweep-live-{stamp}");

        // A registered worker that stopped beating two minutes ago, and one
        // beating now.
        upsert_worker(&pool, &stale_worker, &kinds, "b", "h").await?;
        sqlx::query(
            "UPDATE workers SET last_seen = now() - interval '120 seconds'
             WHERE name = $1",
        )
        .bind(&stale_worker)
        .execute(&pool)
        .await?;
        upsert_worker(&pool, &live_worker, &kinds, "b", "h").await?;

        for _ in 0..3 {
            enqueue_job(&pool, org.id, "e2e.test.sweep", &serde_json::json!({})).await?;
        }
        let stale = claim_jobs(&pool, &stale_worker, Some(&kinds), 5, 2).await?;
        assert_eq!(stale.len(), 2, "the stale worker holds two jobs: {stale:?}");
        let live = claim_jobs(&pool, &live_worker, Some(&kinds), 5, 2).await?;
        assert_eq!(live.len(), 1, "the live worker holds one: {live:?}");
        // One of the stale worker's jobs has used up its attempts except one.
        sqlx::query("UPDATE jobs SET attempts = 2 WHERE id = $1")
            .bind(stale[0].id)
            .execute(&pool)
            .await?;
        // A job of a worker the registry does not know (an older build claimed
        // as `inline`): the sweep must leave it alone.
        let legacy: Uuid = sqlx::query_scalar(
            "INSERT INTO jobs (org_id, kind, payload, status, locked_by)
             VALUES ($1, 'e2e.test.sweep', '{}', 'running', 'inline') RETURNING id",
        )
        .bind(org.id)
        .fetch_one(&pool)
        .await?;

        let settled = settle_stale_worker_jobs(&pool).await?;
        assert_eq!(settled.len(), 2, "only the stale worker's jobs go back: {settled:?}");
        assert!(
            settled.iter().all(|j| stale.iter().any(|s| s.id == j.id)),
            "the settled jobs are the stale worker's: {settled:?}"
        );

        // The requeued job counts its attempt and waits for a worker again;
        // the one out of attempts fails.
        let (status, attempts, locked): (String, i32, String) =
            sqlx::query_as("SELECT status, attempts, locked_by FROM jobs WHERE id = $1")
                .bind(stale[1].id)
                .fetch_one(&pool)
                .await?;
        assert_eq!((status.as_str(), attempts, locked.as_str()), ("queued", 1, ""));
        let (status, locked): (String, String) =
            sqlx::query_as("SELECT status, locked_by FROM jobs WHERE id = $1")
                .bind(stale[0].id)
                .fetch_one(&pool)
                .await?;
        assert_eq!((status.as_str(), locked.as_str()), ("failed", ""));
        // The live worker's job and the unknown worker's job are untouched.
        let (status, locked): (String, String) =
            sqlx::query_as("SELECT status, locked_by FROM jobs WHERE id = $1")
                .bind(live[0].id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(status.as_str(), "running");
        assert_eq!(locked, live_worker, "the live worker keeps its job");
        let (status, locked): (String, String) =
            sqlx::query_as("SELECT status, locked_by FROM jobs WHERE id = $1")
                .bind(legacy)
                .fetch_one(&pool)
                .await?;
        assert_eq!((status.as_str(), locked.as_str()), ("running", "inline"));

        sqlx::query("DELETE FROM jobs WHERE org_id = $1 AND kind = 'e2e.test.sweep'")
            .bind(org.id)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM workers WHERE name = ANY($1)")
            .bind(&[stale_worker, live_worker])
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn property_change_rolls_back_when_its_audit_row_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("prop-rollback-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "pr@test.invalid", "PR", "editor", None).await?;
        let project = create_project(&pool, org.id, "P", "").await?;
        let item = create_item(&pool, org.id, project.id, None, "PR-1", "", "BE", None).await?;
        set_property(
            &pool,
            org.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("oak"),
            Some(editor.id),
        )
        .await?;
        assert_eq!(property_audit_rows(&pool, org.id, item.id).await?.len(), 1);

        // Refuse the audit rows of this org only: other tests share the database.
        let tag = org.id.simple().to_string();
        sqlx::query(&format!(
            "CREATE FUNCTION refuse_audit_{tag}() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'audit refused by the test'; END $$"
        ))
        .execute(&pool)
        .await?;
        sqlx::query(&format!(
            "CREATE TRIGGER refuse_audit_{tag} BEFORE INSERT ON audit_events FOR EACH ROW \
             WHEN (NEW.org_id = '{}') EXECUTE FUNCTION refuse_audit_{tag}()",
            org.id
        ))
        .execute(&pool)
        .await?;

        let r = set_property(
            &pool,
            org.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("ash"),
            Some(editor.id),
        )
        .await;
        assert!(r.is_err(), "a refused audit row fails the set");
        let left = list_properties(&pool, item.id).await?;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].value, serde_json::json!("oak"));
        assert_eq!(property_audit_rows(&pool, org.id, item.id).await?.len(), 1);

        let r = delete_property(&pool, org.id, item.id, "material", Some(editor.id)).await;
        assert!(r.is_err(), "a refused audit row fails the delete");
        let left = list_properties(&pool, item.id).await?;
        assert_eq!(left.len(), 1, "the property stays: {left:?}");
        assert_eq!(left[0].value, serde_json::json!("oak"));
        assert_eq!(property_audit_rows(&pool, org.id, item.id).await?.len(), 1);

        sqlx::query(&format!("DROP TRIGGER refuse_audit_{tag} ON audit_events"))
            .execute(&pool)
            .await?;
        sqlx::query(&format!("DROP FUNCTION refuse_audit_{tag}()"))
            .execute(&pool)
            .await?;

        set_property(
            &pool,
            org.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("ash"),
            Some(editor.id),
        )
        .await?;
        let rows = property_audit_rows(&pool, org.id, item.id).await?;
        assert_eq!(rows.len(), 2, "rows: {rows:?}");
        assert_eq!(rows[1].2["old_value"], serde_json::json!("oak"));
        assert_eq!(rows[1].2["new_value"], serde_json::json!("ash"));

        delete_property(&pool, org.id, item.id, "material", Some(editor.id)).await?;
        let rows = property_audit_rows(&pool, org.id, item.id).await?;
        assert_eq!(rows.len(), 3, "rows: {rows:?}");
        assert_eq!(rows[2].1, "item.property_deleted");
        assert_eq!(rows[2].2["old_value"], serde_json::json!("ash"));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn concurrent_property_writes_record_one_chain_of_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("prop-chain-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "pc@test.invalid", "PC", "editor", None).await?;
        let project = create_project(&pool, org.id, "P", "").await?;
        let item = create_item(&pool, org.id, project.id, None, "PC-1", "", "BE", None).await?;
        set_property(
            &pool,
            org.id,
            item.id,
            "material",
            "text",
            &serde_json::json!("v0"),
            Some(editor.id),
        )
        .await?;

        let mut handles = Vec::new();
        for i in 1..=16 {
            let pool = pool.clone();
            let (org_id, item_id, editor_id) = (org.id, item.id, editor.id);
            handles.push(tokio::spawn(async move {
                if i % 4 == 0 {
                    delete_property(&pool, org_id, item_id, "material", Some(editor_id))
                        .await
                        .map(|_| ())
                } else {
                    set_property(
                        &pool,
                        org_id,
                        item_id,
                        "material",
                        "text",
                        &serde_json::json!(format!("v{i}")),
                        Some(editor_id),
                    )
                    .await
                    .map(|_| ())
                }
            }));
        }
        for handle in handles {
            match handle.await? {
                Ok(()) => {}
                // A delete after the key is gone finds nothing.
                Err(PdmError::NotFound(_)) => {}
                Err(e) => return Err(e.into()),
            }
        }

        let rows = property_audit_rows(&pool, org.id, item.id).await?;
        let mut cur: Option<serde_json::Value> = None;
        let mut last_at: Option<DateTime<Utc>> = None;
        for (index, row) in rows.iter().enumerate() {
            if let Some(prev) = last_at {
                assert!(row.3 >= prev, "at goes down at row {index}: {rows:?}");
            }
            last_at = Some(row.3);
            match row.1.as_str() {
                "item.property_set" => {
                    let old = cur.clone().unwrap_or(serde_json::Value::Null);
                    assert_eq!(row.2["old_value"], old, "row {index}: {rows:?}");
                    cur = Some(row.2["new_value"].clone());
                }
                "item.property_deleted" => {
                    let Some(value) = cur.clone() else {
                        return Err(
                            format!("row {index} deletes a key that is gone: {rows:?}").into()
                        );
                    };
                    assert_eq!(row.2["old_value"], value, "row {index}: {rows:?}");
                    cur = None;
                }
                other => {
                    return Err(format!("row {index} has action {other}: {rows:?}").into());
                }
            }
        }
        let now = list_properties(&pool, item.id).await?;
        match cur {
            Some(value) => {
                assert_eq!(now.len(), 1, "the property exists");
                assert_eq!(now[0].value, value);
            }
            None => assert!(now.is_empty(), "the property is gone: {now:?}"),
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn preview_jobs_read_every_job_column() -> Result<(), Box<dyn std::error::Error>> {
        // queue_preview_render decodes a Job: a column list without progress failed at run time.
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("preview-job-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "p@test.invalid", "P", "editor", None).await?;
        let project = create_project(&pool, org.id, "P", "").await?;
        let sha = format!("{0}{0}", stamp.simple());
        let blob = upload_blob(&pool, org.id, &sha, 1, &sha).await?;
        let item = create_item(&pool, org.id, project.id, None, "PJ-1", "", "BE", None).await?;
        let file = ensure_file(&pool, item.id, "p.scdesign", "application/octet-stream").await?;
        let v = create_version(&pool, file.id, blob.id, editor.id, "", None, "", false).await?;
        let source = VersionSource {
            item_id: item.id,
            filename: "p.scdesign".into(),
            seq: v.seq,
            native_format: String::new(),
        };
        let first = queue_preview_render(&pool, org.id, v.id, &source).await?;
        assert_eq!(first.kind, "preview.render");
        assert_eq!(first.progress, None, "queued work has no progress yet");
        assert_eq!(first.progress_note, "");
        let again = queue_preview_render(&pool, org.id, v.id, &source).await?;
        assert_eq!(
            again.id, first.id,
            "a queued preview is reused, read back with every column"
        );
        // Items first: their versions point at the org's user.
        for sql in [
            "DELETE FROM items WHERE org_id = $1",
            "DELETE FROM file_blobs WHERE org_id = $1",
            "DELETE FROM organizations WHERE id = $1",
        ] {
            sqlx::query(sql).bind(org.id).execute(&pool).await?;
        }
        Ok(())
    }

    #[test]
    fn changed_values_names_each_part_and_property_that_differs() {
        use serde_json::json;
        let before = json!({
            "part_number": "SN-1",
            "description": "Panel",
            "properties": [
                { "key": "material", "value_type": "text", "value": "oak" },
                { "key": "gone", "value_type": "text", "value": "x" },
                { "key": "unit", "value_type": "text", "value": "mm" },
            ],
        });
        assert_eq!(changed_values(&before, &before), Vec::<String>::new());
        let described = json!({
            "part_number": "SN-1",
            "description": "Door",
            "properties": before["properties"].clone(),
        });
        assert_eq!(changed_values(&before, &described), vec!["description"]);
        let after = json!({
            "part_number": "SN-2",
            "description": "Panel",
            "properties": [
                { "key": "material", "value_type": "text", "value": "oak" },
                { "key": "new", "value_type": "number", "value": 4 },
                { "key": "unit", "value_type": "number", "value": "mm" },
            ],
        });
        assert_eq!(
            changed_values(&before, &after),
            vec![
                "part number",
                "property gone",
                "property new",
                "property unit",
            ]
        );
    }

    #[test]
    fn document_pin_changes_names_what_changed_since_the_request() {
        let pin = |n: u128, seq: i32, role: &str, filename: &str| PinableDocument {
            document_id: Uuid::from_u128(n),
            part_number: format!("DOC-{n:06}"),
            role: role.to_string(),
            shared: false,
            filename: filename.to_string(),
            version_id: Uuid::from_u128(1000 + n),
            seq,
            sha256: format!("sha-{n}"),
        };
        let asked = vec![pin(1, 1, "datasheet", "ds.pdf"), pin(2, 3, "document", "draw.pdf")];
        assert!(document_pin_changes(&asked, &asked).is_empty());
        // A new version of the first document, the second one gone.
        let current = vec![PinableDocument {
            version_id: Uuid::from_u128(2001),
            seq: 2,
            ..asked[0].clone()
        }];
        assert_eq!(
            document_pin_changes(&asked, &current),
            vec![
                "ds.pdf checked in as v2 after the request",
                "draw.pdf removed"
            ]
        );
        // A changed role, and a document added (named by its part number when it has no file).
        let current2 = vec![
            PinableDocument {
                role: "drawing".to_string(),
                ..asked[0].clone()
            },
            asked[1].clone(),
            pin(3, 1, "document", ""),
        ];
        assert_eq!(
            document_pin_changes(&asked, &current2),
            vec!["ds.pdf role changed", "DOC-000003 added"]
        );
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn release_snapshot_keeps_the_values_of_each_release()
    -> Result<(), Box<dyn std::error::Error>> {
        use serde_json::json;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("snapshot-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "s@test.invalid", "S", "editor", None).await?;
        let project = create_project(&pool, org.id, "S", "").await?;
        let item =
            create_item(&pool, org.id, project.id, None, "SN-1", "Panel", "BE", None).await?;
        let file = ensure_file(&pool, item.id, "s.scdesign", "application/octet-stream").await?;
        // Each version needs its own blob, with a 64-digit hex sha.
        let version = |n: u32| {
            let pool = pool.clone();
            let file_id = file.id;
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move {
                let blob = upload_blob(&pool, org.id, &sha, 1, &sha).await?;
                create_version(&pool, file_id, blob.id, editor.id, "", None, "", n > 1).await
            }
        };
        let v1 = version(1).await?;
        upsert_property(&pool, org.id, item.id, "material", "text", &json!("oak")).await?;
        let first = release_revision(
            &pool,
            org.id,
            item.id,
            None,
            v1.id,
            Some(editor.id),
            "",
            "alpha",
            ReleaseKind::Production,
        )
        .await?;
        assert_eq!(
            first.snapshot,
            Some(json!({
                "part_number": "SN-1",
                "description": "Panel",
                "properties": [{ "key": "material", "value_type": "text", "value": "oak" }],
            }))
        );
        upsert_property(&pool, org.id, item.id, "material", "text", &json!("ash")).await?;
        let revisions = list_revisions(&pool, item.id).await?;
        let kept = revisions
            .iter()
            .find(|r| r.id == first.id)
            .ok_or("first revision")?;
        assert_eq!(
            kept.snapshot
                .as_ref()
                .map(|s| s["properties"][0]["value"].clone()),
            Some(json!("oak"))
        );
        sqlx::query("UPDATE file_revisions SET snapshot = NULL WHERE id = $1")
            .bind(first.id)
            .execute(&pool)
            .await?;
        let revisions = list_revisions(&pool, item.id).await?;
        let old = revisions
            .iter()
            .find(|r| r.id == first.id)
            .ok_or("first revision")?;
        assert!(
            old.snapshot.is_none(),
            "a release made before snapshots keeps none"
        );

        // Approval: the request stores the values the approver sees.
        let v2 = version(2).await?;
        let ask = ReleaseAsk {
            version_id: v2.id,
            label: None,
            note: None,
            kind: ReleaseKind::Production,
        };
        let req = create_approval_request(&pool, org.id, item.id, Some(editor.id), &[], Some(&ask))
            .await?;
        let stored: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT release_snapshot FROM approval_requests WHERE id = $1")
                .bind(req.id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(
            stored.as_ref().map(|s| s["properties"][0]["value"].clone()),
            Some(json!("ash"))
        );
        upsert_property(&pool, org.id, item.id, "material", "text", &json!("walnut")).await?;
        let refused =
            decide_approval_request(&pool, org.id, req.id, editor.id, true, "approve", "").await;
        assert!(refused.is_err(), "approve with changed values must refuse");
        let err = refused.err().ok_or("no error")?;
        assert!(
            matches!(
                err,
                PdmError::ConflictBecause {
                    reason: "release_values_changed",
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("property material"), "{err}");
        let status: String =
            sqlx::query_scalar("SELECT status FROM approval_requests WHERE id = $1")
                .bind(req.id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(status, "pending");
        let lifecycle: String =
            sqlx::query_scalar("SELECT lifecycle_state FROM items WHERE id = $1")
                .bind(item.id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(lifecycle, "in_review");
        upsert_property(&pool, org.id, item.id, "material", "text", &json!("ash")).await?;
        let outcome =
            decide_approval_request(&pool, org.id, req.id, editor.id, true, "approve", "").await?;
        let (released, _) = outcome.released.ok_or("released")?;
        assert_eq!(released.snapshot, stored);

        // A request made before snapshots releases the values at approval.
        let v3 = version(3).await?;
        let ask = ReleaseAsk {
            version_id: v3.id,
            label: None,
            note: None,
            kind: ReleaseKind::Production,
        };
        let old_req =
            create_approval_request(&pool, org.id, item.id, Some(editor.id), &[], Some(&ask))
                .await?;
        sqlx::query("UPDATE approval_requests SET release_snapshot = NULL WHERE id = $1")
            .bind(old_req.id)
            .execute(&pool)
            .await?;
        upsert_property(&pool, org.id, item.id, "material", "text", &json!("elm")).await?;
        let outcome =
            decide_approval_request(&pool, org.id, old_req.id, editor.id, true, "approve", "")
                .await?;
        let (released, _) = outcome.released.ok_or("released")?;
        assert_eq!(
            released
                .snapshot
                .as_ref()
                .map(|s| s["properties"][0]["value"].clone()),
            Some(json!("elm"))
        );

        // A plain request stores a snapshot too.
        let plain =
            create_approval_request(&pool, org.id, item.id, Some(editor.id), &[], None).await?;
        let plain_snapshot: Option<serde_json::Value> =
            sqlx::query_scalar("SELECT release_snapshot FROM approval_requests WHERE id = $1")
                .bind(plain.id)
                .fetch_one(&pool)
                .await?;
        assert!(
            plain_snapshot.is_some(),
            "a plain request stores its item's values"
        );
        decide_approval_request(&pool, org.id, plain.id, editor.id, true, "reject", "").await?;

        for sql in [
            "DELETE FROM items WHERE org_id = $1",
            "DELETE FROM file_blobs WHERE org_id = $1",
            "DELETE FROM organizations WHERE id = $1",
        ] {
            sqlx::query(sql).bind(org.id).execute(&pool).await?;
        }
        Ok(())
    }

    fn feed_release_for_bom(bom_recorded_at: Option<DateTime<Utc>>) -> FeedRelease {
        FeedRelease {
            revision_id: Uuid::new_v4(),
            item_id: Uuid::new_v4(),
            label: "A".into(),
            kind: "production".into(),
            released_at: Utc::now(),
            release_note: String::new(),
            snapshot: None,
            part_number: "FD-1".into(),
            lifecycle_state: "active".into(),
            released_by: None,
            released_by_name: None,
            approved_by: None,
            approved_by_name: None,
            version_id: Uuid::new_v4(),
            version_seq: 1,
            sha256: "0".repeat(64),
            size_bytes: 1,
            filename: "f.scdesign".into(),
            mime_type: "application/octet-stream".into(),
            state: "current".into(),
            bom_recorded_at,
            bom_source: bom_recorded_at.map(|_| "release".to_string()),
            bom_parts: 2,
            bom_drawings: 1,
            bom_unresolved: 3,
            bom_unreleased: 1,
            drawings_count: 0,
            drawings_job_status: None,
            external_ids: serde_json::json!({}),
        }
    }

    #[test]
    fn feed_entry_bom_is_null_without_a_recorded_bom() {
        let json = feed_entry_json(&feed_release_for_bom(None));
        assert!(json["bom"].is_null(), "{json}");
    }

    #[test]
    fn feed_entry_bom_carries_counts_source_and_url() {
        let r = feed_release_for_bom(Some(Utc::now()));
        let json = feed_entry_json(&r);
        let bom = &json["bom"];
        assert_eq!(bom["parts"], serde_json::json!(2));
        assert_eq!(bom["drawings"], serde_json::json!(1));
        assert_eq!(bom["unresolved"], serde_json::json!(3));
        assert_eq!(bom["unreleased"], serde_json::json!(1));
        assert_eq!(bom["source"], serde_json::json!("release"));
        assert!(bom["recorded_at"].is_string(), "{bom}");
        assert_eq!(bom["url"], serde_json::json!(format!("/releases/{}/bom", r.revision_id)));
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn release_feed_holds_back_recent_releases_and_state_is_per_kind()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("feed-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "f@test.invalid", "F", "editor", None).await?;
        let project = create_project(&pool, org.id, "F", "").await?;
        let item = create_item(&pool, org.id, project.id, None, "FD-1", "Feed", "BE", None).await?;
        let file = ensure_file(&pool, item.id, "f.scdesign", "application/octet-stream").await?;
        // Each version needs its own blob, with a 64-digit hex sha.
        let version = |n: u32| {
            let pool = pool.clone();
            let file_id = file.id;
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move {
                let blob = upload_blob(&pool, org.id, &sha, 1, &sha).await?;
                create_version(&pool, file_id, blob.id, editor.id, "", None, "", n > 1).await
            }
        };
        let v1 = version(1).await?;
        let first = release_revision(
            &pool,
            org.id,
            item.id,
            None,
            v1.id,
            Some(editor.id),
            "",
            "alpha",
            ReleaseKind::Production,
        )
        .await?;

        // The feed holds a release back while it is newer than the safety window: a release
        // that commits late can then never sort before a cursor the consumer already holds.
        let held = list_release_feed(&pool, org.id, None, 500, 3600).await?;
        assert!(held.is_empty(), "a just-made release is held back: {held:?}");
        let open = list_release_feed(&pool, org.id, None, 500, 0).await?;
        assert_eq!(open.len(), 1, "with no hold-back the release shows: {open:?}");
        assert_eq!(open[0].revision_id, first.id);
        assert_eq!(open[0].state, "current");

        // A preliminary release of a newer version does not supersede the production release:
        // the state compares within a kind. A newer production release still supersedes it.
        let v2 = version(2).await?;
        let pre = release_revision(
            &pool,
            org.id,
            item.id,
            None,
            v2.id,
            Some(editor.id),
            "",
            "alpha",
            ReleaseKind::Preliminary,
        )
        .await?;
        let both = list_release_feed(&pool, org.id, None, 500, 0).await?;
        assert_eq!(both.len(), 2, "{both:?}");
        let state_of = |id: Uuid| {
            both.iter()
                .find(|r| r.revision_id == id)
                .map(|r| r.state.clone())
                .ok_or(format!("{id} is in the feed"))
        };
        assert_eq!(state_of(first.id)?, "current", "P1 does not supersede A");
        assert_eq!(state_of(pre.id)?, "current");
        let second = release_revision(
            &pool,
            org.id,
            item.id,
            None,
            v2.id,
            Some(editor.id),
            "",
            "alpha",
            ReleaseKind::Production,
        )
        .await?;
        let three = list_release_feed(&pool, org.id, None, 500, 0).await?;
        assert_eq!(three.len(), 3, "{three:?}");
        let state_of = |id: Uuid| {
            three
                .iter()
                .find(|r| r.revision_id == id)
                .map(|r| r.state.clone())
                .ok_or(format!("{id} is in the feed"))
        };
        assert_eq!(state_of(first.id)?, "superseded");
        assert_eq!(state_of(second.id)?, "current");
        assert_eq!(state_of(pre.id)?, "current", "B does not supersede P1");

        for sql in [
            "DELETE FROM items WHERE org_id = $1",
            "DELETE FROM file_blobs WHERE org_id = $1",
            "DELETE FROM organizations WHERE id = $1",
        ] {
            sqlx::query(sql).bind(org.id).execute(&pool).await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn superseded_release_stays_within_a_kind() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("supersede-{stamp}")).await?;
        let other = create_org(&pool, &format!("supersede-other-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "s@test.invalid", "S", "editor", None).await?;
        let project = create_project(&pool, org.id, "S", "").await?;
        let item =
            create_item(&pool, org.id, project.id, None, "SU-1", "Supersede", "BE", None).await?;
        let file = ensure_file(&pool, item.id, "s.scdesign", "application/octet-stream").await?;
        // Each version needs its own blob, with a 64-digit hex sha.
        let version = |n: u32| {
            let pool = pool.clone();
            let file_id = file.id;
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move {
                let blob = upload_blob(&pool, org.id, &sha, 1, &sha).await?;
                create_version(&pool, file_id, blob.id, editor.id, "", None, "", n > 1).await
            }
        };
        let v1 = version(1).await?;
        let v2 = version(2).await?;
        // The order alternates the kinds: P1 (v1), A (v1), P2 (v2), B (v2).
        let (org_id, item_id, editor_id) = (org.id, item.id, editor.id);
        let release = |version_id: Uuid, kind: ReleaseKind| {
            let pool = pool.clone();
            async move {
                release_revision(
                    &pool,
                    org_id,
                    item_id,
                    None,
                    version_id,
                    Some(editor_id),
                    "",
                    "alpha",
                    kind,
                )
                .await
            }
        };
        let p1 = release(v1.id, ReleaseKind::Preliminary).await?;
        let a = release(v1.id, ReleaseKind::Production).await?;
        let p2 = release(v2.id, ReleaseKind::Preliminary).await?;
        let b = release(v2.id, ReleaseKind::Production).await?;

        let mut conn = pool.acquire().await?;
        assert_eq!(superseded_release_in(&mut conn, org.id, p1.id).await?, None);
        assert_eq!(superseded_release_in(&mut conn, org.id, a.id).await?, None);
        assert_eq!(superseded_release_in(&mut conn, org.id, p2.id).await?, Some(p1.id));
        assert_eq!(superseded_release_in(&mut conn, org.id, b.id).await?, Some(a.id));
        assert_eq!(superseded_release_in(&mut conn, other.id, b.id).await?, None);

        let feed = list_item_release_feed_in(&mut conn, org.id, item.id).await?;
        let ids: Vec<Uuid> = feed.iter().map(|r| r.revision_id).collect();
        assert_eq!(ids, vec![p1.id, a.id, p2.id, b.id], "{feed:?}");
        let state_b = get_release_feed_in(&mut conn, org.id, b.id)
            .await?
            .ok_or("B is in the feed")?;
        assert_eq!(state_b.state, "current");
        let state_a = get_release_feed_in(&mut conn, org.id, a.id)
            .await?
            .ok_or("A is in the feed")?;
        assert_eq!(state_a.state, "superseded");

        let json = feed_entry_json(&state_b);
        assert_eq!(json["id"], serde_json::json!(b.id));
        assert_eq!(json["label"], serde_json::json!(state_b.label));
        assert_eq!(json["kind"], serde_json::json!(state_b.kind));
        assert_eq!(json["version"]["sha256"], serde_json::json!(state_b.sha256));
        drop(conn);

        for sql in [
            "DELETE FROM items WHERE org_id = $1",
            "DELETE FROM file_blobs WHERE org_id = $1",
            "DELETE FROM organizations WHERE id = $1",
        ] {
            sqlx::query(sql).bind(org.id).execute(&pool).await?;
        }
        sqlx::query("DELETE FROM organizations WHERE id = $1")
            .bind(other.id)
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn release_request_pins_the_documents_the_approver_saw()
    -> Result<(), Box<dyn std::error::Error>> {
        use serde_json::json;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("docpin-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "dp@test.invalid", "DP", "editor", None).await?;
        let project = create_project(&pool, org.id, "DP", "").await?;
        let part = create_item(&pool, org.id, project.id, None, "DP-1", "Part", "BE", None).await?;
        // Each version gets its own blob, with a 64-digit hex sha.
        let sha = |n: u32| format!("{}{:032}", stamp.simple(), n);
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = sha(n);
            async move { upload_blob(&pool, org.id, &sha, 1, &sha).await.map(|b| b.id) }
        };

        // The part's design file at v1, and one document the part owns, at v1.
        let part_file = ensure_file(&pool, part.id, "part.step", "application/octet-stream").await?;
        let part_v1 =
            create_version(&pool, part_file.id, blob(0).await?, editor.id, "", None, "", false)
                .await?;
        let doc = create_owned_document(
            &pool,
            org.id,
            part.id,
            editor.id,
            "DPD-000001",
            "Datasheet",
            "DOC",
            "ds.pdf",
            "application/pdf",
            blob(1).await?,
        )
        .await?;
        let (doc_file,): (Uuid,) =
            sqlx::query_as("SELECT id FROM files WHERE item_id = $1")
                .bind(doc.document_id)
                .fetch_one(&pool)
                .await?;
        let (doc_v1,): (Uuid,) = sqlx::query_as(
            "SELECT id FROM file_versions WHERE file_id = $1 ORDER BY seq DESC LIMIT 1",
        )
        .bind(doc_file)
        .fetch_one(&pool)
        .await?;

        // The request stores the documents the release would pin, at the versions it saw.
        let ask = ReleaseAsk {
            version_id: part_v1.id,
            label: None,
            note: None,
            kind: ReleaseKind::Production,
        };
        let req =
            create_approval_request(&pool, org.id, part.id, Some(editor.id), &[editor.id], Some(&ask))
                .await?;
        let stored: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT release_documents FROM approval_requests WHERE id = $1",
        )
        .bind(req.id)
        .fetch_one(&pool)
        .await?;
        let stored = stored.ok_or("the request stores the documents")?;
        assert_eq!(stored.as_array().map(Vec::len), Some(1), "{stored}");
        assert_eq!(stored[0]["document_id"], json!(doc.document_id.to_string()));
        assert_eq!(stored[0]["version_id"], json!(doc_v1.to_string()));
        // The approver's list carries them too.
        let listed = list_approval_requests(&pool, org.id, Some("pending"), None, 1, 50).await?;
        let row = listed.items.iter().find(|a| a.id == req.id).ok_or("listed request")?;
        assert_eq!(
            row.release_documents.as_ref().map(|d| d.as_array().map(Vec::len)),
            Some(Some(1)),
            "the approval list shows what the request pins: {row:?}"
        );

        // A document checked in after the request refuses the approve.
        create_version(&pool, doc_file, blob(2).await?, editor.id, "", None, "", true).await?;
        let refused =
            decide_approval_request(&pool, org.id, req.id, editor.id, true, "approve", "").await;
        let err = refused.err().ok_or("approve after a document change must refuse")?;
        assert!(
            matches!(
                err,
                PdmError::ConflictBecause {
                    reason: "release_documents_changed",
                    ..
                }
            ),
            "{err:?}"
        );
        assert!(err.to_string().contains("ds.pdf"), "{err}");
        let status: String = sqlx::query_scalar("SELECT status FROM approval_requests WHERE id = $1")
            .bind(req.id)
            .fetch_one(&pool)
            .await?;
        assert_eq!(status, "pending", "the request stays pending after the refusal");

        // Rejecting it and asking again approves: the new request pins the new head.
        decide_approval_request(&pool, org.id, req.id, editor.id, true, "reject", "").await?;
        let req2 =
            create_approval_request(&pool, org.id, part.id, Some(editor.id), &[editor.id], Some(&ask))
                .await?;
        let outcome =
            decide_approval_request(&pool, org.id, req2.id, editor.id, true, "approve", "").await?;
        let (revision, _) = outcome.released.ok_or("released")?;
        let pinned = revision_documents(&pool, org.id, part.id).await?;
        let pin = pinned
            .iter()
            .find(|d| d.revision_id == revision.id)
            .ok_or("the revision pins the document")?;
        assert_eq!(pin.document_id, doc.document_id);
        assert_eq!(pin.seq, 2, "the approval pins the document's head at approval");

        // A request made before part documents (no stored documents) pins at approval.
        let part_v2 =
            create_version(&pool, part_file.id, blob(3).await?, editor.id, "", None, "", true)
                .await?;
        let ask2 = ReleaseAsk {
            version_id: part_v2.id,
            label: None,
            note: None,
            kind: ReleaseKind::Production,
        };
        let req3 =
            create_approval_request(&pool, org.id, part.id, Some(editor.id), &[editor.id], Some(&ask2))
                .await?;
        sqlx::query("UPDATE approval_requests SET release_documents = NULL WHERE id = $1")
            .bind(req3.id)
            .execute(&pool)
            .await?;
        create_version(&pool, doc_file, blob(4).await?, editor.id, "", None, "", true).await?;
        let outcome =
            decide_approval_request(&pool, org.id, req3.id, editor.id, true, "approve", "").await?;
        let (revision3, _) = outcome.released.ok_or("released")?;
        let pinned = revision_documents(&pool, org.id, part.id).await?;
        let pin = pinned
            .iter()
            .find(|d| d.revision_id == revision3.id)
            .ok_or("the legacy request pins too")?;
        assert_eq!(pin.seq, 3, "a request from before part documents pins at approval");

        for sql in [
            "DELETE FROM items WHERE org_id = $1",
            "DELETE FROM file_blobs WHERE org_id = $1",
            "DELETE FROM organizations WHERE id = $1",
        ] {
            sqlx::query(sql).bind(org.id).execute(&pool).await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn part_documents_archive_nesting_and_moves()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("docrules-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "dr@test.invalid", "DR", "editor", None).await?;
        let project = create_project(&pool, org.id, "DR", "").await?;
        let part = create_item(&pool, org.id, project.id, None, "DR-1", "Part", "BE", None).await?;
        let elsewhere = create_folder(&pool, org.id, project.id, None, "Elsewhere").await?;
        let sha = |n: u32| format!("{}{:032}", stamp.simple(), n);
        let blob_id = |n: u32| {
            let pool = pool.clone();
            let sha = sha(n);
            async move { upload_blob(&pool, org.id, &sha, 1, &sha).await.map(|b| b.id) }
        };
        let doc = create_owned_document(
            &pool,
            org.id,
            part.id,
            editor.id,
            "DRD-000001",
            "Datasheet",
            "DOC",
            "ds.pdf",
            "application/pdf",
            blob_id(1).await?,
        )
        .await?;

        // A document cannot own a document, and cannot link one either.
        let nested = create_owned_document(
            &pool,
            org.id,
            doc.document_id,
            editor.id,
            "DRD-000002",
            "",
            "DOC",
            "x.pdf",
            "application/pdf",
            blob_id(1).await?,
        )
        .await;
        assert!(
            matches!(nested, Err(PdmError::Validation(_))),
            "a document cannot own a document: {nested:?}"
        );
        let shared =
            create_item(&pool, org.id, project.id, None, "DRS-1", "Shared", "BE", None).await?;
        let linked =
            link_document(&pool, org.id, doc.document_id, shared.id, "x", editor.id).await;
        assert!(
            matches!(linked, Err(PdmError::Validation(_))),
            "a document cannot link a document: {linked:?}"
        );

        // A move takes the part's owned documents with it.
        update_item(&pool, part.id, org.id, None, None, Some(Some(elsewhere.id)), None).await?;
        let moved = get_item(&pool, doc.document_id, org.id).await?.ok_or("the document")?;
        assert_eq!(
            moved.folder_id,
            Some(elsewhere.id),
            "the owned document moved with the part"
        );

        // An archived document is out of the file list and out of the pins, but the part can
        // still delete it.
        archive_item(&pool, org.id, doc.document_id).await?;
        assert!(
            list_part_documents(&pool, org.id, part.id).await?.is_empty(),
            "an archived document is hidden from the file list"
        );
        let mut conn = pool.acquire().await?;
        assert!(
            pinable_documents(&mut conn, org.id, part.id).await?.is_empty(),
            "an archived document is not pinned"
        );
        let record = owned_document_record(&pool, org.id, part.id, doc.document_id)
            .await?
            .ok_or("the archived document is still the part's")?;
        assert_eq!(record.0, "DRD-000001");
        assert_eq!(record.1, "ds.pdf");

        // A release of the part pins nothing while its only document is archived.
        let part_file = ensure_file(&pool, part.id, "part.step", "application/octet-stream").await?;
        let part_v1 =
            create_version(&pool, part_file.id, blob_id(2).await?, editor.id, "", None, "", false)
                .await?;
        release_revision(
            &pool,
            org.id,
            part.id,
            None,
            part_v1.id,
            Some(editor.id),
            "",
            "alpha",
            ReleaseKind::Production,
        )
        .await?;
        assert!(
            revision_documents(&pool, org.id, part.id).await?.is_empty(),
            "the archived document is not pinned by the release"
        );
        delete_item(&pool, org.id, doc.document_id).await?;

        for sql in [
            "DELETE FROM items WHERE org_id = $1",
            "DELETE FROM file_blobs WHERE org_id = $1",
            "DELETE FROM organizations WHERE id = $1",
        ] {
            sqlx::query(sql).bind(org.id).execute(&pool).await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn preliminary_releases_take_p_labels_and_keep_the_item_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("prelim-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "p@test.invalid", "P", "editor", None).await?;
        let project = create_project(&pool, org.id, "P", "").await?;
        let mime = "application/octet-stream";
        let prod = ReleaseKind::Production;
        let pre = ReleaseKind::Preliminary;

        async fn lifecycle(pool: &PgPool, item: Uuid) -> Result<String, sqlx::Error> {
            sqlx::query_scalar("SELECT lifecycle_state FROM items WHERE id = $1")
                .bind(item)
                .fetch_one(pool)
                .await
        }
        async fn new_item(
            pool: &PgPool,
            org: Uuid,
            project: Uuid,
            part: &str,
            mime: &str,
        ) -> Result<(Uuid, Uuid), PdmError> {
            let item = create_item(pool, org, project, None, part, "", "BE", None).await?;
            // One project: each item needs its own file name (the path key is unique).
            let file = ensure_file(pool, item.id, &format!("{part}.step"), mime).await?;
            Ok((item.id, file.id))
        }
        // Each version gets its own blob, with a 64-digit hex sha.
        async fn version(
            pool: &PgPool,
            org: Uuid,
            file: Uuid,
            editor: Uuid,
            prev: Option<Uuid>,
        ) -> Result<Uuid, PdmError> {
            let sha = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            let blob = upload_blob(pool, org, &sha, 1, &sha).await?;
            Ok(create_version(pool, file, blob.id, editor, "", prev, "", false)
                .await?
                .id)
        }
        let org_id = org.id;
        let release = |item: Uuid, label: Option<&'static str>, v: Uuid, kind: ReleaseKind| {
            let pool = pool.clone();
            async move {
                release_revision(&pool, org_id, item, label, v, None, "", "alpha", kind).await
            }
        };

        // 1. Labels and state, no approval.
        let (item, file) = new_item(&pool, org.id, project.id, "PR-1", mime).await?;
        assert_eq!(lifecycle(&pool, item).await?, "wip");
        let v1 = version(&pool, org.id, file, editor.id, None).await?;
        let v2 = version(&pool, org.id, file, editor.id, Some(v1)).await?;
        let v3 = version(&pool, org.id, file, editor.id, Some(v2)).await?;
        assert_eq!(release(item, None, v1, pre).await?.label, "P1");
        assert_eq!(lifecycle(&pool, item).await?, "wip");
        assert_eq!(release(item, None, v2, pre).await?.label, "P2");
        let promoted = release(item, None, v2, prod).await?;
        assert_eq!((promoted.label.as_str(), promoted.kind.as_str()), ("A", "production"));
        assert_eq!(lifecycle(&pool, item).await?, "released");
        assert_eq!(release(item, None, v3, pre).await?.label, "P3");
        assert_eq!(lifecycle(&pool, item).await?, "released");
        assert_eq!(release(item, None, v3, prod).await?.label, "B");
        let revisions = list_revisions(&pool, item).await?;
        let kinds: Vec<&str> = revisions.iter().map(|r| r.kind.as_str()).collect();
        assert_eq!(
            kinds,
            ["preliminary", "preliminary", "production", "preliminary", "production"]
        );
        assert_eq!(next_revision_label(&pool, org_id, item, prod).await?, "C");
        assert_eq!(next_revision_label(&pool, org_id, item, pre).await?, "P4");

        // 2. The second-label rule. v4 has only a preliminary release, and v2 and v3 have
        // production releases.
        let v4 = version(&pool, org.id, file, editor.id, Some(v3)).await?;
        assert_eq!(release(item, None, v4, pre).await?.label, "P4");
        let r = release(item, None, v4, pre).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("already has preliminary release")),
            "{r:?}"
        );
        let r = release(item, None, v2, pre).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("already released as revision")),
            "{r:?}"
        );
        let r = release(item, None, v3, prod).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("already released as revision")),
            "{r:?}"
        );
        assert_eq!(release(item, None, v4, prod).await?.label, "C");
        let r = release(item, None, v1, prod).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("is newer than v1")),
            "{r:?}"
        );
        let r = release(item, None, v1, pre).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("already has preliminary release")),
            "{r:?}"
        );
        let older = ReleaseAsk {
            version_id: v1,
            label: None,
            note: None,
            kind: prod,
        };
        let r = create_approval_request(&pool, org.id, item, None, &[], Some(&older)).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("is newer than v1")),
            "{r:?}"
        );

        // 3. Readers give production releases only.
        let (item2, file2) = new_item(&pool, org.id, project.id, "PR-2", mime).await?;
        let w1 = version(&pool, org.id, file2, editor.id, None).await?;
        let w2 = version(&pool, org.id, file2, editor.id, Some(w1)).await?;
        assert_eq!(release(item2, None, w1, pre).await?.label, "P1");
        async fn readers(
            pool: &PgPool,
            org: Uuid,
            project: Uuid,
            item: Uuid,
        ) -> Result<(Option<String>, Option<String>, Option<String>), Box<dyn std::error::Error>>
        {
            let summary = get_item_summary(pool, item, org).await?.ok_or("summary")?;
            let releases = list_project_releases(pool, org, project, false).await?;
            let listed = releases.iter().find(|r| r.item_id == item);
            let flat = list_flat_patterns(pool, org, &[item]).await?;
            Ok((
                summary.latest_revision,
                listed.map(|r| r.label.clone()),
                flat[0].revision.clone(),
            ))
        }
        let (latest, listed, flat) = readers(&pool, org.id, project.id, item2).await?;
        assert_eq!((latest, listed, flat), (None, None, None));
        assert_eq!(release(item2, None, w1, prod).await?.label, "A");
        let (latest, listed, flat) = readers(&pool, org.id, project.id, item2).await?;
        assert_eq!(
            (latest.as_deref(), listed.as_deref(), flat.as_deref()),
            (Some("A"), Some("A"), Some("A"))
        );
        assert_eq!(release(item2, None, w2, pre).await?.label, "P2");
        let (latest, listed, flat) = readers(&pool, org.id, project.id, item2).await?;
        assert_eq!(
            (latest.as_deref(), listed.as_deref(), flat.as_deref()),
            (Some("A"), Some("A"), Some("A"))
        );

        // 4. A preliminary request, approved.
        let (item3, file3) = new_item(&pool, org.id, project.id, "PR-3", mime).await?;
        let x1 = version(&pool, org.id, file3, editor.id, None).await?;
        let ask = ReleaseAsk {
            version_id: x1,
            label: None,
            note: None,
            kind: pre,
        };
        let req = create_approval_request(&pool, org.id, item3, None, &[], Some(&ask)).await?;
        assert_eq!(lifecycle(&pool, item3).await?, "in_review");
        let kinds: (String, Option<String>) = sqlx::query_as(
            "SELECT release_kind, item_state_before FROM approval_requests WHERE id = $1",
        )
        .bind(req.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(kinds, ("preliminary".to_string(), Some("wip".to_string())));
        let out =
            decide_approval_request(&pool, org.id, req.id, editor.id, true, "approve", "").await?;
        let (rev, _) = out.released.ok_or("no revision")?;
        assert_eq!((rev.kind.as_str(), rev.label.as_str()), ("preliminary", "P1"));
        assert_eq!(lifecycle(&pool, item3).await?, "wip");

        // 5. A preliminary request on an item with a production release, rejected.
        let (item4, file4) = new_item(&pool, org.id, project.id, "PR-4", mime).await?;
        let y1 = version(&pool, org.id, file4, editor.id, None).await?;
        let y2 = version(&pool, org.id, file4, editor.id, Some(y1)).await?;
        release(item4, None, y1, prod).await?;
        assert_eq!(lifecycle(&pool, item4).await?, "released");
        let ask = ReleaseAsk {
            version_id: y2,
            label: None,
            note: None,
            kind: pre,
        };
        let req = create_approval_request(&pool, org.id, item4, None, &[], Some(&ask)).await?;
        assert_eq!(lifecycle(&pool, item4).await?, "in_review");
        decide_approval_request(&pool, org.id, req.id, editor.id, true, "reject", "").await?;
        assert_eq!(lifecycle(&pool, item4).await?, "released");

        // 6a. A preliminary request decided first, then a production request.
        let (item5, file5) = new_item(&pool, org.id, project.id, "PR-5", mime).await?;
        let z1 = version(&pool, org.id, file5, editor.id, None).await?;
        let z2 = version(&pool, org.id, file5, editor.id, Some(z1)).await?;
        let prod_ask = ReleaseAsk {
            version_id: z1,
            label: None,
            note: None,
            kind: prod,
        };
        let pre_ask = ReleaseAsk {
            version_id: z2,
            label: None,
            note: None,
            kind: pre,
        };
        let prod_req =
            create_approval_request(&pool, org.id, item5, None, &[], Some(&prod_ask)).await?;
        let pre_req =
            create_approval_request(&pool, org.id, item5, None, &[], Some(&pre_ask)).await?;
        decide_approval_request(&pool, org.id, pre_req.id, editor.id, true, "approve", "").await?;
        assert_eq!(lifecycle(&pool, item5).await?, "in_review");
        decide_approval_request(&pool, org.id, prod_req.id, editor.id, true, "approve", "").await?;
        assert_eq!(lifecycle(&pool, item5).await?, "released");

        // 6b. A production request decided first, then a preliminary request is rejected.
        let (item6, file6) = new_item(&pool, org.id, project.id, "PR-6", mime).await?;
        let q1 = version(&pool, org.id, file6, editor.id, None).await?;
        let q2 = version(&pool, org.id, file6, editor.id, Some(q1)).await?;
        let prod_ask = ReleaseAsk {
            version_id: q1,
            label: None,
            note: None,
            kind: prod,
        };
        let pre_ask = ReleaseAsk {
            version_id: q2,
            label: None,
            note: None,
            kind: pre,
        };
        let prod_req =
            create_approval_request(&pool, org.id, item6, None, &[], Some(&prod_ask)).await?;
        let pre_req =
            create_approval_request(&pool, org.id, item6, None, &[], Some(&pre_ask)).await?;
        decide_approval_request(&pool, org.id, prod_req.id, editor.id, true, "approve", "").await?;
        assert_eq!(lifecycle(&pool, item6).await?, "released");
        decide_approval_request(&pool, org.id, pre_req.id, editor.id, true, "reject", "").await?;
        assert_eq!(lifecycle(&pool, item6).await?, "released");

        // 6c. Two preliminary requests. The second stores the state of the first.
        let (item7, file7) = new_item(&pool, org.id, project.id, "PR-7", mime).await?;
        let s1 = version(&pool, org.id, file7, editor.id, None).await?;
        let s2 = version(&pool, org.id, file7, editor.id, Some(s1)).await?;
        let ask1 = ReleaseAsk {
            version_id: s1,
            label: None,
            note: None,
            kind: pre,
        };
        let ask2 = ReleaseAsk {
            version_id: s2,
            label: None,
            note: None,
            kind: pre,
        };
        let first = create_approval_request(&pool, org.id, item7, None, &[], Some(&ask1)).await?;
        let second = create_approval_request(&pool, org.id, item7, None, &[], Some(&ask2)).await?;
        let stored: Option<String> =
            sqlx::query_scalar("SELECT item_state_before FROM approval_requests WHERE id = $1")
                .bind(second.id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(stored.as_deref(), Some("wip"));
        decide_approval_request(&pool, org.id, first.id, editor.id, true, "reject", "").await?;
        assert_eq!(lifecycle(&pool, item7).await?, "in_review");
        decide_approval_request(&pool, org.id, second.id, editor.id, true, "reject", "").await?;
        assert_eq!(lifecycle(&pool, item7).await?, "wip");

        // 7. A production request for a version that has a preliminary release.
        let (item8, file8) = new_item(&pool, org.id, project.id, "PR-8", mime).await?;
        let t1 = version(&pool, org.id, file8, editor.id, None).await?;
        let _t2 = version(&pool, org.id, file8, editor.id, Some(t1)).await?;
        assert_eq!(release(item8, None, t1, pre).await?.label, "P1");
        let ask = ReleaseAsk {
            version_id: t1,
            label: None,
            note: None,
            kind: prod,
        };
        let req = create_approval_request(&pool, org.id, item8, None, &[], Some(&ask)).await?;
        let out =
            decide_approval_request(&pool, org.id, req.id, editor.id, true, "approve", "").await?;
        let (rev, _) = out.released.ok_or("no revision")?;
        assert_eq!((rev.kind.as_str(), rev.label.as_str()), ("production", "A"));
        assert_eq!(lifecycle(&pool, item8).await?, "released");

        // 8. An older pending production request is refused once a newer version is released.
        let (item9, file9) = new_item(&pool, org.id, project.id, "PR-9", mime).await?;
        let u1 = version(&pool, org.id, file9, editor.id, None).await?;
        let u2 = version(&pool, org.id, file9, editor.id, Some(u1)).await?;
        let ask_u1 = ReleaseAsk {
            version_id: u1,
            label: None,
            note: None,
            kind: prod,
        };
        let ask_u2 = ReleaseAsk {
            version_id: u2,
            label: None,
            note: None,
            kind: prod,
        };
        let r1 = create_approval_request(&pool, org.id, item9, None, &[], Some(&ask_u1)).await?;
        let r2 = create_approval_request(&pool, org.id, item9, None, &[], Some(&ask_u2)).await?;
        let out =
            decide_approval_request(&pool, org.id, r2.id, editor.id, true, "approve", "").await?;
        let (rev, _) = out.released.ok_or("no revision")?;
        assert_eq!((rev.label.as_str(), rev.version_id), ("A", u2));
        assert_eq!(lifecycle(&pool, item9).await?, "released");
        let r = decide_approval_request(&pool, org.id, r1.id, editor.id, true, "approve", "").await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m))
                if m.contains("is newer than v1") && m.contains("Reject this request")),
            "{r:?}"
        );
        let status: String = sqlx::query_scalar("SELECT status FROM approval_requests WHERE id = $1")
            .bind(r1.id)
            .fetch_one(&pool)
            .await?;
        assert_eq!(status, "pending");
        decide_approval_request(&pool, org.id, r1.id, editor.id, true, "reject", "").await?;
        assert_eq!(lifecycle(&pool, item9).await?, "released");
        assert_eq!(list_revisions(&pool, item9).await?.len(), 1);

        // Items first: their versions, revisions and decisions point at the org's user.
        for sql in [
            "DELETE FROM items WHERE org_id = $1",
            "DELETE FROM file_blobs WHERE org_id = $1",
            "DELETE FROM organizations WHERE id = $1",
        ] {
            sqlx::query(sql).bind(org.id).execute(&pool).await?;
        }
        Ok(())
    }

    #[test]
    fn audit_events_find_the_item_they_are_about() {
        let item = Uuid::new_v4();
        let other = Some(Uuid::new_v4());
        let names = serde_json::json!({ "item_id": item.to_string() });
        assert_eq!(audit_item_id("item", Some(item), None), Some(item));
        assert_eq!(
            audit_item_id("approval_request", other, Some(&names)),
            Some(item)
        );
        assert_eq!(audit_item_id("job", other, Some(&names)), None);
        let not_an_id = serde_json::json!({ "item_id": "nope" });
        assert_eq!(audit_item_id("project", other, Some(&not_an_id)), None);
        assert_eq!(audit_item_id("user", other, None), None);
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn audit_events_about_an_item_name_its_part() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let org = create_org(&pool, &format!("audit-pn-{}", Uuid::new_v4())).await?;
        let other = create_org(&pool, &format!("audit-pn-other-{}", Uuid::new_v4())).await?;
        let project = create_project(&pool, org.id, "Audit", "").await?;
        let item = create_item(&pool, org.id, project.id, None, "AU-1", "", "BE", None).await?;
        let other_project = create_project(&pool, other.id, "Audit", "").await?;
        let theirs = create_item(
            &pool,
            other.id,
            other_project.id,
            None,
            "AU-OTHER",
            "",
            "BE",
            None,
        )
        .await?;
        let part = |ev: &AuditEvent| {
            ev.detail
                .as_ref()
                .and_then(|d| d.get("part_number"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        let (p, o) = (&pool, org.id);
        let record = move |action: &'static str,
                           object_type: &'static str,
                           object_id: Uuid,
                           detail: Option<serde_json::Value>| {
            record_audit(p, o, None, "", action, object_type, Some(object_id), detail)
        };

        let ev = record("item.checkout", "item", item.id, None).await?;
        assert_eq!(
            part(&ev).as_deref(),
            Some("AU-1"),
            "an item event with no detail"
        );
        let ev = record(
            "item.checkin",
            "item",
            item.id,
            Some(serde_json::json!({ "version_seq": 1 })),
        )
        .await?;
        assert_eq!(part(&ev).as_deref(), Some("AU-1"));
        assert_eq!(
            ev.detail.as_ref().and_then(|d| d.get("version_seq")),
            Some(&serde_json::json!(1)),
            "the event keeps its own detail"
        );
        let ev = record(
            "item.deleted",
            "item",
            item.id,
            Some(serde_json::json!({ "part_number": "AU-OLD" })),
        )
        .await?;
        assert_eq!(
            part(&ev).as_deref(),
            Some("AU-OLD"),
            "a part number in the detail stays"
        );
        let ev = record(
            "approval.reject",
            "approval_request",
            Uuid::new_v4(),
            Some(serde_json::json!({ "item_id": item.id })),
        )
        .await?;
        assert_eq!(
            part(&ev).as_deref(),
            Some("AU-1"),
            "an approval names its item"
        );
        let ev = record(
            "approval.reject",
            "approval_request",
            Uuid::new_v4(),
            Some(serde_json::json!({ "item_id": theirs.id })),
        )
        .await?;
        assert_eq!(part(&ev), None, "another organization's item is not named");
        let ev = record("item.checkout", "item", Uuid::new_v4(), None).await?;
        assert_eq!(ev.detail, None, "no item, no part number");
        let ev = record(
            "item.updated",
            "item",
            item.id,
            Some(serde_json::json!(["a"])),
        )
        .await?;
        assert_eq!(
            ev.detail,
            Some(serde_json::json!(["a"])),
            "a detail that is not an object stays"
        );
        let ev = record(
            "job.started",
            "job",
            Uuid::new_v4(),
            Some(serde_json::json!({ "item_id": item.id })),
        )
        .await?;
        assert_eq!(part(&ev), None, "background job rows are not looked up");

        sqlx::query("DELETE FROM organizations WHERE id = ANY($1)")
            .bind(vec![org.id, other.id])
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn account_updates_preserve_an_active_admin() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let org = create_org(&pool, &format!("admin-test-{}", Uuid::new_v4())).await?;
        let first = create_user(&pool, org.id, "first@test.dev", "First", "admin", None).await?;

        for (role, active) in [("admin", false), ("viewer", true)] {
            let result = update_user(&pool, org.id, first.id, "First", role, active, false).await;
            assert!(matches!(result, Err(PdmError::Conflict(_))));
        }
        // Profile edits remain possible for the sole administrator.
        let edited = update_user(&pool, org.id, first.id, "Renamed", "admin", true, false).await?;
        assert_eq!(edited.display_name, "Renamed");
        assert!(matches!(
            update_user(&pool, org.id, Uuid::new_v4(), "", "viewer", false, false).await,
            Err(PdmError::NotFound(_))
        ));

        let second = create_user(&pool, org.id, "second@test.dev", "Second", "admin", None).await?;
        let (a, b) = tokio::join!(
            update_user(&pool, org.id, first.id, "First", "admin", false, false),
            update_user(&pool, org.id, second.id, "Second", "viewer", true, false),
        );
        assert!(
            (a.is_ok() && matches!(&b, Err(PdmError::Conflict(_))))
                || (b.is_ok() && matches!(&a, Err(PdmError::Conflict(_))))
        );
        let users = list_users(&pool, org.id).await?;
        assert_eq!(
            users
                .iter()
                .filter(|u| u.active && u.role == "admin")
                .count(),
            1
        );
        let restored = update_user(&pool, org.id, first.id, "First", "admin", true, false).await?;
        assert!(restored.active);
        update_user(&pool, org.id, second.id, "Second", "viewer", true, false).await?;

        let other = create_org(&pool, &format!("other-test-{}", Uuid::new_v4())).await?;
        assert!(matches!(
            update_user(&pool, other.id, first.id, "", "viewer", false, false).await,
            Err(PdmError::NotFound(_))
        ));
        sqlx::query("DELETE FROM organizations WHERE id = ANY($1)")
            .bind(vec![org.id, other.id])
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn writes_refuse_another_organizations_ids() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let a = create_org(&pool, &format!("refs-a-{stamp}")).await?;
        let b = create_org(&pool, &format!("refs-b-{stamp}")).await?;
        let user_b = create_user(&pool, b.id, "b@test.invalid", "B", "editor", None).await?;
        let project_a = create_project(&pool, a.id, "A", "").await?;
        let project_b = create_project(&pool, b.id, "B", "").await?;
        let folder_a = create_folder(&pool, a.id, project_a.id, None, "A").await?;
        let item_a = create_item(&pool, a.id, project_a.id, None, "A-1", "", "BE", None).await?;
        let item_b = create_item(&pool, b.id, project_b.id, None, "B-1", "", "BE", None).await?;
        let machine_a = create_machine(
            &pool,
            a.id,
            "A",
            "printer",
            None,
            None,
            None,
            None,
            None,
            &[],
            &[],
            None,
        )
        .await?;
        let not_found = |r: Result<(), PdmError>| matches!(r, Err(PdmError::NotFound(_)));

        // Items go only into the writer's own projects and folders.
        let r = create_item(&pool, b.id, project_a.id, None, "B-2", "", "BE", None).await;
        assert!(not_found(r.map(|_| ())), "item in another org's project");
        let r = create_item(
            &pool,
            b.id,
            project_b.id,
            Some(folder_a.id),
            "B-3",
            "",
            "BE",
            None,
        );
        assert!(
            not_found(r.await.map(|_| ())),
            "item in another org's folder"
        );

        // Properties, comments, approval requests and releases only touch own items.
        let v = serde_json::json!("x");
        let r = upsert_property(&pool, b.id, item_a.id, "k", "text", &v).await;
        assert!(not_found(r.map(|_| ())), "property");
        let r = add_comment(&pool, b.id, item_a.id, user_b.id, "x").await;
        assert!(not_found(r.map(|_| ())), "comment");
        let r = create_approval_request(&pool, b.id, item_a.id, Some(user_b.id), &[], None).await;
        assert!(not_found(r.map(|_| ())), "approval request");
        // A request an older server stored for another org's item is neither listed nor decided.
        let legacy: Uuid = sqlx::query_scalar(
            "INSERT INTO approval_requests (org_id, item_id, status, assignees)
             VALUES ($1, $2, 'pending', '[]'::jsonb) RETURNING id",
        )
        .bind(b.id)
        .bind(item_a.id)
        .fetch_one(&pool)
        .await?;
        let listed = list_approval_requests(&pool, b.id, None, None, 1, 50).await?;
        assert!(listed.items.iter().all(|r| r.id != legacy), "legacy listed");
        assert_eq!(listed.total, 0);
        let r = decide_approval_request(&pool, b.id, legacy, user_b.id, true, "approve", "").await;
        assert!(not_found(r.map(|_| ())), "decide a legacy request");
        let decisions: i64 =
            sqlx::query_scalar("SELECT count(*) FROM approval_decisions WHERE request_id = $1")
                .bind(legacy)
                .fetch_one(&pool)
                .await?;
        assert_eq!(decisions, 0);
        let r = release_revision(
            &pool,
            b.id,
            item_a.id,
            Some("X"),
            Uuid::new_v4(),
            None,
            "",
            "alpha",
            ReleaseKind::Production,
        );
        assert!(not_found(r.await.map(|_| ())), "release another org's item");
        // A version that is not the item's leaves no revision and no state change behind.
        let r = release_revision(
            &pool,
            a.id,
            item_a.id,
            Some("A"),
            Uuid::new_v4(),
            None,
            "",
            "alpha",
            ReleaseKind::Production,
        );
        assert!(
            not_found(r.await.map(|_| ())),
            "release with a foreign version"
        );
        assert!(list_revisions(&pool, item_a.id).await?.is_empty());
        let item = get_item(&pool, item_a.id, a.id).await?.ok_or("item")?;
        assert_eq!(item.lifecycle_state, "wip");

        // Manufacturing records only point at the writer's own rows.
        let r = create_mfg_setup(&pool, b.id, item_a.id, None, "x", None, None, None).await;
        assert!(not_found(r.map(|_| ())), "setup for another org's item");
        let r = create_print_job(
            &pool,
            b.id,
            item_b.id,
            None,
            Some(machine_a.id),
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await;
        assert!(
            not_found(r.map(|_| ())),
            "print job on another org's printer"
        );
        let r = create_sheet_metal(
            &pool, b.id, item_a.id, None, None, None, None, None, None, None, None, None,
        )
        .await;
        assert!(
            not_found(r.map(|_| ())),
            "sheet metal for another org's item"
        );

        // The same writes inside one organization still work.
        create_mfg_setup(&pool, a.id, item_a.id, None, "own", None, None, None).await?;
        upsert_property(&pool, a.id, item_a.id, "k", "text", &v).await?;
        create_print_job(
            &pool,
            a.id,
            item_a.id,
            None,
            Some(machine_a.id),
            None,
            None,
            None,
            false,
            None,
            None,
            None,
        )
        .await?;

        sqlx::query("DELETE FROM organizations WHERE id = ANY($1)")
            .bind(vec![a.id, b.id])
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn approval_assignees_are_active_users_of_the_organization()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let a = create_org(&pool, &format!("assignees-a-{stamp}")).await?;
        let b = create_org(&pool, &format!("assignees-b-{stamp}")).await?;
        let editor = create_user(&pool, a.id, "e@test.invalid", "E", "editor", None).await?;
        let viewer = create_user(&pool, a.id, "v@test.invalid", "V", "viewer", None).await?;
        let gone = create_user(&pool, a.id, "g@test.invalid", "G", "editor", None).await?;
        update_user(&pool, a.id, gone.id, "G", "editor", false, false).await?;
        let user_b = create_user(&pool, b.id, "b@test.invalid", "B", "editor", None).await?;
        let project = create_project(&pool, a.id, "A", "").await?;
        let item = create_item(&pool, a.id, project.id, None, "A-1", "", "BE", None).await?;

        // Another org's user, a deactivated user and an unknown id get the same refusal.
        let mut refusals = Vec::new();
        for id in [user_b.id, gone.id, Uuid::new_v4()] {
            match create_approval_request(
                &pool,
                a.id,
                item.id,
                Some(editor.id),
                &[editor.id, id],
                None,
            )
            .await
            {
                Err(PdmError::BadRequest(m)) => refusals.push(m.replace(&id.to_string(), "<id>")),
                other => return Err(format!("assignee {id} was not refused: {other:?}").into()),
            }
        }
        assert!(refusals.windows(2).all(|w| w[0] == w[1]), "{refusals:?}");
        let stored: i64 =
            sqlx::query_scalar("SELECT count(*) FROM approval_requests WHERE item_id = $1")
                .bind(item.id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(stored, 0, "a refused request was stored");
        let ok = create_approval_request(&pool, a.id, item.id, Some(editor.id), &[viewer.id], None)
            .await?;
        assert_eq!(ok.assignees, vec![viewer.id]);

        // A request an older server stored with another org's user as requester and assignee
        // names only this org's users when listed and when decided.
        let legacy: Uuid = sqlx::query_scalar(
            "INSERT INTO approval_requests (org_id, item_id, requested_by, status, assignees)
             VALUES ($1, $2, $3, 'pending', $4) RETURNING id",
        )
        .bind(a.id)
        .bind(item.id)
        .bind(user_b.id)
        .bind(serde_json::json!([user_b.id, editor.id]))
        .fetch_one(&pool)
        .await?;
        let listed = list_approval_requests(&pool, a.id, Some("pending"), None, 1, 50).await?;
        let row = listed
            .items
            .iter()
            .find(|r| r.id == legacy)
            .ok_or("legacy request listed")?;
        assert_eq!(row.assignees, vec![editor.id]);
        assert_eq!(row.requested_by, None);
        assert_eq!(row.requested_by_name, None);
        let mine = list_approval_requests(&pool, a.id, None, Some(editor.id), 1, 50).await?;
        assert!(
            mine.items.iter().any(|r| r.id == legacy),
            "assignee's inbox"
        );
        let decided =
            decide_approval_request(&pool, a.id, legacy, editor.id, false, "reject", "").await?;
        assert_eq!(decided.request.assignees, vec![editor.id]);
        assert_eq!(decided.request.requested_by, None);

        // Requests first: they point at users, which go with their organization.
        sqlx::query("DELETE FROM approval_requests WHERE org_id = $1")
            .bind(a.id)
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM organizations WHERE id = ANY($1)")
            .bind(vec![a.id, b.id])
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn branding_is_kept_per_organization() -> Result<(), Box<dyn std::error::Error>> {
        use pdm_core::branding::{BrandingSettings, LOGO, LogoInfo};
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let a_name = format!("branding-a-{}", Uuid::new_v4());
        let a = create_org(&pool, &a_name).await?;
        let b = create_org(&pool, &format!("branding-b-{}", Uuid::new_v4())).await?;

        // Settings round-trip, validated and normalised on the way in.
        let none = BrandingSettings::default();
        assert_eq!(get_branding(&pool, a.id).await?, none);
        let mut wanted = BrandingSettings::default();
        wanted.apply_patch(&serde_json::json!({
            "display_name": "Example Works",
            "show_name_with_logo": false,
            "colors": { "dark": { "acc": "#3B82F6" } }
        }))?;
        set_branding(&pool, a.id, &wanted).await?;
        let got = get_branding(&pool, a.id).await?;
        assert_eq!(got, wanted);
        assert_eq!(got.colors["dark"]["acc"], "#3b82f6");
        let mut invalid = BrandingSettings::default();
        invalid
            .colors
            .entry("dark".into())
            .or_default()
            .insert("acc".into(), "red".into());
        assert!(matches!(
            set_branding(&pool, a.id, &invalid).await,
            Err(PdmError::BadRequest(_))
        ));
        // Other settings keys are untouched, and the other organization sees nothing.
        set_preview_style(&pool, a.id, "viewport").await?;
        assert_eq!(get_branding(&pool, a.id).await?, wanted);
        assert_eq!(get_branding(&pool, b.id).await?, none);

        // A partial update merges into what is stored; a refused one stores nothing.
        let (stored, change) = update_branding(
            &pool,
            a.id,
            &serde_json::json!({ "colors": { "light": { "acc": "#1D4ED8" } } }),
        )
        .await?;
        assert_eq!(change.themes, vec!["light"]);
        assert_eq!(stored.display_name.as_deref(), Some("Example Works"));
        assert_eq!(get_branding(&pool, a.id).await?, stored);
        let refused = update_branding(
            &pool,
            a.id,
            &serde_json::json!({ "colors": { "dark": { "acc": "red" } } }),
        )
        .await;
        assert!(matches!(refused, Err(PdmError::BadRequest(_))));
        assert_eq!(get_branding(&pool, a.id).await?, stored);
        set_branding(&pool, a.id, &wanted).await?;

        // A stored entry that no longer passes (e.g. a token since dropped from the allow-list)
        // is dropped on its own; the rest of the branding is kept.
        sqlx::query(
            "UPDATE organizations SET settings = jsonb_set(settings, '{branding,colors,dark,retired-token}', '\"#000000\"') WHERE id = $1",
        )
        .bind(a.id)
        .execute(&pool)
        .await?;
        assert_eq!(get_branding(&pool, a.id).await?, wanted);

        // One row per (org, kind): a second upload replaces the first.
        let info = LogoInfo {
            mime: "image/png",
            width: 480,
            height: 120,
        };
        put_branding_asset(&pool, a.id, LOGO, &info, b"first", "1111", None).await?;
        let webp = LogoInfo {
            mime: "image/webp",
            ..info
        };
        let meta = put_branding_asset(&pool, a.id, LOGO, &webp, b"second!", "2222", None).await?;
        assert_eq!((meta.mime.as_str(), meta.size_bytes), ("image/webp", 7));
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM org_branding_assets WHERE org_id = $1")
                .bind(a.id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(rows, 1);
        let asset = get_branding_asset(&pool, a.id, LOGO).await?;
        assert!(asset.is_some_and(|x| x.bytes == b"second!" && x.sha256 == "2222"));
        assert!(get_branding_asset_meta(&pool, b.id, LOGO).await?.is_none());
        // The database refuses formats and sizes the API would never send.
        let svg = LogoInfo {
            mime: "image/svg+xml",
            ..info
        };
        let refused = put_branding_asset(&pool, b.id, LOGO, &svg, b"x", "3", None).await;
        assert!(refused.is_err());
        let big = vec![0u8; 262_145];
        let refused = put_branding_asset(&pool, b.id, LOGO, &info, &big, "4", None).await;
        assert!(refused.is_err());

        assert!(delete_branding_asset(&pool, a.id, LOGO).await?);
        assert!(!delete_branding_asset(&pool, a.id, LOGO).await?);
        put_branding_asset(&pool, a.id, LOGO, &info, b"third", "5555", None).await?;
        clear_branding(&pool, a.id).await?;
        assert_eq!(get_branding(&pool, a.id).await?, none);
        assert!(get_branding_asset_meta(&pool, a.id, LOGO).await?.is_none());
        assert_eq!(get_preview_style(&pool, a.id).await?, "viewport");

        // Sign-in organization: a name picks that organization; an unknown name or (with at
        // least two organizations here) no name picks none. The single-organization case
        // depends on the whole database and is covered by the live end-to-end test.
        assert_eq!(signin_org(&pool, Some(&a_name)).await?, Some(a.id));
        assert_eq!(signin_org(&pool, Some("no-such-organization")).await?, None);
        assert_eq!(signin_org(&pool, None).await?, None);

        // Deleting an organization deletes its images.
        put_branding_asset(&pool, b.id, LOGO, &info, b"b-logo", "6666", None).await?;
        sqlx::query("DELETE FROM organizations WHERE id = ANY($1)")
            .bind(vec![a.id, b.id])
            .execute(&pool)
            .await?;
        let left: i64 =
            sqlx::query_scalar("SELECT count(*) FROM org_branding_assets WHERE org_id = ANY($1)")
                .bind(vec![a.id, b.id])
                .fetch_one(&pool)
                .await?;
        assert_eq!(left, 0);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn revision_scheme_is_kept_per_organization() -> Result<(), Box<dyn std::error::Error>> {
        use pdm_core::revision::RevisionScheme;
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let a_name = format!("rev-scheme-a-{}", Uuid::new_v4());
        let a = create_org(&pool, &a_name).await?;
        let b = create_org(&pool, &format!("rev-scheme-b-{}", Uuid::new_v4())).await?;

        // Default: letters with "P" prefix.
        let default = RevisionSettings::default();
        assert_eq!(get_revision_settings(&pool, a.id).await?, default);
        assert_eq!(get_revision_settings(&pool, b.id).await?, default);

        // Org A picks numbers with "N" prefix.
        let wanted = RevisionSettings {
            scheme: RevisionScheme::Numbers,
            preliminary_prefix: "N".into(),
        };
        set_revision_settings(&pool, a.id, &wanted).await?;
        assert_eq!(get_revision_settings(&pool, a.id).await?, wanted);
        assert_eq!(get_revision_settings(&pool, b.id).await?, default);

        let project = create_project(&pool, a.id, "Revisions", "").await?;
        let item = create_item(&pool, a.id, project.id, None, "R1", "", "BE", None).await?;
        assert_eq!(
            next_revision_label(&pool, a.id, item.id, ReleaseKind::Production).await?,
            "1"
        );
        assert_eq!(
            next_revision_label(&pool, a.id, item.id, ReleaseKind::Preliminary).await?,
            "N1"
        );

        // Invalid updates leave the saved scheme intact.
        let mut bad = RevisionSettings::default();
        bad.preliminary_prefix = "1".into();
        assert!(matches!(
            set_revision_settings(&pool, a.id, &bad).await,
            Err(PdmError::BadRequest(_))
        ));
        assert_eq!(get_revision_settings(&pool, a.id).await?, wanted);

        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn approving_releases_what_was_asked_or_nothing() -> Result<(), Box<dyn std::error::Error>>
    {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("decide-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "e@test.invalid", "E", "editor", None).await?;
        let project = create_project(&pool, org.id, "P", "").await?;
        let sha = format!("{0}{0}", stamp.simple());
        let blob = upload_blob(&pool, org.id, &sha, 1, &sha).await?;
        async fn lifecycle(pool: &PgPool, item: Uuid) -> Result<String, sqlx::Error> {
            sqlx::query_scalar("SELECT lifecycle_state FROM items WHERE id = $1")
                .bind(item)
                .fetch_one(pool)
                .await
        }
        async fn request_status(pool: &PgPool, request: Uuid) -> Result<String, sqlx::Error> {
            sqlx::query_scalar("SELECT status FROM approval_requests WHERE id = $1")
                .bind(request)
                .fetch_one(pool)
                .await
        }
        let mime = "application/octet-stream";

        // Asked for v1, label R1 and a note; v2 is checked in before the approval.
        let item = create_item(&pool, org.id, project.id, None, "D-1", "", "BE", None).await?;
        let file = ensure_file(&pool, item.id, "d.step", mime).await?;
        let v1 = create_version(&pool, file.id, blob.id, editor.id, "", None, "", false).await?;
        let ask = ReleaseAsk {
            version_id: v1.id,
            label: Some("R1"),
            note: Some("asked"),
            kind: ReleaseKind::Production,
        };
        let req = create_approval_request(&pool, org.id, item.id, None, &[], Some(&ask)).await?;
        assert_eq!(lifecycle(&pool, item.id).await?, "in_review");
        let v2 = create_version(
            &pool,
            file.id,
            blob.id,
            editor.id,
            "",
            Some(v1.id),
            "",
            false,
        )
        .await?;
        let out = decide_approval_request(
            &pool, org.id, req.id, editor.id, true, "approve", "approver",
        )
        .await?;
        let (rev, seq) = out.released.ok_or("no revision")?;
        assert_eq!(
            (
                rev.label.as_str(),
                rev.version_id,
                rev.release_note.as_str(),
                seq
            ),
            ("R1", v1.id, "asked", 1)
        );
        assert_eq!(lifecycle(&pool, item.id).await?, "released");
        // A released version is refused when its release is asked for again.
        let r = create_approval_request(&pool, org.id, item.id, None, &[], Some(&ask)).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("v1 is already released as revision R1")),
            "{r:?}"
        );
        // A label the item already has is refused when the release is asked for.
        let taken = ReleaseAsk {
            version_id: v2.id,
            label: Some("R1"),
            note: None,
            kind: ReleaseKind::Production,
        };
        let r = create_approval_request(&pool, org.id, item.id, None, &[], Some(&taken)).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("label 'R1' already exists")),
            "{r:?}"
        );
        assert_eq!(lifecycle(&pool, item.id).await?, "released");
        // One pending request per version, and two pending requests cannot ask for one label.
        let ask2 = ReleaseAsk {
            version_id: v2.id,
            label: Some("R2"),
            note: None,
            kind: ReleaseKind::Production,
        };
        let first = create_approval_request(&pool, org.id, item.id, None, &[], Some(&ask2)).await?;
        let again = ReleaseAsk {
            version_id: v2.id,
            label: Some("R3"),
            note: None,
            kind: ReleaseKind::Production,
        };
        let r = create_approval_request(&pool, org.id, item.id, None, &[], Some(&again)).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("already asks to release this version")),
            "{r:?}"
        );
        let v3 = create_version(
            &pool,
            file.id,
            blob.id,
            editor.id,
            "",
            Some(v2.id),
            "",
            false,
        )
        .await?;
        let same_label = ReleaseAsk {
            version_id: v3.id,
            label: Some("R2"),
            note: None,
            kind: ReleaseKind::Production,
        };
        let r = create_approval_request(&pool, org.id, item.id, None, &[], Some(&same_label)).await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m)) if m.contains("already asks for revision label 'R2'")),
            "{r:?}"
        );
        // Rejecting moves the item out of review only: a released item stays released.
        sqlx::query("UPDATE items SET lifecycle_state = 'released' WHERE id = $1")
            .bind(item.id)
            .execute(&pool)
            .await?;
        decide_approval_request(&pool, org.id, first.id, editor.id, true, "reject", "").await?;
        assert_eq!(lifecycle(&pool, item.id).await?, "released");

        // A failed release stores no decision: the request stays pending.
        let empty = create_item(&pool, org.id, project.id, None, "D-2", "", "BE", None).await?;
        let req = create_approval_request(&pool, org.id, empty.id, None, &[], None).await?;
        let r =
            decide_approval_request(&pool, org.id, req.id, editor.id, true, "approve", "").await;
        assert!(matches!(r, Err(PdmError::NotFound(_))), "{r:?}");
        assert_eq!(request_status(&pool, req.id).await?, "pending");

        // The version was released after the request was made: approving changes nothing, says
        // to reject, and the request can be rejected. Each item needs its own file name: the
        // path key is unique per project and folder (migration 0051).
        let item = create_item(&pool, org.id, project.id, None, "D-3", "", "BE", None).await?;
        let file = ensure_file(&pool, item.id, "d3.step", mime).await?;
        let v = create_version(&pool, file.id, blob.id, editor.id, "", None, "", false).await?;
        let ask = ReleaseAsk {
            version_id: v.id,
            label: None,
            note: None,
            kind: ReleaseKind::Production,
        };
        let req = create_approval_request(&pool, org.id, item.id, None, &[], Some(&ask)).await?;
        release_revision(
            &pool,
            org.id,
            item.id,
            Some("B"),
            v.id,
            None,
            "",
            "alpha",
            ReleaseKind::Production,
        )
        .await?;
        let r =
            decide_approval_request(&pool, org.id, req.id, editor.id, true, "approve", "").await;
        assert!(
            matches!(&r, Err(PdmError::Conflict(m))
                if m == "v1 is already released as revision B. Reject this request. To release again, check in a new version and ask for its release."),
            "{r:?}"
        );
        assert_eq!(request_status(&pool, req.id).await?, "pending");
        assert_eq!(lifecycle(&pool, item.id).await?, "released");
        assert_eq!(list_revisions(&pool, item.id).await?.len(), 1);
        let out =
            decide_approval_request(&pool, org.id, req.id, editor.id, true, "reject", "").await?;
        assert!(out.released.is_none());
        assert_eq!(request_status(&pool, req.id).await?, "reject");
        assert_eq!(lifecycle(&pool, item.id).await?, "released");

        // An approval with no label takes the next label, skipping one that a pending request
        // asks for.
        let item = create_item(&pool, org.id, project.id, None, "D-4", "", "BE", None).await?;
        let file = ensure_file(&pool, item.id, "d4.step", mime).await?;
        let w1 = create_version(&pool, file.id, blob.id, editor.id, "", None, "", false).await?;
        let w2 = create_version(
            &pool,
            file.id,
            blob.id,
            editor.id,
            "",
            Some(w1.id),
            "",
            false,
        )
        .await?;
        let auto = ReleaseAsk {
            version_id: w1.id,
            label: None,
            note: None,
            kind: ReleaseKind::Production,
        };
        let named = ReleaseAsk {
            version_id: w2.id,
            label: Some("A"),
            note: None,
            kind: ReleaseKind::Production,
        };
        let auto_req =
            create_approval_request(&pool, org.id, item.id, None, &[], Some(&auto)).await?;
        create_approval_request(&pool, org.id, item.id, None, &[], Some(&named)).await?;
        assert_eq!(
            next_revision_label(&pool, org.id, item.id, ReleaseKind::Production).await?,
            "B"
        );
        let out =
            decide_approval_request(&pool, org.id, auto_req.id, editor.id, true, "approve", "")
                .await?;
        let (rev, _) = out.released.ok_or("no revision")?;
        assert_eq!(rev.label, "B");

        // Items first: their versions, revisions and decisions point at the org's user.
        for sql in [
            "DELETE FROM items WHERE org_id = $1",
            "DELETE FROM file_blobs WHERE org_id = $1",
            "DELETE FROM organizations WHERE id = $1",
        ] {
            sqlx::query(sql).bind(org.id).execute(&pool).await?;
        }
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn host_admins_and_server_wide_settings() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let a = create_org(&pool, &format!("host-test-a-{}", Uuid::new_v4())).await?;
        let b = create_org(&pool, &format!("host-test-b-{}", Uuid::new_v4())).await?;
        let admin_a = create_user(&pool, a.id, "a@test.dev", "A", "admin", None).await?;
        let admin_b = create_user(&pool, b.id, "b@test.dev", "B", "admin", None).await?;
        let editor = create_user(&pool, b.id, "e@test.dev", "E", "editor", None).await?;
        let before: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM users WHERE is_host_admin AND active")
                .fetch_all(&pool)
                .await?;

        // Only an active admin can be granted; granting twice changes nothing.
        assert!(matches!(
            set_host_admin(&pool, editor.id, true, false).await,
            Err(PdmError::Conflict(_))
        ));
        let (u, changed) = set_host_admin(&pool, admin_a.id, true, false).await?;
        assert!(u.is_host_admin && changed);
        assert!(!set_host_admin(&pool, admin_a.id, true, false).await?.1);
        // With a host admin on the server, a new admin is not bootstrapped.
        assert!(!bootstrap_host_admin(&pool, admin_b.id).await?);

        // A host admin is not disabled or demoted until revoked (org A has another admin, so
        // the last-administrator rule is not what refuses it).
        create_user(&pool, a.id, "a2@test.dev", "A2", "admin", None).await?;
        for (role, active) in [("admin", false), ("editor", true)] {
            let refused = update_user(&pool, a.id, admin_a.id, "A", role, active, false).await;
            assert!(matches!(&refused, Err(PdmError::Conflict(m)) if m.contains("host admin")));
        }
        if before.is_empty() {
            assert!(matches!(
                set_host_admin(&pool, admin_a.id, false, false).await,
                Err(PdmError::Conflict(_))
            ));
        }
        // Across organizations: grant B, then A can go; B is then the last one.
        set_host_admin(&pool, admin_b.id, true, false).await?;
        let (u, changed) = set_host_admin(&pool, admin_a.id, false, false).await?;
        assert!(!u.is_host_admin && changed);
        // Once revoked, the usual rules apply.
        update_user(&pool, a.id, admin_a.id, "A", "editor", true, false).await?;
        let listed: Vec<Uuid> = list_host_admins(&pool)
            .await?
            .into_iter()
            .map(|(u, _)| u.id)
            .collect();
        assert!(listed.contains(&admin_b.id) && !listed.contains(&admin_a.id));

        // Server-wide values: one channel and one GPU policy whatever the organization.
        let old_channel = host_dutchman_channel(&pool).await?;
        let old_gpu = get_gpu_policy(&pool, a.id).await?;
        set_host_dutchman_channel(&pool, "nightly").await?;
        set_gpu_policy(&pool, "cpu").await?;
        for org in [a.id, b.id] {
            assert_eq!(get_dutchman_settings(&pool, org).await?.channel, "nightly");
            assert_eq!(get_gpu_policy(&pool, org).await?, "cpu");
        }
        assert!(
            set_host_dutchman_channel(&pool, "Not A Channel")
                .await
                .is_err()
        );
        // The channel is the Dutchman tool's settings record: put it back.
        match old_channel {
            Some(c) => set_host_dutchman_channel(&pool, &c).await?,
            None => {
                sqlx::query("DELETE FROM host_settings WHERE key = 'tool.dutchman'")
                    .execute(&pool)
                    .await?;
            }
        }
        set_gpu_policy(&pool, &old_gpu).await?;

        sqlx::query("DELETE FROM organizations WHERE id = ANY($1)")
            .bind(vec![a.id, b.id])
            .execute(&pool)
            .await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn tool_settings_round_trip_validation_and_migration()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;

        // With no record: what the server did before the settings existed.
        let setting = host_tool_setting(&pool, ToolKey::Dutchman).await?;
        assert!(setting.enabled);
        assert_eq!(setting.repo, "dutchman-cad/dutchman");
        assert_eq!(setting.version, "latest");

        // Round-trip through the record; the Dutchman channel reads the same one.
        let want = ToolSetting {
            enabled: false,
            repo: "fork/dutchman".into(),
            version: "nightly".into(),
        };
        set_host_tool_setting(&pool, ToolKey::Dutchman, &want).await?;
        assert_eq!(host_tool_setting(&pool, ToolKey::Dutchman).await?, want);
        assert_eq!(host_dutchman_channel(&pool).await?.as_deref(), Some("nightly"));

        // A repo that is not an owner/repo, and a version that is not a tag,
        // are refused — and the record keeps its last valid values.
        assert!(
            set_host_tool_setting(
                &pool,
                ToolKey::Dutchman,
                &ToolSetting {
                    enabled: true,
                    repo: "https://github.com/fork/dutchman".into(),
                    version: "latest".into(),
                }
            )
            .await
            .is_err()
        );
        assert!(
            set_host_tool_setting(
                &pool,
                ToolKey::Dutchman,
                &ToolSetting {
                    enabled: true,
                    repo: "fork/dutchman".into(),
                    version: "latest has spaces".into(),
                }
            )
            .await
            .is_err()
        );
        assert_eq!(host_tool_setting(&pool, ToolKey::Dutchman).await?, want);

        // The field validation on its own.
        for ok in ["owner/repo", "a_b.c/d-e.f", "o/r"] {
            assert!(valid_tool_repo(ok), "{ok}");
        }
        for bad in [
            "",
            "owner",
            "owner/repo/extra",
            "owner/../repo",
            " https://x/y ",
            "ow ner/repo",
        ] {
            assert!(!valid_tool_repo(bad), "{bad}");
        }
        assert!(valid_tool_version("latest"));
        assert!(valid_tool_version("nightly"));
        assert!(valid_tool_version("v0.2.9"));
        for bad in ["", "   ", "has space", "tab\there"] {
            assert!(!valid_tool_version(bad), "{bad}");
        }

        // The migration keeps the current Dutchman channel: put a legacy
        // channel row back, un-apply migration 62, and re-run the migrations.
        sqlx::query(
            "INSERT INTO host_settings (key, value) VALUES ('dutchman_channel', to_jsonb('onshape-preview-2'::text))
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
        )
        .execute(&pool)
        .await?;
        sqlx::query("DELETE FROM schema_migrations WHERE version = 62")
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM host_settings WHERE key LIKE 'tool.%'")
            .execute(&pool)
            .await?;
        migrate(&pool).await?;
        assert_eq!(
            host_dutchman_channel(&pool).await?.as_deref(),
            Some("onshape-preview-2"),
            "the migration moved the channel into the tool record"
        );
        // Every tool has its record after the migration.
        for tool in ToolKey::ALL {
            let s = host_tool_setting(&pool, tool).await?;
            assert!(s.enabled, "{}", tool.api_name());
            assert!(!s.repo.is_empty(), "{}", tool.api_name());
        }

        // A tool whose legacy auto-update switch was off starts with the
        // Install switch off (so the upgrade cannot switch downloads back on):
        // turn the Craft switch off, re-run the migration, and check both the
        // Craft editors and the tools whose switch stayed on.
        set_host_auto_update(&pool, AutoUpdateTarget::Craft, false).await?;
        sqlx::query("DELETE FROM schema_migrations WHERE version = 62")
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM host_settings WHERE key LIKE 'tool.%'")
            .execute(&pool)
            .await?;
        migrate(&pool).await?;
        for tool in [ToolKey::Pdfcraft, ToolKey::Cadcraft] {
            let s = host_tool_setting(&pool, tool).await?;
            assert!(!s.enabled, "{}: off with its switch", tool.api_name());
        }
        for tool in [ToolKey::CadCli, ToolKey::SolidcraftWeb, ToolKey::Dutchman] {
            let s = host_tool_setting(&pool, tool).await?;
            assert!(s.enabled, "{}: stays on", tool.api_name());
        }

        // Cleanup: the records and the switch go back to their migrated state.
        sqlx::query("DELETE FROM host_settings WHERE key = 'dutchman_channel'")
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM host_settings WHERE key = 'auto_update_craft'")
            .execute(&pool)
            .await?;
        sqlx::query("DELETE FROM host_settings WHERE key LIKE 'tool.%'")
            .execute(&pool)
            .await?;
        migrate(&pool).await?;
        Ok(())
    }

    /// Connect to a live Postgres for integration tests; `None` when
    /// `PDM_TEST_DATABASE_URL` is unset (tests skip gracefully).
    async fn live_pool() -> Option<PgPool> {
        let url = std::env::var("PDM_TEST_DATABASE_URL").ok()?;
        PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .ok()
    }

    #[tokio::test]
    async fn store_thumbnail_persists_on_version() {
        let Some(pool) = live_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping store_thumbnail test");
            return;
        };
        if migrate(&pool).await.is_err() {
            return;
        }
        let stamp = Uuid::new_v4().to_string();

        let Some(org) = create_org(&pool, &format!("thumb-test-{stamp}")).await.ok() else {
            eprintln!("setup: create_org failed");
            return;
        };
        let Some(user) = create_user(
            &pool,
            org.id,
            &format!("t-{stamp}@test.dev"),
            "Thumb Test",
            "editor",
            None,
        )
        .await
        .ok() else {
            eprintln!("setup: create_user failed");
            return;
        };
        let Some(project) = create_project(&pool, org.id, &format!("thumb-proj-{stamp}"), "")
            .await
            .ok()
        else {
            eprintln!("setup: create_project failed");
            return;
        };
        let Some(item) = create_item(
            &pool,
            org.id,
            project.id,
            None,
            &format!("BE-THUMB-{stamp}"),
            "",
            "BE",
            Some(user.id),
        )
        .await
        .ok() else {
            eprintln!("setup: create_item failed");
            return;
        };
        let Some(file) = ensure_file(
            &pool,
            item.id,
            "thumb.solvecraft",
            "application/octet-stream",
        )
        .await
        .ok() else {
            eprintln!("setup: ensure_file failed");
            return;
        };
        let Some(blob) = upload_blob(
            &pool,
            org.id,
            "1111111111111111111111111111111111111111111111111111111111111111",
            1,
            "1111111111111111111111111111111111111111111111111111111111111111",
        )
        .await
        .ok() else {
            eprintln!("setup: upload_blob failed");
            return;
        };
        let Some(version) = create_version(
            &pool,
            file.id,
            blob.id,
            user.id,
            "thumb test",
            None,
            "",
            false,
        )
        .await
        .ok() else {
            eprintln!("setup: create_version failed");
            return;
        };

        assert!(
            store_thumbnail(
                &pool,
                version.id,
                "2222222222222222222222222222222222222222222222222222222222222222",
                4321
            )
            .await
            .is_ok()
        );

        let got = get_version(&pool, version.id).await.ok().flatten();
        let Some(got) = got else {
            eprintln!("re-read version after store_thumbnail failed");
            return;
        };
        assert_eq!(
            got.thumbnail_sha256.as_deref(),
            Some("2222222222222222222222222222222222222222222222222222222222222222")
        );
        assert_eq!(got.thumbnail_size_bytes, Some(4321));

        // The joined version-detail query must surface the thumbnail SHA too.
        let details = list_version_details(&pool, file.id).await.ok();
        let Some(details) = details else {
            eprintln!("list_version_details failed");
            return;
        };
        let head = details.first();
        assert!(head.is_some_and(|d| d.thumbnail_sha256.as_deref()
            == Some("2222222222222222222222222222222222222222222222222222222222222222")));
    }
    // ── History: restore as of a date, compare versions, retention ─────────

    /// An item of `project` with one version per entry of `blobs` (each a distinct sha, checked
    /// in oldest first) and its file. Returns (item, versions oldest first).
    async fn item_with_versions(
        pool: &PgPool,
        org_id: Uuid,
        project_id: Uuid,
        author_id: Uuid,
        part_number: &str,
        blobs: &[(&str, &str)],
    ) -> Result<(pdm_core::Item, Vec<FileVersion>), PdmError> {
        let item =
            create_item(pool, org_id, project_id, None, part_number, "", "BE", Some(author_id))
                .await?;
        // The file name follows the part number: items of one project may not share a file name
        // (the path key of migration 0051 is unique per project and folder).
        let file = ensure_file(pool, item.id, &format!("{part_number}.step"), "application/octet-stream")
            .await?;
        let mut versions = Vec::with_capacity(blobs.len());
        let mut base = None;
        for (sha, msg) in blobs {
            let blob = upload_blob(pool, org_id, sha, 10, sha).await?;
            let v =
                create_version(pool, file.id, blob.id, author_id, msg, base, "step", false).await?;
            base = Some(v.id);
            versions.push(v);
        }
        Ok((item, versions))
    }

    /// Puts the versions' `committed_at` on the given minutes-before-now, in order.
    async fn set_commit_times(pool: &PgPool, versions: &[FileVersion], minutes_ago: &[i64]) {
        for (v, m) in versions.iter().zip(minutes_ago) {
            let res = sqlx::query(
                "UPDATE file_versions SET committed_at = now() - (($2::text) || ' minutes')::interval WHERE id = $1",
            )
            .bind(v.id)
            .bind(*m)
            .execute(pool)
            .await;
            if let Err(e) = res {
                eprintln!("set_commit_times: {e}");
            }
        }
    }

    #[tokio::test]
    async fn restore_project_as_of_checks_the_old_versions_in_again() {
        let Some(pool) = live_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping restore test");
            return;
        };
        if migrate(&pool).await.is_err() {
            return;
        }
        let stamp = Uuid::new_v4().to_string();
        let org = create_org(&pool, &format!("restore-{stamp}")).await.ok();
        let Some(org) = org else { eprintln!("setup: create_org failed"); return; };
        let user = create_user(&pool, org.id, &format!("r-{stamp}@test.dev"), "Restore", "editor", None).await.ok();
        let Some(user) = user else { eprintln!("setup: create_user failed"); return; };
        let project = create_project(&pool, org.id, &format!("restore-proj-{stamp}"), "").await.ok();
        let Some(project) = project else { eprintln!("setup: create_project failed"); return; };

        // A: v1 @ -180m, v2 @ -120m, v3 @ -60m. B: v1 @ -150m, v2 @ -30m.
        // C: only v1 @ -30m (made after the date). D: v1 @ -150m, v2 @ -30m, with a live checkout.
        // The date is 90 minutes ago: A holds v2, B holds v1, C has none, D holds v1 but is checked out.
        let setup_a = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("RA-{stamp}"), &[("a1", "first"), ("a2", "second"), ("a3", "third")]).await;
        let Ok((_item_a, a_versions)) = setup_a else { eprintln!("setup A failed"); return; };
        let setup_b = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("RB-{stamp}"), &[("b1", "early"), ("b2", "late")]).await;
        let (_item_b, b_versions) = match setup_b {
            Ok(v) => v,
            Err(e) => { eprintln!("setup B failed: {e}"); return; }
        };
        let setup_c = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("RC-{stamp}"), &[("c1", "new")]).await;
        let Ok((_item_c, c_versions)) = setup_c else { eprintln!("setup C failed"); return; };
        let setup_d = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("RD-{stamp}"), &[("d1", "held"), ("d2", "newer")]).await;
        let Ok((item_d, d_versions)) = setup_d else { eprintln!("setup D failed"); return; };
        set_commit_times(&pool, &a_versions, &[180, 120, 60]).await;
        set_commit_times(&pool, &b_versions, &[150, 30]).await;
        set_commit_times(&pool, &c_versions, &[30]).await;
        set_commit_times(&pool, &d_versions, &[150, 30]).await;
        // A's v2 uses B's v1: the restore copies the reference of the version it restores.
        let _ = sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 1)")
            .bind(a_versions[1].id).bind(b_versions[0].id)
            .execute(&pool).await;
        // D is checked out: the restore leaves it alone.
        acquire_lock(&pool, item_d.id, user.id, "ws", "sess", Some(d_versions[0].id), 24)
            .await.ok();

        let as_of = Utc::now() - Duration::minutes(90);
        // The dry run works out the plan without writing.
        let plan = restore_project_as_of(&pool, org.id, project.id, None, as_of, user.id, None, true)
            .await.ok();
        let Some(plan) = plan else { eprintln!("dry run failed"); return; };
        assert_eq!(plan.len(), 4, "one outcome per item");
        assert_eq!(plan.iter().filter(|o| o.action == "restored").count(), 2, "A and B restore");
        let c_out = plan.iter().find(|o| o.part_number == format!("RC-{stamp}"));
        assert_eq!(c_out.and_then(|o| o.reason.clone()).as_deref(), Some("no_version_at_date"));
        let d_out = plan.iter().find(|o| o.part_number == format!("RD-{stamp}"));
        assert_eq!(d_out.and_then(|o| o.reason.clone()).as_deref(), Some("checked_out"));
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM file_versions v JOIN files f ON f.id = v.file_id
              JOIN items i ON i.id = f.item_id WHERE i.org_id = $1")
            .bind(org.id).fetch_one(&pool).await.unwrap_or(0);
        assert_eq!(total, 8, "the dry run wrote nothing");

        // The run itself: A and B get their old content back as new versions.
        let run = restore_project_as_of(&pool, org.id, project.id, None, as_of, user.id, None, false)
            .await.ok();
        let Some(run) = run else { eprintln!("restore failed"); return; };
        assert_eq!(run.iter().filter(|o| o.action == "restored").count(), 2);
        let a_head = get_head_version(&pool, a_versions[0].file_id).await.ok().flatten();
        let Some(a_head) = a_head else { eprintln!("A lost its head"); return; };
        assert_eq!(a_head.seq, 4);
        assert_eq!(a_head.blob_id, a_versions[1].blob_id, "A's head holds v2's content");
        assert_eq!(a_head.author_id, user.id);
        assert!(a_head.commit_message.starts_with("Restored to"));
        // The copied reference: the new version uses what v2 used.
        let refs: Vec<Uuid> = sqlx::query_scalar(
            "SELECT to_version_id FROM version_references WHERE from_version_id = $1")
            .bind(a_head.id).fetch_all(&pool).await.unwrap_or_default();
        assert_eq!(refs, vec![b_versions[0].id]);
        let b_head = get_head_version(&pool, b_versions[0].file_id).await.ok().flatten();
        assert_eq!(b_head.map(|h| h.blob_id), Some(b_versions[0].blob_id), "B's head holds v1's content");
        // C and D stand still.
        let c_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_versions WHERE file_id = $1")
            .bind(c_versions[0].file_id).fetch_one(&pool).await.unwrap_or(0);
        assert_eq!(c_count, 1);
        let d_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_versions WHERE file_id = $1")
            .bind(d_versions[0].file_id).fetch_one(&pool).await.unwrap_or(0);
        assert_eq!(d_count, 2);
        // The audit log names every restored item.
        let audited: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE org_id = $1 AND action = 'item.restored'")
            .bind(org.id).fetch_one(&pool).await.unwrap_or(0);
        assert_eq!(audited, 2);

        // A second run at the same date is a no-op: the head already holds the content.
        let again = restore_project_as_of(&pool, org.id, project.id, None, as_of, user.id, None, false)
            .await.ok();
        let Some(again) = again else { eprintln!("second restore failed"); return; };
        assert_eq!(again.iter().filter(|o| o.action == "restored").count(), 0);
        assert!(again.iter().all(|o| o.action == "skipped"));
    }

    #[tokio::test]
    async fn properties_at_rebuilds_the_state_at_a_version() {
        let Some(pool) = live_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping properties_at test");
            return;
        };
        if migrate(&pool).await.is_err() {
            return;
        }
        let stamp = Uuid::new_v4().to_string();
        let org = create_org(&pool, &format!("props-{stamp}")).await.ok();
        let Some(org) = org else { eprintln!("setup: create_org failed"); return; };
        let user = create_user(&pool, org.id, &format!("p-{stamp}@test.dev"), "Props", "editor", None).await.ok();
        let Some(user) = user else { eprintln!("setup: create_user failed"); return; };
        let project = create_project(&pool, org.id, &format!("props-proj-{stamp}"), "").await.ok();
        let Some(project) = project else { eprintln!("setup: create_project failed"); return; };
        let item = create_item(&pool, org.id, project.id, None, &format!("BE-P-{stamp}"), "", "BE", Some(user.id))
            .await.ok();
        let Some(item) = item else { eprintln!("setup: create_item failed"); return; };

        // The time of the newest property audit row.
        let last_at = || async {
            property_audit_rows(&pool, org.id, item.id).await.ok()
                .and_then(|rows| rows.last().map(|r| r.3))
        };
        set_property(&pool, org.id, item.id, "material", "text", &serde_json::json!("Steel"), Some(user.id))
            .await.ok();
        let t1 = last_at().await;
        let Some(t1) = t1 else { eprintln!("setup: no audit row"); return; };
        // At the first set: material only.
        let at_t1 = properties_at(&pool, org.id, item.id, t1).await.ok();
        let Some(at_t1) = at_t1 else { eprintln!("properties_at failed"); return; };
        assert_eq!(at_t1, vec![("material".to_string(), serde_json::json!("Steel"))]);
        set_property(&pool, org.id, item.id, "weight", "number", &serde_json::json!(3), Some(user.id))
            .await.ok();
        let t2 = last_at().await.unwrap_or(t1);
        let at_t1 = properties_at(&pool, org.id, item.id, t1).await.ok();
        assert_eq!(at_t1.map(|p| p.len()), Some(1), "weight did not exist yet at t1");
        let at_t2 = properties_at(&pool, org.id, item.id, t2).await.ok();
        assert_eq!(at_t2.map(|p| p.len()), Some(2), "both properties exist at t2");
        // The delete of material: undone after its time, kept before it.
        delete_property(&pool, org.id, item.id, "material", Some(user.id)).await.ok();
        let t3 = last_at().await.unwrap_or(t2);
        let before_delete = properties_at(&pool, org.id, item.id, t2).await.ok();
        assert_eq!(before_delete.map(|p| p.len()), Some(2), "material existed before the delete");
        let after_delete = properties_at(&pool, org.id, item.id, t3).await.ok();
        assert_eq!(after_delete.map(|p| p.len()), Some(1), "material is gone after the delete");
        // A new set after the delete: not present before its time.
        set_property(&pool, org.id, item.id, "material", "text", &serde_json::json!("Alu"), Some(user.id))
            .await.ok();
        let t4 = last_at().await.unwrap_or(t3);
        let at_t3 = properties_at(&pool, org.id, item.id, t3).await.ok();
        assert_eq!(at_t3.map(|p| p.len()), Some(1), "the new material did not exist yet at t3");
        let at_t4 = properties_at(&pool, org.id, item.id, t4).await.ok();
        match at_t4 {
            Some(p) => {
                assert_eq!(p.len(), 2);
                assert!(p.iter().any(|(k, v)| k == "material" && v == &serde_json::json!("Alu")));
            }
            None => eprintln!("properties_at failed"),
        }
    }

    #[tokio::test]
    async fn retention_policy_round_trips_and_validates() {
        let Some(pool) = live_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping retention policy test");
            return;
        };
        if migrate(&pool).await.is_err() {
            return;
        }
        let stamp = Uuid::new_v4().to_string();
        let org = create_org(&pool, &format!("retention-{stamp}")).await.ok();
        let Some(org) = org else { eprintln!("setup: create_org failed"); return; };
        // The default keeps every version.
        let policy = get_retention_policy(&pool, org.id).await.ok();
        let Some(policy) = policy else { eprintln!("get_retention_policy failed"); return; };
        assert_eq!(policy.mode, RetentionMode::All);
        assert_eq!(policy.keep, RETENTION_KEEP_DEFAULT);
        // A counting mode round-trips.
        set_retention_policy(&pool, org.id, &RetentionPolicy { mode: RetentionMode::LastN, keep: 5 })
            .await.ok();
        let policy = get_retention_policy(&pool, org.id).await.ok();
        assert_eq!(policy.map(|p| (p.mode, p.keep)), Some((RetentionMode::LastN, 5)));
        set_retention_policy(&pool, org.id,
            &RetentionPolicy { mode: RetentionMode::ReleasedPlusLastN, keep: RETENTION_KEEP_MAX })
            .await.ok();
        let policy = get_retention_policy(&pool, org.id).await.ok();
        assert_eq!(policy.map(|p| p.mode), Some(RetentionMode::ReleasedPlusLastN));
        // A count outside the range is refused.
        assert!(set_retention_policy(&pool, org.id,
            &RetentionPolicy { mode: RetentionMode::LastN, keep: 0 }).await.is_err());
        assert!(set_retention_policy(&pool, org.id,
            &RetentionPolicy { mode: RetentionMode::LastN, keep: RETENTION_KEEP_MAX + 1 }).await.is_err());
        // Stored nonsense falls back to the default.
        sqlx::query("UPDATE organizations SET settings = '{\"retention\": {\"mode\": \"bogus\", \"keep\": -1}}' WHERE id = $1")
            .bind(org.id).execute(&pool).await.ok();
        let policy = get_retention_policy(&pool, org.id).await.ok();
        assert_eq!(policy.map(|p| p.mode), Some(RetentionMode::All));
        assert_eq!(policy.map(|p| p.keep), Some(RETENTION_KEEP_DEFAULT));
    }

    #[tokio::test]
    async fn prune_keeps_released_and_referenced_versions_and_frees_blobs() {
        let Some(pool) = live_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping prune test");
            return;
        };
        if migrate(&pool).await.is_err() {
            return;
        }
        let stamp = Uuid::new_v4().to_string();
        let org = create_org(&pool, &format!("prune-{stamp}")).await.ok();
        let Some(org) = org else { eprintln!("setup: create_org failed"); return; };
        let user = create_user(&pool, org.id, &format!("pr-{stamp}@test.dev"), "Prune", "editor", None).await.ok();
        let Some(user) = user else { eprintln!("setup: create_user failed"); return; };
        let project = create_project(&pool, org.id, &format!("prune-proj-{stamp}"), "").await.ok();
        let Some(project) = project else { eprintln!("setup: create_project failed"); return; };
        // P: four versions, nothing else. X: v1 used by Y's head. Z: v2 released.
        // W: v1 pinned by an NC program. With keep=2, P loses its two oldest and Z loses v1;
        // X's v1 and W's v1 stand (referenced and pinned), and Z's released v2 stands.
        let p = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("BE-P-{stamp}"), &[("p1", "1"), ("p2", "2"), ("p3", "3"), ("p4", "4")]).await;
        let Ok((item_p, p_versions)) = p else { eprintln!("setup P failed"); return; };
        let x = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("BE-X-{stamp}"), &[("x1", "1"), ("x2", "2"), ("x3", "3")]).await;
        let (_item_x, x_versions) = match x {
            Ok(v) => v,
            Err(e) => { eprintln!("setup X failed: {e}"); return; }
        };
        let y = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("BE-Y-{stamp}"), &[("y1", "1"), ("y2", "2")]).await;
        let Ok((_item_y, y_versions)) = y else { eprintln!("setup Y failed"); return; };
        let z = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("BE-Z-{stamp}"), &[("z1", "1"), ("z2", "2"), ("z3", "3")]).await;
        let Ok((item_z, z_versions)) = z else { eprintln!("setup Z failed"); return; };
        let w = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("BE-W-{stamp}"), &[("w1", "1"), ("w2", "2"), ("w3", "3")]).await;
        let Ok((item_w, w_versions)) = w else { eprintln!("setup W failed"); return; };
        // Y's head uses X's v1.
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 1)")
            .bind(y_versions[1].id).bind(x_versions[0].id)
            .execute(&pool).await.ok();
        // Z's v2 is released.
        sqlx::query("INSERT INTO file_revisions (item_id, label, version_id, released_by, release_note, scheme, kind) VALUES ($1, $2, $3, $4, '', 'alpha', 'production')")
            .bind(item_z.id).bind("A").bind(z_versions[1].id).bind(user.id)
            .execute(&pool).await.ok();
        // W's v1 is pinned by an NC program input.
        let nc: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO nc_programs (org_id, item_id) VALUES ($1, $2) RETURNING id")
            .bind(org.id).bind(item_w.id).fetch_one(&pool).await.ok();
        match nc {
            Some(nc) => {
                sqlx::query("INSERT INTO nc_program_inputs (nc_program_id, role, item_id, file_version_id, sha256) VALUES ($1, 'setup', $2, $3, $4)")
                    .bind(nc).bind(item_w.id).bind(w_versions[0].id).bind("w1")
                    .execute(&pool).await.ok();
            }
            None => eprintln!("setup: nc_program failed"),
        }
        set_retention_policy(&pool, org.id, &RetentionPolicy { mode: RetentionMode::LastN, keep: 2 })
            .await.ok();
        // The dry run names the plan and writes nothing.
        let plan = prune_retention(&pool, org.id, true).await.ok();
        let Some(plan) = plan else { eprintln!("prune plan failed"); return; };
        assert_eq!(plan.versions.iter().filter(|v| v.part_number.starts_with(&format!("BE-P-{stamp}"))).count(), 2,
            "P loses its two oldest");
        assert_eq!(plan.versions.iter().filter(|v| v.part_number.starts_with(&format!("BE-X-{stamp}"))).count(), 0,
            "X's v1 is referenced by Y's head");
        assert_eq!(plan.versions.iter().filter(|v| v.part_number.starts_with(&format!("BE-Z-{stamp}"))).count(), 1,
            "Z loses v1 but not the released v2");
        assert_eq!(plan.versions.iter().filter(|v| v.part_number.starts_with(&format!("BE-W-{stamp}"))).count(), 0,
            "W's v1 is pinned by the NC program");
        assert!(!plan.blobs.is_empty(), "the blobs of the removed versions are freed");
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM file_versions v JOIN files f ON f.id = v.file_id
              JOIN items i ON i.id = f.item_id WHERE i.org_id = $1")
            .bind(org.id).fetch_one(&pool).await.unwrap_or(0);
        assert_eq!(total, 15, "the dry run wrote nothing");
        // The run removes them.
        let done = prune_retention(&pool, org.id, false).await.ok();
        let Some(done) = done else { eprintln!("prune failed"); return; };
        assert_eq!(done.versions.len(), plan.versions.len());
        assert_eq!(done.versions.len(), 3, "P's two oldest and Z's v1");
        let left: Vec<(String, i32)> = sqlx::query_as(
            "SELECT i.part_number, v.seq FROM file_versions v JOIN files f ON f.id = v.file_id JOIN items i ON i.id = f.item_id WHERE i.org_id = $1 ORDER BY i.part_number, v.seq")
            .bind(org.id).fetch_all(&pool).await.unwrap_or_default();
        let seqs = |prefix: &str| -> Vec<i32> {
            left.iter().filter(|(pn, _)| pn.starts_with(prefix)).map(|(_, s)| *s).collect()
        };
        assert_eq!(seqs(&format!("BE-P-{stamp}")), vec![3, 4], "P keeps its two newest");
        assert_eq!(seqs(&format!("BE-X-{stamp}")), vec![1, 2, 3], "X keeps the referenced v1");
        assert_eq!(seqs(&format!("BE-Z-{stamp}")), vec![2, 3], "Z keeps the released v2 and v3");
        assert_eq!(seqs(&format!("BE-W-{stamp}")), vec![1, 2, 3], "W keeps the pinned v1");
        // The chain links to the removed versions are nulled, not left dangling: P-v3 no longer
        // names removed P-v2, while P-v4 keeps P-v3. Z keeps its link to the released v2; its
        // link to removed v1 is gone.
        let p_links: Vec<Option<Uuid>> = sqlx::query_scalar(
            "SELECT v.base_version_id FROM file_versions v JOIN files f ON f.id = v.file_id
              WHERE f.item_id = $1 ORDER BY v.seq",
        )
        .bind(item_p.id)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
        assert_eq!(p_links, vec![None, Some(p_versions[2].id)],
            "P-v3's link to the removed v2 is nulled; P-v4 keeps v3");
        let z_links: Vec<Option<Uuid>> = sqlx::query_scalar(
            "SELECT v.base_version_id FROM file_versions v JOIN files f ON f.id = v.file_id
              WHERE f.item_id = $1 ORDER BY v.seq",
        )
        .bind(item_z.id)
        .fetch_all(&pool)
        .await
        .unwrap_or_default();
        assert_eq!(z_links, vec![None, Some(z_versions[1].id)],
            "Z-v2's link to the removed v1 is nulled; Z-v3 keeps the released v2");
        // The blob rows of the removed versions are gone; the rest stand.
        let blobs_left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM file_blobs WHERE org_id = $1")
            .bind(org.id).fetch_one(&pool).await.unwrap_or(0);
        assert_eq!(blobs_left, 12, "15 blobs before, the 3 of the removed versions gone");
        // A pruning with "keep every version" removes nothing.
        set_retention_policy(&pool, org.id, &RetentionPolicy { mode: RetentionMode::All, keep: 2 })
            .await.ok();
        let none = prune_retention(&pool, org.id, false).await.ok();
        assert_eq!(none.as_ref().map(|o| o.versions.len()), Some(0));
        assert_eq!(none.as_ref().map(|o| o.blobs.len()), Some(0));
    }

    #[tokio::test]
    async fn storage_usage_counts_the_vault_and_what_nothing_references() {
        let Some(pool) = live_pool().await else {
            eprintln!("PDM_TEST_DATABASE_URL not set; skipping storage usage test");
            return;
        };
        if migrate(&pool).await.is_err() {
            return;
        }
        let stamp = Uuid::new_v4().to_string();
        let org = create_org(&pool, &format!("usage-{stamp}")).await.ok();
        let Some(org) = org else { eprintln!("setup: create_org failed"); return; };
        let user = create_user(&pool, org.id, &format!("u-{stamp}@test.dev"), "Usage", "editor", None).await.ok();
        let Some(user) = user else { eprintln!("setup: create_user failed"); return; };
        let project = create_project(&pool, org.id, &format!("usage-proj-{stamp}"), "").await.ok();
        let Some(project) = project else { eprintln!("setup: create_project failed"); return; };
        let setup = item_with_versions(&pool, org.id, project.id, user.id,
            &format!("BE-U-{stamp}"), &[("u1", "1")]).await;
        let Ok((_item, versions)) = setup else { eprintln!("setup failed"); return; };
        // An orphan blob (uploaded, never checked in) and the version's thumbnail blob.
        upload_blob(&pool, org.id, "u2", 20, "u2").await.ok();
        let thumb = upload_blob(&pool, org.id, "u3", 30, "u3").await.ok();
        if thumb.is_some() {
            store_thumbnail(&pool, versions[0].id, "u3", 30).await.ok();
        }
        let usage = match storage_usage(&pool, org.id).await {
            Ok(u) => u,
            Err(e) => { eprintln!("storage_usage failed: {e}"); return; }
        };
        assert_eq!(usage.blobs, 3);
        assert_eq!(usage.bytes, 10 + 20 + 30);
        assert_eq!(usage.versions, 1);
        assert_eq!(usage.unreferenced_blobs, 1, "only the orphan");
        assert_eq!(usage.unreferenced_bytes, 20);
    }
}

#[cfg(test)]
mod worker_limit_parse {
    use super::{parse_worker_cpu_cores, parse_worker_max_tasks};

    #[test]
    fn accepts_the_range_a_host_admin_can_save() {
        assert!(matches!(parse_worker_max_tasks(1), Ok(1)));
        assert!(matches!(parse_worker_max_tasks(64), Ok(64)));
        assert!(matches!(parse_worker_cpu_cores(0), Ok(0)));
        assert!(matches!(parse_worker_cpu_cores(256), Ok(256)));
        assert!(parse_worker_max_tasks(0).is_err());
        assert!(parse_worker_max_tasks(65).is_err());
        assert!(parse_worker_cpu_cores(-1).is_err());
        assert!(parse_worker_cpu_cores(257).is_err());
    }
}

// ── Sign-in throttle (migration 37) ─────────────────────────────────────

/// A sign-in throttle row: failures so far, and the wait or hold they caused.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SignInFailures {
    pub key: String,
    pub failures: i32,
    pub first_at: DateTime<Utc>,
    pub last_at: DateTime<Utc>,
    pub locked_until: Option<DateTime<Utc>>,
    pub held: bool,
}

pub async fn sign_in_failures(pool: &PgPool, key: &str) -> Result<Option<SignInFailures>, PdmError> {
    sqlx::query_as::<_, SignInFailures>(
        "SELECT key, failures, first_at, last_at, locked_until, held FROM sign_in_failures WHERE key = $1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Count one more failed attempt on `key` in one statement, so attempts made at the same time are
/// all counted. The count starts again at 1 when the last failure is older than
/// `restart_if_last_before`, or when the first failure is older than `restart_if_first_before`.
/// Returns the count and when it started.
pub async fn bump_sign_in_failures(
    pool: &PgPool,
    key: &str,
    restart_if_last_before: Option<DateTime<Utc>>,
    restart_if_first_before: Option<DateTime<Utc>>,
) -> Result<(i32, DateTime<Utc>), PdmError> {
    // Rows a day old that hold nothing back are no longer needed.
    sqlx::query(
        "DELETE FROM sign_in_failures
          WHERE last_at < now() - interval '1 day' AND NOT held
            AND (locked_until IS NULL OR locked_until < now())",
    )
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    sqlx::query_as::<_, (i32, DateTime<Utc>)>(
        "INSERT INTO sign_in_failures AS f (key, failures, first_at, last_at)
         VALUES ($1, 1, now(), now())
         ON CONFLICT (key) DO UPDATE SET
             failures = CASE WHEN f.last_at < $2 OR f.first_at < $3 THEN 1
                             ELSE LEAST(f.failures, 1000000) + 1 END,
             first_at = CASE WHEN f.last_at < $2 OR f.first_at < $3 THEN now() ELSE f.first_at END,
             last_at = now()
         RETURNING failures, first_at",
    )
    .bind(key)
    .bind(restart_if_last_before)
    .bind(restart_if_first_before)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Make the next attempts on `key` wait until `locked_until`. A longer wait already set is kept.
/// `held` stops sign-in until an administrator clears it or the password is set again.
pub async fn set_sign_in_lock(
    pool: &PgPool,
    key: &str,
    locked_until: Option<DateTime<Utc>>,
    held: bool,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE sign_in_failures
            SET locked_until = CASE WHEN $2::timestamptz IS NOT NULL
                                     AND (locked_until IS NULL OR locked_until < $2) THEN $2
                                    ELSE locked_until END,
                held = held OR $3
          WHERE key = $1",
    )
    .bind(key)
    .bind(locked_until)
    .bind(held)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Forget a key's failures. True when there was something to forget.
pub async fn clear_sign_in_failures(pool: &PgPool, key: &str) -> Result<bool, PdmError> {
    let done = sqlx::query("DELETE FROM sign_in_failures WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// The longest password the server takes, in characters. Longer ones are refused, and a sign-in
/// with one is a wrong password, before any hashing.
pub const MAX_PASSWORD_CHARS: usize = 1024;

/// The throttle key for an account sign-in. The key uses only what the request states, so the
/// key never shows whether a row matched. No organization: `account:<email>`. With one:
/// `account:<organization id>:<email>`.
pub fn sign_in_key(email: &str, org_id: Option<Uuid>) -> String {
    match org_id {
        None => format!("account:{}", email.trim().to_lowercase()),
        Some(org) => format!("account:{org}:{}", email.trim().to_lowercase()),
    }
}

/// The throttle key for a sign-in that names an organization that does not exist:
/// `account:name:<organization name>:<email>`.
pub fn sign_in_key_org_name(email: &str, org_name: &str) -> String {
    format!("account:name:{org_name}:{}", email.trim().to_lowercase())
}

/// Forget a user's failed sign-ins: always the key for the user's own organization, and the key
/// with no organization only when no user in another organization has the same email (that key
/// is shared by every organization's user with the email). True when any row went.
pub async fn clear_sign_in_failures_for_user(pool: &PgPool, org_id: Uuid, email: &str) -> Result<bool, PdmError> {
    let mut conn = pool.acquire().await.map_err(PdmError::Db)?;
    clear_sign_in_failures_in(&mut conn, org_id, email).await
}

/// [`clear_sign_in_failures_for_user`] on one connection, so a caller can clear inside its own
/// transaction.
async fn clear_sign_in_failures_in(conn: &mut sqlx::PgConnection, org_id: Uuid, email: &str) -> Result<bool, PdmError> {
    let done = sqlx::query(
        "DELETE FROM sign_in_failures
          WHERE key = $2
             OR (key = $1 AND NOT EXISTS (
                   SELECT 1 FROM users
                    WHERE lower(trim(email)) = lower(trim($3)) AND org_id <> $4))",
    )
    .bind(sign_in_key(email, None))
    .bind(sign_in_key(email, Some(org_id)))
    .bind(email)
    .bind(org_id)
    .execute(&mut *conn)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// The result of taking an account's sign-in slot before the password is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInSlot {
    /// This attempt may be checked. `failures`, `locked_until` and `held` are what the row holds
    /// now, which is what this attempt sets if it fails.
    Granted { failures: i32, locked_until: Option<DateTime<Utc>>, held: bool },
    /// The account waits until `until`. Nothing changed.
    Waiting { until: DateTime<Utc> },
    /// The account is held. Nothing changed.
    Held,
}

/// Take the account's sign-in slot before the password is checked. The row is locked for the
/// length of one transaction, so attempts sent at the same time take turns. The count starts
/// again at 1 when the last failure is older than `restart_if_last_before`. `plan` gets the new
/// count and returns the wait it sets and whether it holds the account.
pub async fn take_sign_in_slot(
    pool: &PgPool,
    key: &str,
    restart_if_last_before: DateTime<Utc>,
    plan: impl Fn(i32) -> (Option<DateTime<Utc>>, bool),
) -> Result<SignInSlot, PdmError> {
    // Rows a day old that hold nothing back are no longer needed.
    sqlx::query(
        "DELETE FROM sign_in_failures
          WHERE last_at < now() - interval '1 day' AND NOT held
            AND (locked_until IS NULL OR locked_until < now())",
    )
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // One upsert creates the row if needed and locks it for this transaction. A separate select
    // could miss a row that another request's stale-row delete removed in between.
    let (failures, last_at, locked_until, held) = sqlx::query_as::<
        _,
        (i32, DateTime<Utc>, Option<DateTime<Utc>>, bool),
    >(
        "INSERT INTO sign_in_failures (key, failures, first_at, last_at)
         VALUES ($1, 0, now(), now())
         ON CONFLICT (key) DO UPDATE SET key = EXCLUDED.key
         RETURNING failures, last_at, locked_until, held",
    )
    .bind(key)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let now = Utc::now();
    if held {
        return Ok(SignInSlot::Held);
    }
    if let Some(until) = locked_until.filter(|u| *u > now) {
        return Ok(SignInSlot::Waiting { until });
    }
    let restart = last_at < restart_if_last_before;
    let count = if restart { 1 } else { failures.min(1_000_000) + 1 };
    let (until, plan_held) = plan(count);
    let held_after = held || plan_held;
    sqlx::query(
        "UPDATE sign_in_failures
            SET failures = $2,
                first_at = CASE WHEN $3 THEN now() ELSE first_at END,
                last_at = now(),
                locked_until = CASE WHEN $4::timestamptz IS NOT NULL
                                     AND (locked_until IS NULL OR locked_until < $4) THEN $4
                                    ELSE locked_until END,
                held = $5
          WHERE key = $1",
    )
    .bind(key)
    .bind(count)
    .bind(restart)
    .bind(until)
    .bind(held_after)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(SignInSlot::Granted { failures: count, locked_until: until, held: held_after })
}

// ── Company sign-in (OpenID Connect) ─────────────────────────────────────
//
// Hashes are computed by the caller (SHA-256 hex). Every expiry uses the database clock (now()),
// so the app clock never mixes in.

/// The values a sign-in flow needs when the provider redirects back. The nonce and the PKCE
/// verifier are secrets of the flow: the Debug output hides them.
#[derive(Clone, sqlx::FromRow)]
pub struct OidcFlowTaken {
    pub id: Uuid,
    pub nonce: String,
    pub pkce_verifier: String,
    pub browser_hash: String,
    pub return_path: String,
}

impl std::fmt::Debug for OidcFlowTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcFlowTaken")
            .field("id", &self.id)
            .field("nonce", &"<hidden>")
            .field("pkce_verifier", &"<hidden>")
            .field("browser_hash", &self.browser_hash)
            .field("return_path", &self.return_path)
            .finish()
    }
}

/// The values for a new sign-in flow. The caller hashes the state and the browser secret.
pub struct NewOidcFlow<'a> {
    pub state_hash: &'a str,
    pub nonce: &'a str,
    pub pkce_verifier: &'a str,
    pub browser_hash: &'a str,
    pub return_path: &'a str,
    pub client_addr: &'a str,
}

/// The number of sign-in flows that have not expired: all of them, and those from one address.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct OidcFlowCounts {
    pub total: i64,
    pub from_addr: i64,
}

/// What the hand-off collect needs from a flow.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OidcHandoff {
    pub browser_hash: String,
    pub user_id: Option<Uuid>,
    pub return_path: String,
}

/// A link between a PDM user and one account at a provider (issuer and subject).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserIdentity {
    pub id: Uuid,
    pub user_id: Uuid,
    pub issuer: String,
    pub subject: String,
    pub email_at_link: String,
    pub created_at: DateTime<Utc>,
    pub confirmed_at: Option<DateTime<Utc>>,
    pub confirmed_by: Option<Uuid>,
}

/// The facts of a user that the link rules need. `email` is the email in PDM.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SsoUserFacts {
    pub id: Uuid,
    pub email: String,
    /// 'staff' | 'outside'
    pub kind: String,
    /// 'viewer' | 'operator' | 'editor' | 'admin'
    pub role: String,
    pub is_host_admin: bool,
    pub active: bool,
    /// 'password' | 'sso'
    pub sign_in: String,
}

/// Stores a new sign-in flow. It expires 10 minutes from now (database clock).
pub async fn insert_oidc_flow(pool: &PgPool, flow: &NewOidcFlow<'_>) -> Result<Uuid, PdmError> {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO oidc_flows
             (state_hash, nonce, pkce_verifier, browser_hash, return_path, client_addr, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, now() + interval '10 minutes')
         RETURNING id",
    )
    .bind(flow.state_hash)
    .bind(flow.nonce)
    .bind(flow.pkce_verifier)
    .bind(flow.browser_hash)
    .bind(flow.return_path)
    .bind(flow.client_addr)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Counts the sign-in flows in progress (not expired and not yet used at the callback), in total
/// and from one client address. Finished sign-ins do not count.
pub async fn count_unexpired_oidc_flows(
    pool: &PgPool,
    client_addr: &str,
) -> Result<OidcFlowCounts, PdmError> {
    sqlx::query_as::<_, OidcFlowCounts>(
        "SELECT count(*) AS total,
                count(*) FILTER (WHERE client_addr = $1) AS from_addr
           FROM oidc_flows
          WHERE expires_at > now() AND used_at IS NULL",
    )
    .bind(client_addr)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Deletes the sign-in flows created more than 1 hour ago. Returns how many were deleted.
pub async fn delete_old_oidc_flows(pool: &PgPool) -> Result<u64, PdmError> {
    sqlx::query("DELETE FROM oidc_flows WHERE created_at < now() - interval '1 hour'")
        .execute(pool)
        .await
        .map(|done| done.rows_affected())
        .map_err(PdmError::Db)
}

/// Takes the flow with this state hash, if it is unused and unexpired, and marks it used in the
/// same statement. A second call with the same hash finds nothing.
pub async fn take_oidc_flow_by_state(
    pool: &PgPool,
    state_hash: &str,
) -> Result<Option<OidcFlowTaken>, PdmError> {
    sqlx::query_as::<_, OidcFlowTaken>(
        "UPDATE oidc_flows SET used_at = now()
          WHERE state_hash = $1 AND used_at IS NULL AND expires_at > now()
         RETURNING id, nonce, pkce_verifier, browser_hash, return_path",
    )
    .bind(state_hash)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Sets the hand-off of a flow: its hash, a 60 second expiry (database clock), and the user.
/// Returns false when no flow has this id.
pub async fn set_oidc_flow_handoff(
    pool: &PgPool,
    flow_id: Uuid,
    handoff_hash: &str,
    user_id: Uuid,
) -> Result<bool, PdmError> {
    let done = sqlx::query(
        "UPDATE oidc_flows
            SET handoff_hash = $2,
                handoff_expires_at = now() + interval '60 seconds',
                user_id = $3
          WHERE id = $1",
    )
    .bind(flow_id)
    .bind(handoff_hash)
    .bind(user_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Takes the flow with this hand-off hash, if it is not collected and not expired, and marks it
/// collected in the same statement. The caller checks the browser secret against `browser_hash`.
/// The take happens before that check, so a wrong browser secret still uses the hand-off.
pub async fn take_oidc_flow_by_handoff(
    pool: &PgPool,
    handoff_hash: &str,
) -> Result<Option<OidcHandoff>, PdmError> {
    sqlx::query_as::<_, OidcHandoff>(
        "UPDATE oidc_flows SET collected_at = now()
          WHERE handoff_hash = $1 AND collected_at IS NULL AND handoff_expires_at > now()
         RETURNING browser_hash, user_id, return_path",
    )
    .bind(handoff_hash)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The identity for one provider account, if any.
pub async fn get_user_identity(
    pool: &PgPool,
    issuer: &str,
    subject: &str,
) -> Result<Option<UserIdentity>, PdmError> {
    sqlx::query_as::<_, UserIdentity>(
        "SELECT id, user_id, issuer, subject, email_at_link, created_at, confirmed_at, confirmed_by
           FROM user_identities WHERE issuer = $1 AND subject = $2",
    )
    .bind(issuer)
    .bind(subject)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// All identities of one user (at most one per issuer).
pub async fn list_user_identities(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<Vec<UserIdentity>, PdmError> {
    sqlx::query_as::<_, UserIdentity>(
        "SELECT id, user_id, issuer, subject, email_at_link, created_at, confirmed_at, confirmed_by
           FROM user_identities WHERE user_id = $1 ORDER BY created_at, id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Stores an identity. `confirmed` true sets `confirmed_at` now and leaves `confirmed_by` empty.
/// Returns None when nothing was stored: the subject already has a user, or the user already has
/// an identity for this issuer (`ON CONFLICT DO NOTHING`).
pub async fn insert_user_identity(
    pool: &PgPool,
    user_id: Uuid,
    issuer: &str,
    subject: &str,
    email_at_link: &str,
    confirmed: bool,
) -> Result<Option<UserIdentity>, PdmError> {
    sqlx::query_as::<_, UserIdentity>(
        "INSERT INTO user_identities
             (user_id, issuer, subject, email_at_link, confirmed_at)
         VALUES ($1, $2, $3, $4, CASE WHEN $5 THEN now() ELSE NULL END)
         ON CONFLICT DO NOTHING
         RETURNING id, user_id, issuer, subject, email_at_link, created_at, confirmed_at, confirmed_by",
    )
    .bind(user_id)
    .bind(issuer)
    .bind(subject)
    .bind(email_at_link)
    .bind(confirmed)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Confirms a pending identity. Returns false when the identity is missing, already confirmed, or
/// `confirmed_by` is the identity's own user (the user may not confirm their own link).
pub async fn confirm_user_identity(
    pool: &PgPool,
    identity_id: Uuid,
    confirmed_by: Uuid,
) -> Result<bool, PdmError> {
    let done = sqlx::query(
        "UPDATE user_identities SET confirmed_at = now(), confirmed_by = $2
          WHERE id = $1 AND confirmed_at IS NULL AND user_id <> $2",
    )
    .bind(identity_id)
    .bind(confirmed_by)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Removes every identity of one user. Returns how many were removed.
pub async fn delete_user_identities(pool: &PgPool, user_id: Uuid) -> Result<u64, PdmError> {
    sqlx::query("DELETE FROM user_identities WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .map(|done| done.rows_affected())
        .map_err(PdmError::Db)
}

/// The users of the organization with this name whose email equals `email` (case-insensitive).
/// Staff and outside users both appear, in creation order. A caller that needs one user must
/// choose by `kind` itself.
pub async fn find_users_by_email_in_org(
    pool: &PgPool,
    org_name: &str,
    email: &str,
) -> Result<Vec<SsoUserFacts>, PdmError> {
    sqlx::query_as::<_, SsoUserFacts>(
        "SELECT u.id, u.email, u.kind, u.role, u.is_host_admin, u.active, u.sign_in
           FROM users u
           JOIN organizations o ON o.id = u.org_id
          WHERE o.name = $1 AND lower(u.email) = lower($2)
          ORDER BY u.created_at, u.id",
    )
    .bind(org_name)
    .bind(email)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// The facts of one user, by id.
pub async fn get_user_sso_facts(
    pool: &PgPool,
    user_id: Uuid,
) -> Result<Option<SsoUserFacts>, PdmError> {
    sqlx::query_as::<_, SsoUserFacts>(
        "SELECT id, email, kind, role, is_host_admin, active, sign_in FROM users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// How a user signs in: 'password' or 'sso'. None when the user does not exist.
pub async fn get_user_sign_in(pool: &PgPool, user_id: Uuid) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar::<_, String>("SELECT sign_in FROM users WHERE id = $1")
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Sets how a user signs in. The caller checks the value and the rules first. Returns false when
/// the user does not exist.
pub async fn set_user_sign_in(
    pool: &PgPool,
    user_id: Uuid,
    sign_in: &str,
) -> Result<bool, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let done = sqlx::query("UPDATE users SET sign_in = $2 WHERE id = $1")
        .bind(user_id)
        .bind(sign_in)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    // Leaver sync (SCIM) links only company sign-in staff. A move to another method drops the link,
    // in the same transaction (see `scim`).
    if sign_in != "sso" {
        crate::scim::clear_links_to_user(&mut tx, user_id).await?;
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// The id of the organization with this name, if any.
pub async fn find_org_id_by_name(pool: &PgPool, name: &str) -> Result<Option<Uuid>, PdmError> {
    sqlx::query_scalar::<_, Uuid>("SELECT id FROM organizations WHERE name = $1")
        .bind(name)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)
}

/// Each user's sign-in method in one organization, for the admin user list (one batched query).
pub async fn sign_in_methods(pool: &PgPool, org_id: Uuid) -> Result<Vec<(Uuid, String)>, PdmError> {
    sqlx::query_as::<_, (Uuid, String)>("SELECT id, sign_in FROM users WHERE org_id = $1")
        .bind(org_id)
        .fetch_all(pool)
        .await
        .map_err(PdmError::Db)
}

/// Every identity of the organization's users, oldest first (one batched query for the admin
/// user list).
pub async fn list_org_identities(pool: &PgPool, org_id: Uuid) -> Result<Vec<UserIdentity>, PdmError> {
    sqlx::query_as::<_, UserIdentity>(
        "SELECT i.id, i.user_id, i.issuer, i.subject, i.email_at_link, i.created_at,
                i.confirmed_at, i.confirmed_by
           FROM user_identities i
           JOIN users u ON u.id = i.user_id
          WHERE u.org_id = $1
          ORDER BY i.created_at, i.id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

// ── Mail through a connected mailbox ─────────────────────────────────────
//
// The caller seals every token before it reaches this module (secrets.rs), so the database holds
// only sealed values. Every expiry uses the database clock (now()).

/// One mailbox connection of an org. The sealed fields hold no plain token. The Debug output
/// hides them anyway.
#[derive(Clone, sqlx::FromRow)]
pub struct MailOAuthConnection {
    pub org_id: Uuid,
    /// 'google' | 'oidc'
    pub kind: String,
    pub issuer: String,
    pub client_id: String,
    pub account_email: String,
    pub refresh_token_sealed: String,
    pub access_token_sealed: Option<String>,
    pub access_expires_at: Option<DateTime<Utc>>,
    /// 'ok' | 'reconnect'
    pub status: String,
    /// The JMAP session address of a JMAP `oidc` connection. It is empty for Google.
    pub jmap_session_url: String,
    /// A fixed reason word, never provider text.
    pub last_error: Option<String>,
    pub connected_by: Option<Uuid>,
    pub connected_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl std::fmt::Debug for MailOAuthConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailOAuthConnection")
            .field("org_id", &self.org_id)
            .field("kind", &self.kind)
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("account_email", &self.account_email)
            .field("refresh_token_sealed", &"<hidden>")
            .field("access_token_sealed", &self.access_token_sealed.as_ref().map(|_| "<hidden>"))
            .field("access_expires_at", &self.access_expires_at)
            .field("status", &self.status)
            .field("last_error", &self.last_error)
            .field("connected_by", &self.connected_by)
            .field("connected_at", &self.connected_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// The values for a new or replaced connection. The caller seals the tokens.
pub struct NewMailOAuthConnection<'a> {
    pub org_id: Uuid,
    pub kind: &'a str,
    pub issuer: &'a str,
    pub client_id: &'a str,
    pub account_email: &'a str,
    pub refresh_token_sealed: &'a str,
    pub access_token_sealed: Option<&'a str>,
    pub access_expires_at: Option<DateTime<Utc>>,
    pub jmap_session_url: &'a str,
    pub connected_by: Option<Uuid>,
}

/// The connection of an org, if any.
pub async fn get_mail_oauth_connection(
    pool: &PgPool,
    org_id: Uuid,
) -> Result<Option<MailOAuthConnection>, PdmError> {
    sqlx::query_as::<_, MailOAuthConnection>(
        "SELECT org_id, kind, issuer, client_id, account_email, refresh_token_sealed,
                access_token_sealed, access_expires_at, status, last_error, connected_by,
                connected_at, updated_at, jmap_session_url
           FROM mail_oauth_connections WHERE org_id = $1",
    )
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Stores the connection of an org, replacing any earlier one. The status becomes 'ok' and the
/// last error clears.
pub async fn upsert_mail_oauth_connection<'e, E>(exec: E, c: &NewMailOAuthConnection<'_>) -> Result<(), PdmError>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query(
        "INSERT INTO mail_oauth_connections
             (org_id, kind, issuer, client_id, account_email, refresh_token_sealed,
              access_token_sealed, access_expires_at, status, last_error, connected_by, jmap_session_url)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'ok', NULL, $9, $10)
         ON CONFLICT (org_id) DO UPDATE SET
             kind = EXCLUDED.kind,
             issuer = EXCLUDED.issuer,
             client_id = EXCLUDED.client_id,
             account_email = EXCLUDED.account_email,
             refresh_token_sealed = EXCLUDED.refresh_token_sealed,
             access_token_sealed = EXCLUDED.access_token_sealed,
             access_expires_at = EXCLUDED.access_expires_at,
             status = 'ok',
             last_error = NULL,
             connected_by = EXCLUDED.connected_by,
             jmap_session_url = EXCLUDED.jmap_session_url,
             connected_at = now(),
             updated_at = now()",
    )
    .bind(c.org_id)
    .bind(c.kind)
    .bind(c.issuer)
    .bind(c.client_id)
    .bind(c.account_email)
    .bind(c.refresh_token_sealed)
    .bind(c.access_token_sealed)
    .bind(c.access_expires_at)
    .bind(c.connected_by)
    .bind(c.jmap_session_url)
    .execute(exec)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// Removes the connection of an org. Returns false when the org had none.
pub async fn delete_mail_oauth_connection(pool: &PgPool, org_id: Uuid) -> Result<bool, PdmError> {
    let done = sqlx::query("DELETE FROM mail_oauth_connections WHERE org_id = $1")
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Sets the status of the connection and its fixed last error word. It runs on a pool or inside
/// a transaction, so the refresh can commit the status before it returns an error. Returns false
/// when the org has no connection.
pub async fn set_mail_oauth_status<'e, E>(
    exec: E,
    org_id: Uuid,
    status: &str,
    last_error: Option<&str>,
) -> Result<bool, PdmError>
where
    E: sqlx::PgExecutor<'e>,
{
    let done = sqlx::query(
        "UPDATE mail_oauth_connections
            SET status = $2, last_error = $3, updated_at = now()
          WHERE org_id = $1",
    )
    .bind(org_id)
    .bind(status)
    .bind(last_error)
    .execute(exec)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Locks the connection row of an org (SELECT ... FOR UPDATE) inside the caller's transaction.
/// Two refreshes of one org wait here, so only one of them refreshes. The lock lasts until the
/// transaction ends.
pub async fn lock_mail_oauth_connection(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
) -> Result<Option<MailOAuthConnection>, PdmError> {
    sqlx::query_as::<_, MailOAuthConnection>(
        "SELECT org_id, kind, issuer, client_id, account_email, refresh_token_sealed,
                access_token_sealed, access_expires_at, status, last_error, connected_by,
                connected_at, updated_at, jmap_session_url
           FROM mail_oauth_connections WHERE org_id = $1 FOR UPDATE",
    )
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)
}

/// Saves a renewed access token inside the refresh transaction. A rotated refresh token is saved
/// too when `refresh_token_sealed` is given.
pub async fn save_mail_oauth_tokens(
    tx: &mut sqlx::PgConnection,
    org_id: Uuid,
    access_token_sealed: &str,
    access_expires_at: Option<DateTime<Utc>>,
    refresh_token_sealed: Option<&str>,
) -> Result<(), PdmError> {
    sqlx::query(
        "UPDATE mail_oauth_connections
            SET access_token_sealed = $2,
                access_expires_at = $3,
                refresh_token_sealed = COALESCE($4, refresh_token_sealed),
                updated_at = now()
          WHERE org_id = $1",
    )
    .bind(org_id)
    .bind(access_token_sealed)
    .bind(access_expires_at)
    .bind(refresh_token_sealed)
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    Ok(())
}

/// The mail settings of an org, read inside the caller's transaction with the org row locked
/// (`FOR UPDATE`). A settings save waits for this transaction, so the check and the write of a
/// connection see the same settings.
pub async fn get_mail_settings_locked(tx: &mut sqlx::PgConnection, org_id: Uuid) -> Result<serde_json::Value, PdmError> {
    let v: Option<serde_json::Value> = sqlx::query_scalar::<_, Option<serde_json::Value>>(
        "SELECT settings->'mail' FROM organizations WHERE id = $1 FOR UPDATE",
    )
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?
    .flatten();
    Ok(v.unwrap_or_else(|| serde_json::json!({})))
}

/// The values for a new connect flow. The caller hashes the state and the browser secret.
pub struct NewMailOAuthFlow<'a> {
    pub org_id: Uuid,
    pub admin_user_id: Uuid,
    pub state_hash: &'a str,
    pub nonce: &'a str,
    pub pkce_verifier: &'a str,
    pub browser_hash: &'a str,
    /// The connection the flow makes: 'google' | 'oidc', its issuer, client ID and JMAP session
    /// address. Collect refuses when the settings differ from these.
    pub kind: &'a str,
    pub issuer: &'a str,
    pub client_id: &'a str,
    pub jmap_session_url: &'a str,
}

/// What the callback needs from a connect flow. The nonce and the PKCE verifier are secrets of
/// the flow: the Debug output hides them.
#[derive(Clone, sqlx::FromRow)]
pub struct MailOAuthFlowTaken {
    pub id: Uuid,
    pub org_id: Uuid,
    pub admin_user_id: Uuid,
    pub nonce: String,
    pub pkce_verifier: String,
    pub browser_hash: String,
    pub kind: String,
    pub issuer: String,
    pub client_id: String,
    pub jmap_session_url: String,
}

impl std::fmt::Debug for MailOAuthFlowTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailOAuthFlowTaken")
            .field("id", &self.id)
            .field("org_id", &self.org_id)
            .field("admin_user_id", &self.admin_user_id)
            .field("nonce", &"<hidden>")
            .field("pkce_verifier", &"<hidden>")
            .field("browser_hash", &self.browser_hash)
            .finish()
    }
}

/// What the collect call gets for a hand-off. `result_sealed` is the sealed JSON of the connection
/// (purpose `mail.oauth_flow_result`). The Debug output hides it.
#[derive(Clone, sqlx::FromRow)]
pub struct MailOAuthHandoff {
    pub org_id: Uuid,
    pub admin_user_id: Uuid,
    pub browser_hash: String,
    pub result_sealed: Option<String>,
    pub kind: String,
    pub issuer: String,
    pub client_id: String,
    pub jmap_session_url: String,
}

impl std::fmt::Debug for MailOAuthHandoff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailOAuthHandoff")
            .field("org_id", &self.org_id)
            .field("admin_user_id", &self.admin_user_id)
            .field("browser_hash", &self.browser_hash)
            .field("result_sealed", &self.result_sealed.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

/// The connect flows in progress (not expired and not yet used at the callback): all of them,
/// and those of one admin.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct MailOAuthFlowCounts {
    pub total: i64,
    pub per_admin: i64,
}

/// Stores a new connect flow. It expires 10 minutes from now (database clock).
pub async fn insert_mail_oauth_flow(pool: &PgPool, flow: &NewMailOAuthFlow<'_>) -> Result<Uuid, PdmError> {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO mail_oauth_flows
             (org_id, admin_user_id, state_hash, nonce, pkce_verifier, browser_hash, kind, issuer,
              client_id, jmap_session_url, expires_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now() + interval '10 minutes')
         RETURNING id",
    )
    .bind(flow.org_id)
    .bind(flow.admin_user_id)
    .bind(flow.state_hash)
    .bind(flow.nonce)
    .bind(flow.pkce_verifier)
    .bind(flow.browser_hash)
    .bind(flow.kind)
    .bind(flow.issuer)
    .bind(flow.client_id)
    .bind(flow.jmap_session_url)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Counts the connect flows in progress, in total and for one admin.
pub async fn count_mail_oauth_flows(pool: &PgPool, admin_user_id: Uuid) -> Result<MailOAuthFlowCounts, PdmError> {
    sqlx::query_as::<_, MailOAuthFlowCounts>(
        "SELECT count(*) AS total,
                count(*) FILTER (WHERE admin_user_id = $1) AS per_admin
           FROM mail_oauth_flows
          WHERE expires_at > now() AND used_at IS NULL",
    )
    .bind(admin_user_id)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// Deletes the connect flows that are no longer needed. An uncollected flow holds a sealed live
/// refresh token, so this runs on every start and callback. Returns how many were deleted.
pub async fn delete_old_mail_oauth_flows(pool: &PgPool) -> Result<u64, PdmError> {
    // A flow holds a nonce, a verifier and maybe a sealed result. It goes when its hand-off ended
    // (a minute of slack), when it was used or collected after its 10 minutes, or, as a backstop,
    // when it is an hour old. A used flow stays for 2 minutes after it was used, so a slow token
    // exchange cannot lose its flow, and keeps a live hand-off until that hand-off ends.
    sqlx::query(
        "DELETE FROM mail_oauth_flows
          WHERE created_at < now() - interval '1 hour'
             OR (handoff_expires_at IS NOT NULL AND handoff_expires_at < now() - interval '1 minute')
             OR (used_at IS NOT NULL AND used_at < now() - interval '2 minutes'
                 AND (handoff_expires_at IS NULL OR handoff_expires_at < now()))
             OR (expires_at < now() AND collected_at IS NOT NULL)",
    )
        .execute(pool)
        .await
        .map(|done| done.rows_affected())
        .map_err(PdmError::Db)
}

/// Takes the flow with this state hash, if it is unused and unexpired, and marks it used in the
/// same statement. A second call with the same hash finds nothing.
pub async fn take_mail_oauth_flow_by_state(
    pool: &PgPool,
    state_hash: &str,
) -> Result<Option<MailOAuthFlowTaken>, PdmError> {
    sqlx::query_as::<_, MailOAuthFlowTaken>(
        "UPDATE mail_oauth_flows SET used_at = now()
          WHERE state_hash = $1 AND used_at IS NULL AND expires_at > now()
         RETURNING id, org_id, admin_user_id, nonce, pkce_verifier, browser_hash, kind, issuer, client_id,
                   jmap_session_url",
    )
    .bind(state_hash)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// Sets the hand-off of a flow: its hash, a 60 second expiry (database clock), and the sealed
/// result. Returns false when no flow has this id.
pub async fn set_mail_oauth_flow_handoff(
    pool: &PgPool,
    flow_id: Uuid,
    handoff_hash: &str,
    result_sealed: &str,
) -> Result<bool, PdmError> {
    let done = sqlx::query(
        "UPDATE mail_oauth_flows
            SET handoff_hash = $2,
                handoff_expires_at = now() + interval '60 seconds',
                result_sealed = $3
          WHERE id = $1",
    )
    .bind(flow_id)
    .bind(handoff_hash)
    .bind(result_sealed)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Takes the flow with this hand-off hash, if it is not collected and not expired, and marks it
/// collected in the same statement. Every collect attempt uses up the hand-off, also one that
/// fails later.
pub async fn take_mail_oauth_flow_by_handoff(
    pool: &PgPool,
    handoff_hash: &str,
) -> Result<Option<MailOAuthHandoff>, PdmError> {
    // RETURNING shows the new row, so the sealed result is read in the CTE (the old value) and
    // cleared by the same statement. A collected flow then holds no sealed token.
    sqlx::query_as::<_, MailOAuthHandoff>(
        "WITH taken AS (
             SELECT id, result_sealed FROM mail_oauth_flows
              WHERE handoff_hash = $1 AND collected_at IS NULL AND handoff_expires_at > now()
              FOR UPDATE
         )
         UPDATE mail_oauth_flows f
            SET collected_at = now(), result_sealed = NULL
           FROM taken
          WHERE f.id = taken.id
         RETURNING f.org_id, f.admin_user_id, f.browser_hash, taken.result_sealed, f.kind, f.issuer, f.client_id,
                   f.jmap_session_url",
    )
    .bind(handoff_hash)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

#[cfg(test)]
mod nc_release_note_tests {
    use super::*;

    fn accepted(note: &str) -> String {
        let result = clean_nc_release_note(note);
        assert!(result.is_ok(), "the note was refused: {:?}", result.as_ref().err().map(ToString::to_string));
        result.unwrap_or_default()
    }

    #[test]
    fn release_note_is_trimmed_and_keeps_line_breaks() {
        assert_eq!(accepted("  first\nsecond\r\n "), "first\nsecond");
        assert_eq!(accepted(""), "");
    }

    #[test]
    fn release_note_holds_at_most_2000_characters() {
        let max = "a".repeat(NC_RELEASE_NOTE_MAX_CHARS);
        assert_eq!(accepted(&max).chars().count(), 2000);
        let too_long = "a".repeat(NC_RELEASE_NOTE_MAX_CHARS + 1);
        assert!(matches!(clean_nc_release_note(&too_long), Err(PdmError::Validation(_))));
        // The limit counts characters, not bytes.
        let wide = "é".repeat(NC_RELEASE_NOTE_MAX_CHARS);
        assert_eq!(accepted(&wide).chars().count(), NC_RELEASE_NOTE_MAX_CHARS);
    }

    #[test]
    fn release_note_refuses_control_characters_except_line_breaks() {
        assert!(matches!(clean_nc_release_note("a\tb"), Err(PdmError::Validation(_))));
        assert!(matches!(clean_nc_release_note("a\u{7}b"), Err(PdmError::Validation(_))));
        assert!(matches!(clean_nc_release_note("a\u{0}b"), Err(PdmError::Validation(_))));
    }

    fn prov_input(role: &str, item: u128, sha: &str) -> NcProgramInputIn {
        NcProgramInputIn {
            role: role.to_string(),
            item_id: Uuid::from_u128(item),
            file_version_id: Uuid::from_u128(item + 1000),
            sha256: sha.to_string(),
        }
    }

    #[test]
    fn provenance_text_is_trimmed_and_empty_is_none() {
        let prov = NcProgramProvenance {
            generator: Some("  CamCraft  ".into()),
            generator_version: Some("   ".into()),
            ..Default::default()
        };
        let clean = check_nc_provenance(&prov).ok().unwrap_or_default();
        assert_eq!(clean.generator.as_deref(), Some("CamCraft"));
        assert_eq!(clean.generator_version, None);
    }

    #[test]
    fn provenance_generator_has_a_length_and_no_control_characters() {
        let long = NcProgramProvenance { generator: Some("g".repeat(101)), ..Default::default() };
        assert!(matches!(check_nc_provenance(&long), Err(PdmError::Validation(_))));
        let exact = NcProgramProvenance { generator: Some("g".repeat(100)), ..Default::default() };
        assert!(check_nc_provenance(&exact).is_ok());
        let tab = NcProgramProvenance { generator_version: Some("1\t2".into()), ..Default::default() };
        assert!(matches!(check_nc_provenance(&tab), Err(PdmError::Validation(_))));
        let nul = NcProgramProvenance { generator: Some("a\u{0}b".into()), ..Default::default() };
        assert!(matches!(check_nc_provenance(&nul), Err(PdmError::Validation(_))));
    }

    #[test]
    fn provenance_warnings_count_length_and_text() {
        let many = NcProgramProvenance {
            warnings: vec!["w".into(); NC_WARNINGS_MAX + 1],
            ..Default::default()
        };
        assert!(matches!(check_nc_provenance(&many), Err(PdmError::Validation(_))));
        let max = NcProgramProvenance {
            warnings: vec!["w".into(); NC_WARNINGS_MAX],
            ..Default::default()
        };
        assert!(check_nc_provenance(&max).is_ok());
        let long = NcProgramProvenance {
            warnings: vec!["w".repeat(NC_WARNING_MAX_CHARS + 1)],
            ..Default::default()
        };
        assert!(matches!(check_nc_provenance(&long), Err(PdmError::Validation(_))));
        let control = NcProgramProvenance { warnings: vec!["a\u{7}b".into()], ..Default::default() };
        assert!(matches!(check_nc_provenance(&control), Err(PdmError::Validation(_))));
        let empty = NcProgramProvenance { warnings: vec!["  ".into()], ..Default::default() };
        assert!(matches!(check_nc_provenance(&empty), Err(PdmError::Validation(_))));
        let lines = NcProgramProvenance { warnings: vec!["one\ntwo".into()], ..Default::default() };
        let clean = check_nc_provenance(&lines).ok().unwrap_or_default();
        assert_eq!(clean.warnings, vec!["one\ntwo".to_string()]);
    }

    #[test]
    fn provenance_inputs_count_role_and_digest() {
        let sha = "A".repeat(64);
        let many = NcProgramProvenance {
            inputs: (0..(NC_INPUTS_MAX as u128 + 1))
                .map(|n| prov_input("setup", n + 1, &"a".repeat(64)))
                .collect(),
            ..Default::default()
        };
        assert!(matches!(check_nc_provenance(&many), Err(PdmError::Validation(_))));
        let bad_role = NcProgramProvenance {
            inputs: vec![prov_input("driver", 1, &"a".repeat(64))],
            ..Default::default()
        };
        assert!(matches!(check_nc_provenance(&bad_role), Err(PdmError::Validation(_))));
        let bad_sha = NcProgramProvenance {
            inputs: vec![prov_input("post", 1, "abc")],
            ..Default::default()
        };
        assert!(matches!(check_nc_provenance(&bad_sha), Err(PdmError::Validation(_))));
        let upper = NcProgramProvenance {
            inputs: vec![prov_input("post", 1, &sha)],
            ..Default::default()
        };
        let clean = check_nc_provenance(&upper).ok().unwrap_or_default();
        assert_eq!(clean.inputs[0].sha256, "a".repeat(64));
    }

    #[test]
    fn provenance_repeated_item_in_one_role_is_refused() {
        let repeat = NcProgramProvenance {
            inputs: vec![
                prov_input("post", 1, &"a".repeat(64)),
                prov_input("post", 1, &"b".repeat(64)),
            ],
            ..Default::default()
        };
        let err = check_nc_provenance(&repeat).err();
        assert!(matches!(&err, Some(PdmError::Validation(m)) if m.contains("input 2")), "{err:?}");
        // The same item in another role is fine.
        let two_roles = NcProgramProvenance {
            inputs: vec![
                prov_input("post", 1, &"a".repeat(64)),
                prov_input("template", 1, &"a".repeat(64)),
            ],
            ..Default::default()
        };
        assert!(check_nc_provenance(&two_roles).is_ok());
    }
}

#[cfg(test)]
mod cam_project_event_tests {
    use super::*;

    fn valid() -> CamProjectEventIn {
        CamProjectEventIn {
            id: Uuid::nil(),
            event: "built".into(),
            item_id: Uuid::nil(),
            file_version_id: Uuid::nil(),
            sha256: "a".repeat(64),
            inputs: vec![],
            warnings: vec![],
            happened_at: Utc::now().timestamp(),
        }
    }

    fn refused(input: &CamProjectEventIn) -> bool {
        check_cam_project_event(input, Utc::now()).is_err()
    }

    #[test]
    fn a_valid_event_passes() {
        assert!(!refused(&valid()));
    }

    #[test]
    fn the_event_is_built_or_refreshed() {
        let mut other = valid();
        other.event = "released".into();
        assert!(refused(&other));
        let mut refreshed = valid();
        refreshed.event = "refreshed".into();
        assert!(!refused(&refreshed));
    }

    #[test]
    fn happened_at_is_from_2020_and_at_most_a_day_ahead() {
        let mut early = valid();
        early.happened_at = 1_577_836_799;
        assert!(refused(&early));
        let mut two_days = valid();
        two_days.happened_at = Utc::now().timestamp() + 2 * 86_400;
        assert!(refused(&two_days));
        let mut ahead = valid();
        ahead.happened_at = Utc::now().timestamp() + 3_600;
        assert!(!refused(&ahead));
    }
}

// ── Project paths ───────────────────────────────────────────────────────
//
// A project path is `Project/folder/.../file`. Each name compares without case through the key
// columns of migration 0051 (`projects.name_key`, `folders.name_key`, `items.path_key`). A row
// with a null key has no path, so no lookup here finds it.

/// What a project path resolves to. `item_id` is set only when every folder and the item exist.
#[derive(Debug, Clone)]
pub struct ResolvedPath {
    pub project_id: Uuid,
    pub item_id: Option<Uuid>,
}

/// Follow a project path in one organization. `None` when no project has the name. A missing
/// folder or item gives `item_id: None`.
pub async fn resolve_project_path(
    pool: &PgPool,
    org_id: Uuid,
    parts: &ProjectPathParts,
) -> Result<Option<ResolvedPath>, PdmError> {
    let project_id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM projects WHERE org_id = $1 AND name_key = lower($2)")
            .bind(org_id)
            .bind(&parts.project)
            .fetch_optional(pool)
            .await
            .map_err(PdmError::Db)?;
    let Some(project_id) = project_id else {
        return Ok(None);
    };
    let mut parent: Option<Uuid> = None;
    for name in &parts.folders {
        let folder: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM folders
             WHERE project_id = $1 AND parent_id IS NOT DISTINCT FROM $2 AND name_key = lower($3)",
        )
        .bind(project_id)
        .bind(parent)
        .bind(name)
        .fetch_optional(pool)
        .await
        .map_err(PdmError::Db)?;
        let Some(id) = folder else {
            return Ok(Some(ResolvedPath { project_id, item_id: None }));
        };
        parent = Some(id);
    }
    let item_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT i.id FROM items i JOIN files f ON f.item_id = i.id
         WHERE i.project_id = $1 AND i.folder_id IS NOT DISTINCT FROM $2 AND i.path_key = lower($3)",
    )
    .bind(project_id)
    .bind(parent)
    .bind(&parts.file)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(Some(ResolvedPath { project_id, item_id }))
}

/// The path of one item as stored, `Project/folder/.../file`. `None` when the item has no path: it
/// has no file record, or its project, a folder above it or its file name has no name key. The rules
/// are those of [`item_paths_page`], so both give the same path. The walk up the folders stops after
/// 1000 levels.
pub async fn item_path(pool: &PgPool, org_id: Uuid, item_id: Uuid) -> Result<Option<String>, PdmError> {
    sqlx::query_scalar(
        "WITH RECURSIVE up(id, parent_id, name, keyed, depth) AS (
             SELECT f.id, f.parent_id, f.name::text, f.name_key IS NOT NULL, 1
               FROM items i JOIN folders f ON f.id = i.folder_id
              WHERE i.id = $2
             UNION ALL
             SELECT p.id, p.parent_id, p.name::text, p.name_key IS NOT NULL, up.depth + 1
               FROM folders p JOIN up ON p.id = up.parent_id
              WHERE up.depth < 1000
         )
         SELECT pr.name || '/'
                || COALESCE((SELECT string_agg(up.name, '/' ORDER BY up.depth DESC) FROM up) || '/', '')
                || fl.filename
           FROM items i
           JOIN projects pr ON pr.id = i.project_id AND pr.name_key IS NOT NULL
           JOIN files fl ON fl.item_id = i.id
          WHERE i.id = $2 AND i.org_id = $1 AND i.path_key IS NOT NULL
            AND NOT EXISTS (SELECT 1 FROM up WHERE NOT up.keyed)
            AND (i.folder_id IS NULL OR EXISTS (SELECT 1 FROM up WHERE up.parent_id IS NULL))",
    )
    .bind(org_id)
    .bind(item_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The items with a path, with the path as stored. Folders count only with a name key, and only
/// when every folder above them has one too. Used by the page query and its count. [`item_path`]
/// follows the same rules for one item.
const PATHED_ITEMS: &str = "WITH RECURSIVE fp(id, path) AS (
         SELECT f.id, f.name::text FROM folders f
          WHERE f.org_id = $1 AND f.parent_id IS NULL AND f.name_key IS NOT NULL
         UNION ALL
         SELECT c.id, fp.path || '/' || c.name::text FROM folders c JOIN fp ON c.parent_id = fp.id
          WHERE c.name_key IS NOT NULL
     ),
     pathed AS (
         SELECT i.id AS item_id, pr.name || '/' || COALESCE(fp.path || '/', '') || fl.filename AS path
           FROM items i
           JOIN projects pr ON pr.id = i.project_id AND pr.name_key IS NOT NULL
           JOIN files fl ON fl.item_id = i.id
           LEFT JOIN fp ON fp.id = i.folder_id
          WHERE i.org_id = $1 AND i.path_key IS NOT NULL
            AND (i.folder_id IS NULL OR fp.id IS NOT NULL)
     )";

/// One item with a path: its id and the path as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PathRow {
    pub item_id: Uuid,
    pub path: String,
}

/// One page of items that have a path, sorted by path, and the total of such items.
pub async fn item_paths_page(
    pool: &PgPool,
    org_id: Uuid,
    offset: i64,
    limit: i64,
) -> Result<(Vec<PathRow>, i64), PdmError> {
    let rows = sqlx::query_as::<_, PathRow>(&format!(
        "{PATHED_ITEMS} SELECT item_id, path FROM pathed ORDER BY path, item_id LIMIT $2 OFFSET $3"
    ))
    .bind(org_id)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    let total: i64 = sqlx::query_scalar(&format!("{PATHED_ITEMS} SELECT count(*) FROM pathed"))
        .bind(org_id)
        .fetch_one(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok((rows, total))
}

/// The head version of one item. `version` is the same object as `head_version` in
/// `GET /items/{id}`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ItemHeadVersion {
    pub item_id: Uuid,
    #[sqlx(flatten)]
    pub version: pdm_core::VersionDetail,
}

/// The head version of each of the given items. An item with no version has no row.
/// The heads have no `measurements`.
pub async fn head_version_details(pool: &PgPool, item_ids: &[Uuid]) -> Result<Vec<ItemHeadVersion>, PdmError> {
    let mut heads = sqlx::query_as::<_, ItemHeadVersion>(&format!(
        "SELECT DISTINCT ON (f.item_id) f.item_id, {VERSION_DETAIL_COLUMNS} {VERSION_DETAIL_JOINS}
          WHERE f.item_id = ANY($1)
          ORDER BY f.item_id, v.seq DESC"
    ))
    .bind(item_ids)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)?;
    for head in &mut heads {
        head.version.filename = pdm_core::version_filename(&head.version.filename, &head.version.native_format);
    }
    Ok(heads)
}

/// A live lease with its holder, for `GET /items/paths`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PathLease {
    pub item_id: Uuid,
    pub user_id: Uuid,
    pub display_name: String,
    pub email: String,
    pub workstation: String,
    pub acquired_at: DateTime<Utc>,
    pub lease_expires_at: DateTime<Utc>,
}

/// The live leases on the given items, with their holders.
pub async fn path_leases(pool: &PgPool, item_ids: &[Uuid]) -> Result<Vec<PathLease>, PdmError> {
    sqlx::query_as::<_, PathLease>(
        "SELECT l.item_id, l.user_id, u.display_name, u.email, l.workstation, l.acquired_at, l.lease_expires_at
           FROM file_locks l JOIN users u ON u.id = l.user_id
          WHERE l.item_id = ANY($1) AND l.lease_expires_at > now()",
    )
    .bind(item_ids)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// A new item at a project path, in one transaction. The project must exist. Missing folders
/// are made. The path is checked free (`path_taken`, 409) and the item and its file record are
/// written. The file record reserves the path through the key columns of migration 0051.
///
/// The project's advisory lock (`pdm-names:<project id>`, the same key the triggers use) keeps
/// two path changes in one project apart. A clash that the database still finds is a unique
/// violation, which the API turns into 409.
#[allow(clippy::too_many_arguments)]
pub async fn add_item_at_path(
    pool: &PgPool,
    org_id: Uuid,
    owner_id: Uuid,
    path: &str,
    parts: &ProjectPathParts,
    part_number: &str,
    description: &str,
    classification: &str,
    mime: &str,
) -> Result<Item, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let project_id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM projects WHERE org_id = $1 AND name_key = lower($2)")
            .bind(org_id)
            .bind(&parts.project)
            .fetch_optional(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    let Some(project_id) = project_id else {
        return Err(PdmError::not_found_because("no_project", format!("project {:?}", parts.project)));
    };
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('pdm-names:' || $1::text))")
        .bind(project_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;

    let mut parent: Option<Uuid> = None;
    for name in &parts.folders {
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM folders
             WHERE project_id = $1 AND parent_id IS NOT DISTINCT FROM $2 AND name_key = lower($3)",
        )
        .bind(project_id)
        .bind(parent)
        .bind(name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
        let id = match existing {
            Some(id) => id,
            None => sqlx::query_scalar(
                "INSERT INTO folders (org_id, project_id, parent_id, name) VALUES ($1, $2, $3, $4)
                 RETURNING id",
            )
            .bind(org_id)
            .bind(project_id)
            .bind(parent)
            .bind(name)
            .fetch_one(&mut *tx)
            .await
            .map_err(PdmError::Db)?,
        };
        parent = Some(id);
    }

    let taken: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM items
         WHERE project_id = $1 AND folder_id IS NOT DISTINCT FROM $2 AND path_key = lower($3)",
    )
    .bind(project_id)
    .bind(parent)
    .bind(&parts.file)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    if taken.is_some() {
        return Err(PdmError::conflict_because("path_taken", format!("{path} is already in the PDM")));
    }

    let item = sqlx::query_as::<_, Item>(
        "INSERT INTO items (org_id, project_id, folder_id, part_number, description, classification, owner_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING id, org_id, project_id, folder_id, part_number, description, classification, doc_id,
                   lifecycle_state, owner_id, created_at, updated_at, archived_at",
    )
    .bind(org_id)
    .bind(project_id)
    .bind(parent)
    .bind(part_number)
    .bind(description)
    .bind(classification)
    .bind(owner_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    sqlx::query("INSERT INTO files (item_id, filename, mime_type) VALUES ($1, $2, $3)")
        .bind(item.id)
        .bind(&parts.file)
        .bind(mime)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;

    tx.commit().await.map_err(PdmError::Db)?;
    Ok(item)
}

// ── Impact and re-link unit tests (issue #184) ──────────────────────────

#[cfg(test)]
mod impact_relink_tests {
    use super::*;

    fn assembly(uses_version: i32, released: bool, locked: bool) -> ImpactAssembly {
        ImpactAssembly {
            item_id: Uuid::new_v4(),
            part_number: "ASM-1".into(),
            description: String::new(),
            version_id: Uuid::new_v4(),
            version: 3,
            kind: "model".into(),
            occurrences: 1,
            uses_version_id: Uuid::new_v4(),
            uses_version,
            released,
            locked,
        }
    }

    fn impact(assemblies: Vec<ImpactAssembly>) -> ItemImpact {
        ItemImpact {
            assemblies,
            nc_programs: vec![],
            nests: vec![],
            production_jobs: vec![],
            document_parts: vec![],
            unresolved_references: vec![],
        }
    }

    #[test]
    fn op_parsing_takes_the_three_operations_and_nothing_else() {
        assert_eq!(ImpactOp::parse("rename"), Some(ImpactOp::Rename));
        assert_eq!(ImpactOp::parse("Move"), Some(ImpactOp::Move));
        assert_eq!(ImpactOp::parse("  revise "), Some(ImpactOp::Revise));
        assert_eq!(ImpactOp::parse("delete"), None);
        assert_eq!(ImpactOp::parse(""), None);
    }

    #[test]
    fn a_rename_breaks_nothing() {
        let impact = impact(vec![assembly(1, false, false)]);
        assert!(impact_breaks(&impact, ImpactOp::Rename, Some(2)).is_empty());
    }

    #[test]
    fn a_revise_breaks_the_assemblies_that_pin_the_head() {
        let impact = impact(vec![assembly(2, false, false), assembly(1, false, false)]);
        let breaks = impact_breaks(&impact, ImpactOp::Revise, Some(2));
        assert_eq!(breaks.len(), 1);
        assert_eq!(breaks[0].kind, "assembly");
        assert_eq!(breaks[0].uses_version, Some(2));
        assert!(breaks[0].detail.contains("v2"));
    }

    #[test]
    fn a_revise_without_a_head_breaks_nothing() {
        let impact = impact(vec![assembly(1, false, false)]);
        assert!(impact_breaks(&impact, ImpactOp::Revise, None).is_empty());
    }

    #[test]
    fn a_move_breaks_the_links_held_by_name() {
        let mut impact = impact(vec![]);
        impact.unresolved_references.push(ImpactUnresolved {
            name: "Parts/Pin.sc".into(),
            kind: "model".into(),
            occurrences: 1,
            item_id: Uuid::new_v4(),
            part_number: "ASM-1".into(),
            version_id: Uuid::new_v4(),
            version: 2,
        });
        let breaks = impact_breaks(&impact, ImpactOp::Move, None);
        assert_eq!(breaks.len(), 1);
        assert_eq!(breaks[0].kind, "unresolved_reference");
        assert_eq!(breaks[0].name.as_deref(), Some("Parts/Pin.sc"));
        // A rename does not touch the held links: the file name does not change.
        assert!(impact_breaks(&impact, ImpactOp::Rename, None).is_empty());
    }

    fn candidate(
        archived: bool,
        uses_item: bool,
        locked: bool,
        released: bool,
        pins_target: bool,
        max_pinned_seq: Option<i32>,
    ) -> RelinkCandidate {
        RelinkCandidate {
            item_id: Uuid::new_v4(),
            part_number: "ASM-1".into(),
            archived,
            head_version_id: Uuid::new_v4(),
            head_seq: 3,
            uses_item,
            pins_target,
            max_pinned_seq,
            locked,
            released,
        }
    }

    #[test]
    fn the_relink_verdict_runs_in_order() {
        // A plain forward user re-links.
        assert_eq!(
            relink_skip_reason(&candidate(false, true, false, false, false, Some(1)), 2),
            None
        );
        assert_eq!(
            relink_skip_reason(&candidate(true, true, false, false, false, Some(1)), 2),
            Some("archived")
        );
        assert_eq!(
            relink_skip_reason(&candidate(false, false, false, false, false, None), 2),
            Some("changed")
        );
        assert_eq!(
            relink_skip_reason(&candidate(false, true, true, false, false, Some(1)), 2),
            Some("checked_out")
        );
        assert_eq!(
            relink_skip_reason(&candidate(false, true, false, true, false, Some(1)), 2),
            Some("released")
        );
        // The head pins a version newer than the target.
        assert_eq!(
            relink_skip_reason(&candidate(false, true, false, false, false, Some(3)), 2),
            Some("newer_pinned")
        );
        // The head already pins the target.
        assert_eq!(
            relink_skip_reason(&candidate(false, true, false, false, true, Some(2)), 2),
            Some("up_to_date")
        );
    }
}

// ── Impact and re-link DB tests (issue #184) ────────────────────────────

#[cfg(test)]
mod impact_relink_db_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    /// The whole flow on a real database: the impact view, the re-link (all at once, one by one,
    /// picked, and the skips), and the rename that keeps the references.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn impact_relink_and_rename_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("impact-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "ir@test.invalid", "IR", "editor", None).await?;
        let project = create_project(&pool, org.id, "IR", "").await?;
        let part = create_item(&pool, org.id, project.id, None, "IR-PIN-1", "Pin", "BE", None).await?;
        let asm = create_item(&pool, org.id, project.id, None, "IR-ASM-1", "Assembly", "BE", None).await?;
        let asm2 = create_item(&pool, org.id, project.id, None, "IR-ASM-2", "Assembly 2", "BE", None).await?;
        let asm3 = create_item(&pool, org.id, project.id, None, "IR-ASM-3", "Assembly 3", "BE", None).await?;

        // The part's file and the assemblies' files. Each assembly has one version that uses the
        // part's first version.
        let part_file = ensure_file(&pool, part.id, "pin.sc", "application/octet-stream").await?;
        let asm_file = ensure_file(&pool, asm.id, "asm.sc", "application/octet-stream").await?;
        let asm2_file = ensure_file(&pool, asm2.id, "asm2.sc", "application/octet-stream").await?;
        let asm3_file = ensure_file(&pool, asm3.id, "asm3.sc", "application/octet-stream").await?;
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org.id, &sha, 1, &sha).await.map(|b| b.id) }
        };
        let pv1 = create_version(&pool, part_file.id, blob(1).await?, editor.id, "", None, "", false).await?;
        let av1 = create_version(&pool, asm_file.id, blob(2).await?, editor.id, "", None, "", false).await?;
        let av2_1 = create_version(&pool, asm2_file.id, blob(3).await?, editor.id, "", None, "", false).await?;
        let av3_1 = create_version(&pool, asm3_file.id, blob(4).await?, editor.id, "", None, "", false).await?;
        // The first assembly uses the part's v1 twice as a model; the others once, as drawings.
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 2)")
            .bind(av1.id).bind(pv1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'drawing', 1)")
            .bind(av2_1.id).bind(pv1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'drawing', 1)")
            .bind(av3_1.id).bind(pv1.id).execute(&pool).await?;
        // Links held by name: one ends in the part's file name, one is its whole path, and one
        // belongs to another file.
        sqlx::query("INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences) VALUES ($1, 'Parts/PIN.SC', 'model', 1)")
            .bind(av1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences) VALUES ($1, 'IR/pin.sc', 'model', 1)")
            .bind(av1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences) VALUES ($1, 'Parts/other.sc', 'model', 1)")
            .bind(av1.id).execute(&pool).await?;

        // 1. The impact view: the three assemblies, the versions they pin, and the two held
        // links that name the part.
        let impact = item_impact(&pool, org.id, part.id).await?;
        assert_eq!(impact.assemblies.len(), 3, "{:?}", impact.assemblies);
        let row = impact.assemblies.iter().find(|a| a.item_id == asm.id).ok_or("the first assembly")?;
        assert_eq!(row.uses_version, pv1.seq);
        assert_eq!(row.kind, "model");
        assert_eq!(row.occurrences, 2);
        assert!(!row.released && !row.locked);
        assert_eq!(impact.unresolved_references.len(), 2, "{:?}", impact.unresolved_references);
        assert!(impact.unresolved_references.iter().all(|u| u.item_id == asm.id));
        // The breaks: a revise breaks the three assemblies (they pin the head), a move breaks
        // the two held links, a rename breaks nothing.
        let head_seq = get_head_version(&pool, part_file.id).await?.map(|v| v.seq).ok_or("head")?;
        assert_eq!(impact_breaks(&impact, ImpactOp::Revise, Some(head_seq)).len(), 3);
        assert_eq!(impact_breaks(&impact, ImpactOp::Move, Some(head_seq)).len(), 2);
        assert!(impact_breaks(&impact, ImpactOp::Rename, Some(head_seq)).is_empty());

        // 2. A new major version of the part, then re-link every user at once.
        let pv2 = create_version(&pool, part_file.id, blob(5).await?, editor.id, "", Some(pv1.id), "", true).await?;
        let outcome = relink_item(&pool, org.id, editor.id, part.id, None, None).await?;
        assert_eq!(outcome.target.version_id, pv2.id);
        assert_eq!(outcome.relinked.len(), 3, "{:?}", outcome.skipped);
        assert!(outcome.skipped.is_empty());
        // The first assembly has a new revision: the same bytes, the references point at v2,
        // and the old version is untouched.
        let new_head = get_head_version(&pool, asm_file.id).await?.ok_or("new head")?;
        assert_eq!(new_head.seq, av1.seq + 1);
        assert_eq!(new_head.version, 1, "still major version 1");
        assert_eq!(new_head.revision, 2);
        assert_eq!(new_head.blob_id, av1.blob_id, "the same bytes");
        let refs = version_reference_page(&pool, org.id, new_head.id, true, 0, 10).await?;
        assert_eq!(refs.0.len(), 1);
        assert_eq!(refs.0[0].version_id, pv2.id);
        assert_eq!(refs.0[0].occurrences, 2);
        assert_eq!(refs.0[0].kind, "model");
        let old_refs = version_reference_page(&pool, org.id, av1.id, true, 0, 10).await?;
        assert_eq!(old_refs.0[0].version_id, pv1.id, "the old version keeps its reference");
        // The unresolved references carry over as they are: all three, the two that name the
        // part and the one that names another file.
        let carried: i64 = sqlx::query_scalar("SELECT count(*) FROM version_unresolved_references WHERE from_version_id = $1")
            .bind(new_head.id).fetch_one(&pool).await?;
        assert_eq!(carried, 3);
        // The audit row names the change.
        let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE org_id = $1 AND action = 'item.relinked' AND object_id = $2")
            .bind(org.id).bind(asm.id).fetch_one(&pool).await?;
        assert_eq!(audited, 1);

        // 3. A second call skips what is up to date. A named list re-links one item at a time;
        // an unknown id is refused before anything is written.
        let again = relink_item(&pool, org.id, editor.id, part.id, None, None).await?;
        assert!(again.relinked.is_empty(), "{:?}", again.relinked);
        assert_eq!(again.skipped.len(), 3);
        assert!(again.skipped.iter().all(|s| s.reason == "up_to_date"));
        let pv3 = create_version(&pool, part_file.id, blob(6).await?, editor.id, "", Some(pv2.id), "", true).await?;
        let one = relink_item(&pool, org.id, editor.id, part.id, None, Some(&[asm.id])).await?;
        assert_eq!(one.relinked.len(), 1, "{:?}", one.skipped);
        assert_eq!(one.relinked[0].item_id, asm.id);
        assert_eq!(one.relinked[0].from_version_id, new_head.id);
        // The picked call leaves the others alone: they still pin v2 and are not skipped rows.
        let left = item_impact(&pool, org.id, part.id).await?;
        let row2 = left.assemblies.iter().find(|a| a.item_id == asm2.id).ok_or("the second assembly")?;
        assert_eq!(row2.uses_version, pv2.seq);
        let unknown = relink_item(&pool, org.id, editor.id, part.id, None, Some(&[Uuid::new_v4()])).await;
        assert!(matches!(unknown, Err(PdmError::Validation(_))), "{unknown:?}");
        let empty = relink_item(&pool, org.id, editor.id, part.id, None, Some(&[])).await;
        assert!(matches!(empty, Err(PdmError::Validation(_))), "{empty:?}");

        // 4. The skips: checked out, a downgrade, released and archived.
        sqlx::query("INSERT INTO file_locks (item_id, user_id, workstation, lease_expires_at) VALUES ($1, $2, 'ws', now() + interval '1 hour')")
            .bind(asm.id).bind(editor.id).execute(&pool).await?;
        let pv4 = create_version(&pool, part_file.id, blob(7).await?, editor.id, "", Some(pv3.id), "", true).await?;
        let locked = relink_item(&pool, org.id, editor.id, part.id, None, None).await?;
        // asm pins v3 and is checked out; the other two pin v2 and re-link to v4.
        let skipped = locked.skipped.iter().find(|s| s.item_id == asm.id).ok_or("the checked-out assembly")?;
        assert_eq!(skipped.reason, "checked_out");
        assert!(locked.relinked.iter().any(|r| r.item_id == asm2.id));
        sqlx::query("DELETE FROM file_locks WHERE item_id = $1").bind(asm.id).execute(&pool).await?;
        // A target older than a pinned version would be a downgrade: skipped.
        let down = relink_item(&pool, org.id, editor.id, part.id, Some(pv1.id), Some(&[asm2.id])).await?;
        assert!(down.relinked.is_empty());
        assert_eq!(down.skipped[0].reason, "newer_pinned");
        // A released user is skipped: released parents move only through a change action.
        release_revision(&pool, org.id, asm2.id, None,
            get_head_version(&pool, asm2_file.id).await?.ok_or("head")?.id,
            Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let pv5 = create_version(&pool, part_file.id, blob(8).await?, editor.id, "", Some(pv4.id), "", true).await?;
        let released = relink_item(&pool, org.id, editor.id, part.id, None, None).await?;
        // asm and asm3 re-link to v5; asm2 is released and stays.
        let skipped = released.skipped.iter().find(|s| s.item_id == asm2.id).ok_or("the released assembly")?;
        assert_eq!(skipped.reason, "released");
        assert!(released.relinked.iter().any(|r| r.item_id == asm.id));
        assert!(released.relinked.iter().any(|r| r.item_id == asm3.id));
        // An archived user is skipped.
        archive_item(&pool, org.id, asm.id).await?;
        let archived = relink_item(&pool, org.id, editor.id, part.id, None, None).await?;
        let skipped = archived.skipped.iter().find(|s| s.item_id == asm.id).ok_or("the archived assembly")?;
        assert_eq!(skipped.reason, "archived");

        // 5. The rename keeps the references: they name versions, not the part number.
        let renamed = update_item(&pool, part.id, org.id, None, Some("IR-PIN-2"), None, None).await?;
        assert_eq!(renamed.part_number, "IR-PIN-2");
        let refs = version_reference_page(&pool, org.id,
            get_head_version(&pool, asm_file.id).await?.ok_or("head")?.id, true, 0, 10).await?;
        assert_eq!(refs.0[0].version_id, pv5.id, "the reference is intact");
        assert_eq!(refs.0[0].item_number, "IR-PIN-2", "and it names the part");
        // A number another item holds is a conflict; a blank one is refused.
        let clash = update_item(&pool, asm2.id, org.id, None, Some("IR-PIN-2"), None, None).await;
        assert!(matches!(clash, Err(PdmError::Conflict(_))), "{clash:?}");
        let blank = update_item(&pool, asm2.id, org.id, None, Some("  "), None, None).await;
        assert!(matches!(blank, Err(PdmError::Validation(_))), "{blank:?}");
        Ok(())
    }

    /// A release with all five BOM types writes the lines of its walk. A dry run of the made-later
    /// BOM counts the same lines as the real run (issue #220, BOM types).
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn bom_types_dry_run_counts_what_the_real_run_writes() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("bt-dry-{stamp}")).await?;
        let org_id = org.id;
        let editor = create_user(&pool, org_id, "btd@test.invalid", "BTD", "editor", None).await?;
        let project = create_project(&pool, org_id, "BTD", "").await?;
        let mut files = std::collections::BTreeMap::new();
        for key in ["P", "N", "PH", "K", "PU", "I", "R"] {
            let item = create_item(&pool, org_id, project.id, None, &format!("BTD-{key}"), key, "BE", None).await?;
            let file = ensure_file(&pool, item.id, &format!("{key}.sc"), "application/octet-stream").await?;
            files.insert(key, (item, file));
        }
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org_id, &sha, 1, &sha).await.map(|b| b.id) }
        };
        let mut versions = std::collections::BTreeMap::new();
        for (n, key) in ["N", "K", "PU", "R", "PH", "I"].into_iter().enumerate() {
            let file = files[key].1.id;
            let v = create_version(&pool, file, blob(10 + n as u32).await?, editor.id, "", None, "", false).await?;
            versions.insert(key, v);
        }
        // K is a part of the phantom PH: PH has parts, so it is no row of the BOM.
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 3)")
            .bind(versions["PH"].id).bind(versions["K"].id).execute(&pool).await?;
        sqlx::query("UPDATE file_versions SET own_bodies = false WHERE id = $1").bind(versions["PH"].id).execute(&pool).await?;
        // I is inseparable: it holds two purchased PU parts.
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences, purchased_count) VALUES ($1, $2, 'model', 2, 2)")
            .bind(versions["I"].id).bind(versions["PU"].id).execute(&pool).await?;
        let p = create_version(&pool, files["P"].1.id, blob(30).await?, editor.id, "", None, "", false).await?;
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences, phantom_count, reference_count, purchased_count, inseparable_count)
             VALUES ($1, $2, 'model', 2, 0, 0, 0, 0), ($1, $3, 'model', 1, 1, 0, 0, 0), ($1, $4, 'model', 1, 0, 0, 1, 0),
                    ($1, $5, 'model', 2, 0, 0, 0, 2), ($1, $6, 'model', 1, 0, 1, 0, 0)",
        )
        .bind(p.id)
        .bind(versions["N"].id)
        .bind(versions["PH"].id)
        .bind(versions["PU"].id)
        .bind(versions["I"].id)
        .bind(versions["R"].id)
        .execute(&pool)
        .await?;
        let p_rev = release_revision(&pool, org_id, files["P"].0.id, None, p.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        // Six lines: N, PH (no row), PU, I, R (not counted), and K through PH.
        let (_, first) = release_bom(&pool, org_id, p_rev.id).await?.ok_or("the release BOM")?;
        assert_eq!(first.len(), 6, "{first:?}");
        assert_eq!(first.iter().filter(|l| l.counted).count(), 4);
        assert_eq!(first.iter().filter(|l| !l.counted).count(), 2);

        // Make the BOM again as if it were made later. The dry run and the real run count the same.
        sqlx::query("DELETE FROM release_bom_lines WHERE revision_id = $1").bind(p_rev.id).execute(&pool).await?;
        sqlx::query("UPDATE file_revisions SET bom_recorded_at = NULL, bom_source = NULL WHERE id = $1")
            .bind(p_rev.id).execute(&pool).await?;
        let listed = make_missing_release_boms(&pool, Some(org_id), true).await?;
        let dry = listed.iter().find(|m| m.revision_id == p_rev.id).ok_or("P listed")?;
        assert_eq!(dry.lines, 6);
        let made = make_missing_release_boms(&pool, Some(org_id), false).await?;
        let real = made.iter().find(|m| m.revision_id == p_rev.id).ok_or("P made")?;
        assert_eq!(real.lines, dry.lines);
        Ok(())
    }

    /// The lines of a release keep the child as it was at the release, also its part number and
    /// its phantom contents, after the child gets a new version, a new release and a new part number.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn a_release_bom_keeps_the_phantom_contents_after_a_child_changes() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("bt-frozen-{stamp}")).await?;
        let org_id = org.id;
        let editor = create_user(&pool, org_id, "btf@test.invalid", "BTF", "editor", None).await?;
        let project = create_project(&pool, org_id, "BTF", "").await?;
        let parent = create_item(&pool, org_id, project.id, None, "BTF-P", "Parent", "BE", None).await?;
        let phantom = create_item(&pool, org_id, project.id, None, "BTF-PH", "Phantom", "BE", None).await?;
        let part = create_item(&pool, org_id, project.id, None, "BTF-K-OLD", "Part", "BE", None).await?;
        let p_file = ensure_file(&pool, parent.id, "p.sc", "application/octet-stream").await?;
        let ph_file = ensure_file(&pool, phantom.id, "ph.sc", "application/octet-stream").await?;
        let k_file = ensure_file(&pool, part.id, "k.sc", "application/octet-stream").await?;
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org_id, &sha, 1, &sha).await.map(|b| b.id) }
        };
        let k1 = create_version(&pool, k_file.id, blob(1).await?, editor.id, "", None, "", false).await?;
        let ph1 = create_version(&pool, ph_file.id, blob(2).await?, editor.id, "", None, "", false).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 3)")
            .bind(ph1.id).bind(k1.id).execute(&pool).await?;
        let p1 = create_version(&pool, p_file.id, blob(3).await?, editor.id, "", None, "", false).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences, phantom_count) VALUES ($1, $2, 'model', 1, 1)")
            .bind(p1.id).bind(ph1.id).execute(&pool).await?;
        let p_rev = release_revision(&pool, org_id, parent.id, None, p1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;

        // After the release, the pinned version of the child gets a release. Then the child gets a
        // new version, a release of it and a new part number. The phantom gets a new version with
        // other contents.
        release_revision(&pool, org_id, part.id, None, k1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let k2 = create_version(&pool, k_file.id, blob(4).await?, editor.id, "", Some(k1.id), "", true).await?;
        release_revision(&pool, org_id, part.id, None, k2.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        sqlx::query("UPDATE items SET part_number = 'BTF-K-NEW' WHERE id = $1").bind(part.id).execute(&pool).await?;
        let ph2 = create_version(&pool, ph_file.id, blob(5).await?, editor.id, "", Some(ph1.id), "", true).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 9)")
            .bind(ph2.id).bind(k2.id).execute(&pool).await?;

        // The release keeps the old part number, and the contents of the phantom at the release.
        let (_, frozen) = release_bom(&pool, org_id, p_rev.id).await?.ok_or("the release BOM")?;
        // The phantom with parts is no row, and its part is a row of its own.
        assert_eq!(frozen.len(), 2, "{frozen:?}");
        let phantom_line = frozen.iter().find(|l| l.child_version_id == Some(ph1.id)).ok_or("PH line")?;
        assert!(!phantom_line.counted);
        assert_eq!(phantom_line.bom_type, pdm_core::BomType::Phantom);
        let line = frozen.iter().find(|l| l.child_version_id == Some(k1.id)).ok_or("K line")?;
        assert_eq!(line.child_version_id, Some(k1.id));
        assert_eq!(line.part_number, "BTF-K-OLD");
        assert_eq!(line.occurrences, 3);
        assert_eq!(line.bom_type, pdm_core::BomType::Normal);
        assert!(line.counted);
        assert!(line.release_id.is_none(), "no release of the child at the release");

        // A read of the version now shows the new values of the same pinned versions.
        let (_, now) = version_bom(&pool, org_id, p1.id).await?.ok_or("the version BOM")?;
        let now_line = now.iter().find(|l| l.child_version_id == Some(k1.id)).ok_or("K now")?;
        assert_eq!(now_line.part_number, "BTF-K-NEW");
        assert_eq!(now_line.occurrences, 3);
        assert!(now_line.release_id.is_some());
        Ok(())
    }

    /// A restore copies the BOM type counts and `own_bodies` of the version it restores.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn a_restore_keeps_the_bom_type_counts_and_own_bodies() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("bt-restore-{stamp}")).await?;
        let org_id = org.id;
        let editor = create_user(&pool, org_id, "btr@test.invalid", "BTR", "editor", None).await?;
        let project = create_project(&pool, org_id, "BTR", "").await?;
        let item = create_item(&pool, org_id, project.id, None, "BTR-X", "Restore", "BE", None).await?;
        let child = create_item(&pool, org_id, project.id, None, "BTR-C", "Child", "BE", None).await?;
        let x_file = ensure_file(&pool, item.id, "x.sc", "application/octet-stream").await?;
        let c_file = ensure_file(&pool, child.id, "c.sc", "application/octet-stream").await?;
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org_id, &sha, 1, &sha).await.map(|b| b.id) }
        };
        let c1 = create_version(&pool, c_file.id, blob(1).await?, editor.id, "", None, "", false).await?;
        let x1 = create_version(&pool, x_file.id, blob(2).await?, editor.id, "", None, "", false).await?;
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences, phantom_count, purchased_count)
             VALUES ($1, $2, 'model', 3, 1, 1)",
        )
        .bind(x1.id).bind(c1.id).execute(&pool).await?;
        sqlx::query("UPDATE file_versions SET own_bodies = true WHERE id = $1").bind(x1.id).execute(&pool).await?;
        create_version(&pool, x_file.id, blob(3).await?, editor.id, "", Some(x1.id), "", false).await?;

        let (restored, _) = restore_item_as_of(&pool, item.id, x1.id, editor.id, "restore").await?;
        let page = version_reference_page(&pool, org_id, restored, true, 0, 10).await?;
        assert_eq!(page.0.len(), 1);
        assert_eq!(
            page.0[0].bom_types,
            std::collections::BTreeMap::from([
                ("normal".to_string(), 1),
                ("phantom".to_string(), 1),
                ("purchased".to_string(), 1),
            ])
        );
        let own: Option<bool> = sqlx::query_scalar("SELECT own_bodies FROM file_versions WHERE id = $1")
            .bind(restored)
            .fetch_one(&pool)
            .await?;
        assert_eq!(own, Some(true));
        Ok(())
    }

    /// The purchased setting is off in a new organization, and it reads back what was stored.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn the_release_bom_skip_purchased_setting_is_stored() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("bt-setting-{stamp}")).await?;
        let mut conn = pool.acquire().await?;
        assert!(!release_bom_skip_purchased(&mut conn, org.id).await?, "off by default");
        set_org_setting_bool(&pool, org.id, RELEASE_BOM_SKIP_PURCHASED_KEY, true).await?;
        assert!(release_bom_skip_purchased(&mut conn, org.id).await?);
        set_org_setting_bool(&pool, org.id, RELEASE_BOM_SKIP_PURCHASED_KEY, false).await?;
        assert!(!release_bom_skip_purchased(&mut conn, org.id).await?);
        Ok(())
    }

    /// A re-link merges the BOM type counts of the uses the way it merges the occurrences: each
    /// count sums over the same uses, and the counts stay at or below the occurrences.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn relink_merges_the_bom_type_counts() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("relink-types-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "rt@test.invalid", "RT", "editor", None).await?;
        let project = create_project(&pool, org.id, "RT", "").await?;
        let part = create_item(&pool, org.id, project.id, None, "RT-PIN-1", "Pin", "BE", None).await?;
        let asm = create_item(&pool, org.id, project.id, None, "RT-ASM-A", "Assembly A", "BE", None).await?;
        let part_file = ensure_file(&pool, part.id, "pin.sc", "application/octet-stream").await?;
        let asm_file = ensure_file(&pool, asm.id, "asm-a.sc", "application/octet-stream").await?;
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org.id, &sha, 1, &sha).await.map(|b| b.id) }
        };
        let pv1 = create_version(&pool, part_file.id, blob(1).await?, editor.id, "", None, "", false).await?;
        let pv2 = create_version(&pool, part_file.id, blob(2).await?, editor.id, "", Some(pv1.id), "", true).await?;
        let av = create_version(&pool, asm_file.id, blob(3).await?, editor.id, "", None, "", false).await?;
        // The assembly places v1 three times, one of them a phantom and one purchased, and v2
        // twice as a reference.
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences,
                                             phantom_count, purchased_count)
             VALUES ($1, $2, 'model', 3, 1, 1)",
        )
        .bind(av.id)
        .bind(pv1.id)
        .execute(&pool)
        .await?;
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences,
                                             reference_count)
             VALUES ($1, $2, 'model', 2, 2)",
        )
        .bind(av.id)
        .bind(pv2.id)
        .execute(&pool)
        .await?;
        let pv3 = create_version(&pool, part_file.id, blob(4).await?, editor.id, "", Some(pv2.id), "", true).await?;
        let outcome = relink_item(&pool, org.id, editor.id, part.id, None, None).await?;
        assert_eq!(outcome.target.version_id, pv3.id);
        let head = get_head_version(&pool, asm_file.id).await?.ok_or("asm head")?;
        let refs = version_reference_page(&pool, org.id, head.id, true, 0, 10).await?;
        assert_eq!(refs.0.len(), 1, "one merged row for the part");
        let merged = &refs.0[0];
        assert_eq!(merged.version_id, pv3.id);
        assert_eq!(merged.occurrences, 5);
        assert_eq!(merged.phantom_count, 1);
        assert_eq!(merged.purchased_count, 1);
        assert_eq!(merged.reference_count, 2);
        assert_eq!(merged.inseparable_count, 0);
        assert_eq!(
            merged.bom_types,
            std::collections::BTreeMap::from([
                ("normal".to_string(), 1),
                ("phantom".to_string(), 1),
                ("purchased".to_string(), 1),
                ("reference".to_string(), 2),
            ])
        );
        Ok(())
    }

    /// A re-link merges the uses of one item into one row: a use as a part or an assembly wins over a
    /// drawing, and the count is the placements, or the drawings when the item is only drawn.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn relink_keeps_a_placed_part_as_a_part() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("relink-kind-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "rk@test.invalid", "RK", "editor", None).await?;
        let project = create_project(&pool, org.id, "RK", "").await?;
        let part = create_item(&pool, org.id, project.id, None, "RK-PIN-1", "Pin", "BE", None).await?;
        let nut = create_item(&pool, org.id, project.id, None, "RK-NUT-1", "Nut", "BE", None).await?;
        let asm_a = create_item(&pool, org.id, project.id, None, "RK-ASM-A", "Assembly A", "BE", None).await?;
        let asm_b = create_item(&pool, org.id, project.id, None, "RK-ASM-B", "Assembly B", "BE", None).await?;
        let asm_c = create_item(&pool, org.id, project.id, None, "RK-ASM-C", "Assembly C", "BE", None).await?;

        // One file per item.
        let part_file = ensure_file(&pool, part.id, "pin.sc", "application/octet-stream").await?;
        let nut_file = ensure_file(&pool, nut.id, "nut.sc", "application/octet-stream").await?;
        let asm_a_file = ensure_file(&pool, asm_a.id, "asm-a.sc", "application/octet-stream").await?;
        let asm_b_file = ensure_file(&pool, asm_b.id, "asm-b.sc", "application/octet-stream").await?;
        let asm_c_file = ensure_file(&pool, asm_c.id, "asm-c.sc", "application/octet-stream").await?;
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org.id, &sha, 1, &sha).await.map(|b| b.id) }
        };
        // Two versions of the part, one version of the nut, and one version of each assembly.
        let pv1 = create_version(&pool, part_file.id, blob(1).await?, editor.id, "", None, "", false).await?;
        let pv2 = create_version(&pool, part_file.id, blob(2).await?, editor.id, "", Some(pv1.id), "", true).await?;
        let nv1 = create_version(&pool, nut_file.id, blob(3).await?, editor.id, "", None, "", false).await?;
        let av = create_version(&pool, asm_a_file.id, blob(4).await?, editor.id, "", None, "", false).await?;
        let bv = create_version(&pool, asm_b_file.id, blob(5).await?, editor.id, "", None, "", false).await?;
        let cv = create_version(&pool, asm_c_file.id, blob(6).await?, editor.id, "", None, "", false).await?;
        // Assembly A places the part twice as a model and draws v2 and the nut once each.
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 2)")
            .bind(av.id).bind(pv1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'drawing', 1)")
            .bind(av.id).bind(pv2.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'drawing', 1)")
            .bind(av.id).bind(nv1.id).execute(&pool).await?;
        // Assembly B only draws the part, in v1 and v2.
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'drawing', 1)")
            .bind(bv.id).bind(pv1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'drawing', 1)")
            .bind(bv.id).bind(pv2.id).execute(&pool).await?;
        // Assembly C places the part once in v1 and three times as an assembly in v2.
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 1)")
            .bind(cv.id).bind(pv1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'assembly', 3)")
            .bind(cv.id).bind(pv2.id).execute(&pool).await?;

        // A new major version of the part, then re-link every user at once.
        let pv3 = create_version(&pool, part_file.id, blob(7).await?, editor.id, "", Some(pv2.id), "", true).await?;
        let outcome = relink_item(&pool, org.id, editor.id, part.id, None, None).await?;
        assert_eq!(outcome.target.version_id, pv3.id);
        assert_eq!(outcome.relinked.len(), 3, "{:?}", outcome.skipped);
        assert!(outcome.skipped.is_empty());

        // Assembly A: the model of v1 wins over the drawing of v2, so the count is the two placements.
        // The reference to the nut is another item, so it carries over as it was.
        let head_a = get_head_version(&pool, asm_a_file.id).await?.ok_or("asm_a head")?;
        let refs_a = version_reference_page(&pool, org.id, head_a.id, true, 0, 10).await?;
        assert_eq!(refs_a.0.len(), 2);
        let part_a = refs_a.0.iter().find(|r| r.version_id == pv3.id).ok_or("the part in asm_a")?;
        assert_eq!(part_a.kind, "model");
        assert_eq!(part_a.occurrences, 2);
        let nut_a = refs_a.0.iter().find(|r| r.version_id == nv1.id).ok_or("the nut in asm_a")?;
        assert_eq!(nut_a.kind, "drawing");
        assert_eq!(nut_a.occurrences, 1);

        // Assembly B: an item that is only drawn stays a drawing, with the drawings summed.
        let head_b = get_head_version(&pool, asm_b_file.id).await?.ok_or("asm_b head")?;
        let refs_b = version_reference_page(&pool, org.id, head_b.id, true, 0, 10).await?;
        assert_eq!(refs_b.0.len(), 1);
        let part_b = refs_b.0.iter().find(|r| r.version_id == pv3.id).ok_or("the part in asm_b")?;
        assert_eq!(part_b.kind, "drawing");
        assert_eq!(part_b.occurrences, 2);

        // Assembly C: an assembly wins over a model, so the count is the placements summed (1 + 3).
        let head_c = get_head_version(&pool, asm_c_file.id).await?.ok_or("asm_c head")?;
        let refs_c = version_reference_page(&pool, org.id, head_c.id, true, 0, 10).await?;
        assert_eq!(refs_c.0.len(), 1);
        let part_c = refs_c.0.iter().find(|r| r.version_id == pv3.id).ok_or("the part in asm_c")?;
        assert_eq!(part_c.kind, "assembly");
        assert_eq!(part_c.occurrences, 4);
        Ok(())
    }
}
#[cfg(test)]
mod release_bom_db_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    /// A release writes its BOM and keeps it. A later release of a child does not change the
    /// line, and a version shows the current release instead (issue #220).
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn a_release_freezes_its_bom() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("bom-{stamp}")).await?;
        let other = create_org(&pool, &format!("bom-other-{stamp}")).await?;
        let org_id = org.id;
        let editor = create_user(&pool, org_id, "bom@test.invalid", "BOM", "editor", None).await?;
        let project = create_project(&pool, org_id, "BOM", "").await?;
        let asm = create_item(&pool, org_id, project.id, None, "RB-ASM", "Assembly", "BE", None).await?;
        let a = create_item(&pool, org_id, project.id, None, "RB-A", "Child A", "BE", None).await?;
        let b = create_item(&pool, org_id, project.id, None, "RB-B", "Child B", "BE", None).await?;
        let c = create_item(&pool, org_id, project.id, None, "RB-C", "Child C", "BE", None).await?;
        let leaf = create_item(&pool, org_id, project.id, None, "RB-LEAF", "Leaf", "BE", None).await?;
        let asm_file = ensure_file(&pool, asm.id, "asm.sc", "application/octet-stream").await?;
        let a_file = ensure_file(&pool, a.id, "a.sc", "application/octet-stream").await?;
        let b_file = ensure_file(&pool, b.id, "b.dxf", "application/octet-stream").await?;
        let c_file = ensure_file(&pool, c.id, "c.sc", "application/octet-stream").await?;
        let leaf_file = ensure_file(&pool, leaf.id, "leaf.sc", "application/octet-stream").await?;
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org_id, &sha, 1, &sha).await.map(|b| b.id) }
        };
        let av1 = create_version(&pool, asm_file.id, blob(1).await?, editor.id, "", None, "", false).await?;
        let a1 = create_version(&pool, a_file.id, blob(2).await?, editor.id, "", None, "", false).await?;
        let b1 = create_version(&pool, b_file.id, blob(3).await?, editor.id, "", None, "", false).await?;
        let c1 = create_version(&pool, c_file.id, blob(4).await?, editor.id, "", None, "", false).await?;
        let leaf1 = create_version(&pool, leaf_file.id, blob(5).await?, editor.id, "", None, "", false).await?;
        // The assembly uses A twice as a model, B once as a drawing and C once as a model. It also
        // holds the name far.sc, which the PDM does not hold.
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 2)")
            .bind(av1.id).bind(a1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'drawing', 1)")
            .bind(av1.id).bind(b1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 1)")
            .bind(av1.id).bind(c1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences) VALUES ($1, 'far.sc', 'model', 1)")
            .bind(av1.id).execute(&pool).await?;

        // 2. A is released for production, and C for preliminary use.
        let a_rev = release_revision(&pool, org_id, a.id, None, a1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        release_revision(&pool, org_id, c.id, None, c1.id, Some(editor.id), "", "alpha", ReleaseKind::Preliminary).await?;

        // 3. The assembly is released. Its BOM has four lines in the order A, C, B, far.sc.
        let asm_rev = release_revision(&pool, org_id, asm.id, None, av1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        assert!(asm_rev.bom_recorded_at.is_some());
        assert_eq!(asm_rev.bom_source.as_deref(), Some("release"));
        let (header, lines) = release_bom(&pool, org_id, asm_rev.id).await?.ok_or("the release BOM")?;
        assert_eq!(header.bom_source.as_deref(), Some("release"));
        assert!(header.bom_recorded_at.is_some());
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(lines[0].child_item_id, Some(a.id));
        assert_eq!(lines[0].version, Some(a1.seq));
        assert_eq!(lines[0].kind, "model");
        assert_eq!(lines[0].occurrences, 2);
        assert_eq!(lines[0].release_kind.as_deref(), Some("production"));
        assert_eq!(lines[0].release_label.as_deref(), Some(a_rev.label.as_str()));
        assert_eq!(lines[1].child_item_id, Some(c.id));
        assert_eq!(lines[1].kind, "model");
        assert_eq!(lines[1].occurrences, 1);
        assert_eq!(lines[1].release_kind.as_deref(), Some("preliminary"));
        assert_eq!(lines[2].child_item_id, Some(b.id));
        assert_eq!(lines[2].kind, "drawing");
        assert_eq!(lines[2].occurrences, 1);
        assert_eq!(lines[3].name.as_deref(), Some("far.sc"));
        assert!(lines[3].child_item_id.is_none());
        let codes: Vec<String> = bom_warnings(&lines, false).into_iter().map(|w| w.code).collect();
        assert_eq!(codes, vec!["child_preliminary", "unresolved_reference"]);
        assert_eq!(
            bom_counts(&lines, false),
            BomCounts { parts: 2, drawings: 1, unresolved: 1, warnings: 2, not_counted: 0 }
        );

        // 4. C gets its production release. The assembly's line still shows the preliminary one,
        // and the BOM of the version now shows the production one.
        release_revision(&pool, org_id, c.id, None, c1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let (_, frozen) = release_bom(&pool, org_id, asm_rev.id).await?.ok_or("the release BOM")?;
        let c_frozen = frozen.iter().find(|l| l.child_item_id == Some(c.id)).ok_or("the C line")?;
        assert_eq!(c_frozen.release_kind.as_deref(), Some("preliminary"));
        let (version_header, now) = version_bom(&pool, org_id, av1.id).await?.ok_or("the version BOM")?;
        assert!(version_header.revision_id.is_none());
        assert!(version_header.bom_recorded_at.is_none());
        let c_now = now.iter().find(|l| l.child_item_id == Some(c.id)).ok_or("the C line now")?;
        assert_eq!(c_now.release_kind.as_deref(), Some("production"));

        // 5. A gets a second version, released for production. The frozen line shows that newer
        // release, and keeps the first release.
        let a2 = create_version(&pool, a_file.id, blob(6).await?, editor.id, "", Some(a1.id), "", true).await?;
        let a_rev2 = release_revision(&pool, org_id, a.id, None, a2.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let (_, after) = release_bom(&pool, org_id, asm_rev.id).await?.ok_or("the release BOM")?;
        let a_line = after.iter().find(|l| l.child_item_id == Some(a.id)).ok_or("the A line")?;
        assert_eq!(a_line.newer_release_version, Some(a2.seq));
        assert_eq!(a_line.newer_release_label.as_deref(), Some(a_rev2.label.as_str()));
        assert_eq!(a_line.release_id, Some(a_rev.id));
        assert!(!a_line.has_children);

        // 6. A part with no references has a header and no lines.
        let leaf_rev = release_revision(&pool, org_id, leaf.id, None, leaf1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let (leaf_header, leaf_lines) = release_bom(&pool, org_id, leaf_rev.id).await?.ok_or("the leaf BOM")?;
        assert_eq!(leaf_header.bom_source.as_deref(), Some("release"));
        assert!(leaf_lines.is_empty());

        // 7. Another organization gets no BOM.
        assert!(release_bom(&pool, other.id, asm_rev.id).await?.is_none());
        Ok(())
    }

    /// The released parents of an item follow the pins. A newer production release of the item
    /// shows as newer, a preliminary one does not, and a superseded parent release comes last.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn released_parents_follow_the_pins() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("rp-{stamp}")).await?;
        let other = create_org(&pool, &format!("rp-other-{stamp}")).await?;
        let org_id = org.id;
        let editor = create_user(&pool, org_id, "rp@test.invalid", "RP", "editor", None).await?;
        let project = create_project(&pool, org_id, "RP", "").await?;
        let parent = create_item(&pool, org_id, project.id, None, "RP-P", "Parent", "BE", None).await?;
        let child = create_item(&pool, org_id, project.id, None, "RP-C", "Child", "BE", None).await?;
        let p_file = ensure_file(&pool, parent.id, "p.sc", "application/octet-stream").await?;
        let c_file = ensure_file(&pool, child.id, "c.sc", "application/octet-stream").await?;
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org_id, &sha, 1, &sha).await.map(|b| b.id) }
        };

        // 1. The parent v1 uses the child v1 twice as a model. Both are released for production.
        let c1 = create_version(&pool, c_file.id, blob(1).await?, editor.id, "", None, "", false).await?;
        let p1 = create_version(&pool, p_file.id, blob(2).await?, editor.id, "", None, "", false).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 2)")
            .bind(p1.id).bind(c1.id).execute(&pool).await?;
        release_revision(&pool, org_id, child.id, None, c1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let p_rev = release_revision(&pool, org_id, parent.id, None, p1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;

        // 2. The child has one released parent: the parent's release, with the pinned version and
        // no newer release.
        let rows = where_used_releases(&pool, org_id, child.id).await?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].revision_id, p_rev.id);
        assert_eq!(rows[0].uses_version, 1);
        assert_eq!(rows[0].uses_version_id, c1.id);
        assert_eq!(rows[0].kind_of_use, "model");
        assert_eq!(rows[0].occurrences, 2);
        assert_eq!(rows[0].child_release_kind.as_deref(), Some("production"));
        assert!(rows[0].newer_release.is_none());
        assert_eq!(rows[0].state, "current");

        // 3. A preliminary release of the child v2 sets no newer release. A production release does.
        let c2 = create_version(&pool, c_file.id, blob(3).await?, editor.id, "", Some(c1.id), "", true).await?;
        release_revision(&pool, org_id, child.id, None, c2.id, Some(editor.id), "", "alpha", ReleaseKind::Preliminary).await?;
        let rows = where_used_releases(&pool, org_id, child.id).await?;
        assert!(rows[0].newer_release.is_none(), "{rows:?}");
        let c2_rev = release_revision(&pool, org_id, child.id, None, c2.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let rows = where_used_releases(&pool, org_id, child.id).await?;
        let newer = rows[0].newer_release.as_ref().ok_or("the newer release")?;
        assert_eq!(newer.version, 2);
        assert_eq!(newer.label, c2_rev.label);
        assert_eq!(rows[0].newer_release_version, Some(2));

        // 4. The parent's release was made before the BOM table. It has no BOM lines and no BOM
        // stamp, and the row still lists it, with no child release.
        sqlx::query("DELETE FROM release_bom_lines WHERE revision_id = $1")
            .bind(p_rev.id).execute(&pool).await?;
        sqlx::query("UPDATE file_revisions SET bom_recorded_at = NULL, bom_source = NULL WHERE id = $1")
            .bind(p_rev.id).execute(&pool).await?;
        let rows = where_used_releases(&pool, org_id, child.id).await?;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].revision_id, p_rev.id);
        assert!(rows[0].child_release_label.is_none());
        assert!(rows[0].child_release_kind.is_none());

        // 5. The parent v2 uses the child v2 and is released. The v1 release is superseded and
        // comes last. The v2 release is current and comes first.
        let p2 = create_version(&pool, p_file.id, blob(4).await?, editor.id, "", Some(p1.id), "", true).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 2)")
            .bind(p2.id).bind(c2.id).execute(&pool).await?;
        let p2_rev = release_revision(&pool, org_id, parent.id, None, p2.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let rows = where_used_releases(&pool, org_id, child.id).await?;
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].revision_id, p2_rev.id);
        assert_eq!(rows[0].state, "current");
        assert_eq!(rows[0].uses_version, 2);
        assert!(rows[0].newer_release.is_none());
        assert_eq!(rows[1].revision_id, p_rev.id);
        assert_eq!(rows[1].state, "superseded");
        assert_eq!(rows[1].newer_release_version, Some(2));

        // 6. Another organization gets no rows for this item.
        assert!(where_used_releases(&pool, other.id, child.id).await?.is_empty());
        Ok(())
    }

    /// A BOM made later matches the release. It shows each child's release as of the release time,
    /// as the release's own BOM did. A second run changes nothing, and a release with a BOM is not
    /// touched (issue #220).
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn a_bom_made_later_matches_the_release() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("bml-{stamp}")).await?;
        let org_id = org.id;
        let editor = create_user(&pool, org_id, "bml@test.invalid", "BML", "editor", None).await?;
        let project = create_project(&pool, org_id, "BML", "").await?;
        let parent = create_item(&pool, org_id, project.id, None, "BML-P", "Parent", "BE", None).await?;
        let child = create_item(&pool, org_id, project.id, None, "BML-A", "Child", "BE", None).await?;
        let other = create_item(&pool, org_id, project.id, None, "BML-Q", "Other", "BE", None).await?;
        let p_file = ensure_file(&pool, parent.id, "p.sc", "application/octet-stream").await?;
        let a_file = ensure_file(&pool, child.id, "a.sc", "application/octet-stream").await?;
        let q_file = ensure_file(&pool, other.id, "q.sc", "application/octet-stream").await?;
        let blob = |n: u32| {
            let pool = pool.clone();
            let sha = format!("{}{:032}", stamp.simple(), n);
            async move { upload_blob(&pool, org_id, &sha, 1, &sha).await.map(|b| b.id) }
        };

        // 1. P v1 uses A v1 twice as a model, and holds the name far.sc. A v1 has a preliminary
        // release when P is released. A v1 gets a production release after that. Item Q has a
        // release with a BOM from the release.
        let a1 = create_version(&pool, a_file.id, blob(1).await?, editor.id, "", None, "", false).await?;
        let p1 = create_version(&pool, p_file.id, blob(2).await?, editor.id, "", None, "", false).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 2)")
            .bind(p1.id).bind(a1.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences) VALUES ($1, 'far.sc', 'model', 1)")
            .bind(p1.id).execute(&pool).await?;
        release_revision(&pool, org_id, child.id, None, a1.id, Some(editor.id), "", "alpha", ReleaseKind::Preliminary).await?;
        let p_rev = release_revision(&pool, org_id, parent.id, None, p1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        release_revision(&pool, org_id, child.id, None, a1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let q1 = create_version(&pool, q_file.id, blob(3).await?, editor.id, "", None, "", false).await?;
        let q_rev = release_revision(&pool, org_id, other.id, None, q1.id, Some(editor.id), "", "alpha", ReleaseKind::Production).await?;
        let (q_header, _) = release_bom(&pool, org_id, q_rev.id).await?.ok_or("the Q release BOM")?;
        assert_eq!(q_header.bom_source.as_deref(), Some("release"));

        // 2. P's release has its BOM from the release. Then the release looks old: no lines and no
        // BOM stamp.
        let (_, at_release) = release_bom(&pool, org_id, p_rev.id).await?.ok_or("the release BOM")?;
        assert_eq!(at_release.len(), 2, "{at_release:?}");
        assert_eq!(at_release[0].release_kind.as_deref(), Some("preliminary"));
        sqlx::query("DELETE FROM release_bom_lines WHERE revision_id = $1")
            .bind(p_rev.id).execute(&pool).await?;
        sqlx::query("UPDATE file_revisions SET bom_recorded_at = NULL, bom_source = NULL WHERE id = $1")
            .bind(p_rev.id).execute(&pool).await?;

        // 3. The dry run lists P with its 2 lines, and writes nothing. Q is not listed.
        let listed = make_missing_release_boms(&pool, Some(org_id), true).await?;
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].revision_id, p_rev.id);
        assert_eq!(listed[0].part_number, "BML-P");
        assert_eq!(listed[0].label, p_rev.label);
        assert_eq!(listed[0].lines, 2);
        let (dry_header, dry_lines) = release_bom(&pool, org_id, p_rev.id).await?.ok_or("the release BOM")?;
        assert!(dry_header.bom_recorded_at.is_none());
        assert!(dry_header.bom_source.is_none());
        assert!(dry_lines.is_empty());

        // 4. The run makes P's BOM with the same lines as the release. Its source is made_later.
        let made = make_missing_release_boms(&pool, Some(org_id), false).await?;
        assert_eq!(made.len(), 1, "{made:?}");
        assert_eq!(made[0].revision_id, p_rev.id);
        assert_eq!(made[0].lines, 2);
        let (header, made_lines) = release_bom(&pool, org_id, p_rev.id).await?.ok_or("the release BOM")?;
        assert_eq!(made_lines, at_release);
        assert_eq!(header.bom_source.as_deref(), Some("made_later"));
        assert!(header.bom_recorded_at.is_some());
        let ids_first: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM release_bom_lines WHERE revision_id = $1 ORDER BY id")
            .bind(p_rev.id).fetch_all(&pool).await?;
        assert_eq!(ids_first.len(), 2);

        // 5. A second run lists nothing and changes no line.
        let second = make_missing_release_boms(&pool, Some(org_id), false).await?;
        assert!(second.is_empty(), "{second:?}");
        let ids_second: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM release_bom_lines WHERE revision_id = $1 ORDER BY id")
            .bind(p_rev.id).fetch_all(&pool).await?;
        assert_eq!(ids_second, ids_first);

        // 6. Q keeps its BOM from the release.
        let (q_after, _) = release_bom(&pool, org_id, q_rev.id).await?.ok_or("the Q release BOM")?;
        assert_eq!(q_after.bom_source.as_deref(), Some("release"));
        assert_eq!(q_after.bom_recorded_at, q_header.bom_recorded_at);
        Ok(())
    }
}


#[cfg(test)]
mod release_drawing_db_tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;

    async fn test_pool() -> Result<PgPool, Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        Ok(pool)
    }

    /// An organization with one editor. Returns the organization and the editor's id.
    async fn test_org(
        pool: &PgPool,
        stamp: Uuid,
    ) -> Result<(Organization, Uuid), Box<dyn std::error::Error>> {
        let org = create_org(pool, &format!("release-pdf-{stamp}")).await?;
        let user = create_user(
            pool,
            org.id,
            &format!("rp-{stamp}@test.invalid"),
            "RP",
            "editor",
            None,
        )
        .await?;
        Ok((org, user.id))
    }

    async fn test_project(
        pool: &PgPool,
        org_id: Uuid,
        name: &str,
    ) -> Result<Uuid, Box<dyn std::error::Error>> {
        Ok(create_project(pool, org_id, name, "").await?.id)
    }

    /// An item with one file that has one version. Returns the item and the version.
    async fn test_item(
        pool: &PgPool,
        org_id: Uuid,
        project_id: Uuid,
        user_id: Uuid,
        part_number: &str,
    ) -> Result<(Uuid, Uuid), Box<dyn std::error::Error>> {
        let item = create_item(pool, org_id, project_id, None, part_number, "", "BE", None).await?;
        let blob: Uuid = sqlx::query_scalar(
            "INSERT INTO file_blobs (org_id, sha256, size_bytes, storage_key)
             VALUES ($1, $2, 1, $3) RETURNING id",
        )
        .bind(org_id)
        .bind(format!("{:x}", Uuid::new_v4()))
        .bind(format!("test/{}", Uuid::new_v4()))
        .fetch_one(pool)
        .await?;
        // The file name becomes the item's path key, which is unique within a project.
        let file: Uuid = sqlx::query_scalar(
            "INSERT INTO files (item_id, filename) VALUES ($1, $2) RETURNING id",
        )
        .bind(item.id)
        .bind(format!("{part_number}.scdwg"))
        .fetch_one(pool)
        .await?;
        let version: Uuid = sqlx::query_scalar(
            "INSERT INTO file_versions (file_id, seq, blob_id, author_id)
             VALUES ($1, 1, $2, $3) RETURNING id",
        )
        .bind(file)
        .bind(blob)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
        Ok((item.id, version))
    }

    /// A release of an item, made from one of its versions.
    async fn test_revision(
        pool: &PgPool,
        item_id: Uuid,
        version_id: Uuid,
        label: &str,
    ) -> Result<Uuid, Box<dyn std::error::Error>> {
        Ok(sqlx::query_scalar(
            "INSERT INTO file_revisions (item_id, label, version_id)
             VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(item_id)
        .bind(label)
        .bind(version_id)
        .fetch_one(pool)
        .await?)
    }

    /// A release PDF of `revision_id` that was made from `version_id`.
    async fn test_release_pdf(
        pool: &PgPool,
        org_id: Uuid,
        item_id: Uuid,
        version_id: Uuid,
        revision_id: Uuid,
        drawing: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        create_release_drawing(
            pool,
            org_id,
            item_id,
            "abc",
            1,
            version_id,
            revision_id,
            drawing,
            "test",
            &serde_json::json!({}),
        )
        .await?
        .ok_or("the release PDF was not stored")?;
        Ok(())
    }

    /// The message of a refusal with `reason`. Any other result fails the test.
    fn refusal_message<T>(
        result: Result<T, PdmError>,
        reason: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        match result {
            Err(PdmError::ConflictBecause { reason: got, message }) if got == reason => Ok(message),
            Err(other) => Err(format!("expected the {reason} refusal, got: {other}").into()),
            Ok(_) => Err(format!("expected the {reason} refusal, but the delete worked").into()),
        }
    }

    /// How many output rows were made from this version, release PDFs and others.
    async fn outputs_from(
        pool: &PgPool,
        version_id: Uuid,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        Ok(sqlx::query_scalar(
            "SELECT count(*) FROM item_outputs WHERE source_version_id = $1",
        )
        .bind(version_id)
        .fetch_one(pool)
        .await?)
    }

    async fn item_exists(pool: &PgPool, item_id: Uuid) -> Result<bool, Box<dyn std::error::Error>> {
        Ok(
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM items WHERE id = $1)")
                .bind(item_id)
                .fetch_one(pool)
                .await?,
        )
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn a_second_release_drawing_for_the_same_version_is_not_stored()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (item, version) =
            test_item(&pool, org.id, project, user, &format!("RP-{stamp}")).await?;
        let revision = test_revision(&pool, item, version, "A").await?;
        let inputs = serde_json::json!({});

        let first = create_release_drawing(
            &pool, org.id, item, "abc", 1, version, revision, "d1", "test", &inputs,
        )
        .await?;
        assert!(first.is_some());
        let second = create_release_drawing(
            &pool, org.id, item, "abc", 1, version, revision, "d1", "test", &inputs,
        )
        .await?;
        assert!(second.is_none());
        assert!(release_drawing_exists(&pool, revision, version, "d1").await?);
        assert_eq!(list_release_drawings(&pool, org.id, revision).await?.len(), 1);
        Ok(())
    }

    /// Part P has release A. Drawing D makes the release PDF of A from its version.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_item_refuses_a_drawing_whose_version_is_in_another_items_release_pdf()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (part, part_version) =
            test_item(&pool, org.id, project, user, "RP-P").await?;
        let release = test_revision(&pool, part, part_version, "A").await?;
        let (drawing, drawing_version) =
            test_item(&pool, org.id, project, user, "RP-D").await?;
        test_release_pdf(&pool, org.id, part, drawing_version, release, "d1").await?;

        let message = refusal_message(
            delete_item(&pool, org.id, drawing).await,
            "release_pdf_in_use",
        )?;
        assert!(message.contains("RP-D"), "{message}");
        assert!(message.contains("RP-P release A"), "{message}");
        assert!(item_exists(&pool, drawing).await?);
        assert_eq!(outputs_from(&pool, drawing_version).await?, 1);
        Ok(())
    }

    /// A drawing with a release of its own is deleted with the PDF of that release. A drawing
    /// with no release PDF is deleted too.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_item_takes_the_release_pdfs_of_its_own_releases()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (drawing, drawing_version) =
            test_item(&pool, org.id, project, user, "RP-D").await?;
        let own_release = test_revision(&pool, drawing, drawing_version, "A").await?;
        test_release_pdf(&pool, org.id, drawing, drawing_version, own_release, "d1").await?;

        delete_item(&pool, org.id, drawing).await?;
        assert!(!item_exists(&pool, drawing).await?);
        assert_eq!(outputs_from(&pool, drawing_version).await?, 0);

        let (plain, _) = test_item(&pool, org.id, project, user, "RP-E").await?;
        delete_item(&pool, org.id, plain).await?;
        assert!(!item_exists(&pool, plain).await?);
        Ok(())
    }

    /// Document D belongs to part X. The release PDF of a release of another item, made from D,
    /// refuses the delete of X. A release PDF of X's own release does not.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_item_counts_the_documents_of_the_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (part, part_version) = test_item(&pool, org.id, project, user, "RP-P").await?;
        let release = test_revision(&pool, part, part_version, "A").await?;
        let (owner, _) = test_item(&pool, org.id, project, user, "RP-X").await?;
        let (document, document_version) =
            test_item(&pool, org.id, project, user, "RP-D").await?;
        sqlx::query("UPDATE items SET document_of = $1 WHERE id = $2")
            .bind(owner)
            .bind(document)
            .execute(&pool)
            .await?;
        test_release_pdf(&pool, org.id, part, document_version, release, "d1").await?;

        let message = refusal_message(
            delete_item(&pool, org.id, owner).await,
            "release_pdf_in_use",
        )?;
        assert!(message.contains("RP-X or its documents"), "{message}");
        assert!(message.contains("RP-P release A"), "{message}");
        assert!(item_exists(&pool, owner).await?);

        // The same document, but the PDF belongs to a release of X itself.
        let (org2, user2) = test_org(&pool, Uuid::new_v4()).await?;
        let project2 = test_project(&pool, org2.id, "P").await?;
        let (owner2, owner2_version) =
            test_item(&pool, org2.id, project2, user2, "RP-X").await?;
        let (document2, document2_version) =
            test_item(&pool, org2.id, project2, user2, "RP-D").await?;
        sqlx::query("UPDATE items SET document_of = $1 WHERE id = $2")
            .bind(owner2)
            .bind(document2)
            .execute(&pool)
            .await?;
        let own_release = test_revision(&pool, owner2, owner2_version, "A").await?;
        test_release_pdf(&pool, org2.id, owner2, document2_version, own_release, "d1").await?;

        delete_item(&pool, org2.id, owner2).await?;
        assert!(!item_exists(&pool, owner2).await?);
        assert!(!item_exists(&pool, document2).await?);
        Ok(())
    }

    /// Drawing D is in project 2 and part P, which has release A, is in project 1. Deleting
    /// project 2 refuses. Deleting project 1 works, and then D can go. With P and D in one
    /// project, deleting the project works.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_project_refuses_a_drawing_in_another_project()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project1 = test_project(&pool, org.id, "P1").await?;
        let project2 = test_project(&pool, org.id, "P2").await?;
        let (part, part_version) = test_item(&pool, org.id, project1, user, "RP-P").await?;
        let release = test_revision(&pool, part, part_version, "A").await?;
        let (drawing, drawing_version) =
            test_item(&pool, org.id, project2, user, "RP-D").await?;
        test_release_pdf(&pool, org.id, part, drawing_version, release, "d1").await?;

        let message = refusal_message(
            delete_project(&pool, org.id, project2).await,
            "release_pdf_in_use",
        )?;
        assert!(message.contains("drawings of P2"), "{message}");
        assert!(message.contains("RP-P release A"), "{message}");
        assert!(item_exists(&pool, drawing).await?);

        delete_project(&pool, org.id, project1).await?;
        delete_item(&pool, org.id, drawing).await?;
        assert!(!item_exists(&pool, drawing).await?);

        let project3 = test_project(&pool, org.id, "P3").await?;
        let (part3, part3_version) = test_item(&pool, org.id, project3, user, "RP-P3").await?;
        let release3 = test_revision(&pool, part3, part3_version, "A").await?;
        let (drawing3, drawing3_version) =
            test_item(&pool, org.id, project3, user, "RP-D3").await?;
        test_release_pdf(&pool, org.id, part3, drawing3_version, release3, "d1").await?;
        delete_project(&pool, org.id, project3).await?;
        assert!(!item_exists(&pool, drawing3).await?);
        Ok(())
    }

    /// The check waits for a release PDF that another transaction stores at the same moment.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_item_waits_for_a_release_pdf_being_stored()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (part, part_version) = test_item(&pool, org.id, project, user, "RP-P").await?;
        let release = test_revision(&pool, part, part_version, "A").await?;
        let (drawing, drawing_version) =
            test_item(&pool, org.id, project, user, "RP-D").await?;

        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT INTO item_outputs
               (org_id, item_id, kind, sha256, size_bytes, source_version_id, revision_id, drawing)
             VALUES ($1, $2, 'pdf', 'abc', 1, $3, $4, 'd1')",
        )
        .bind(org.id)
        .bind(part)
        .bind(drawing_version)
        .bind(release)
        .execute(&mut *tx)
        .await?;
        let task_pool = pool.clone();
        let org_id = org.id;
        let task = tokio::spawn(async move { delete_item(&task_pool, org_id, drawing).await });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!task.is_finished(), "the delete did not wait for the open transaction");
        tx.commit().await?;

        let message = refusal_message(task.await?, "release_pdf_in_use")?;
        assert!(message.contains("RP-P release A"), "{message}");
        assert!(item_exists(&pool, drawing).await?);
        assert_eq!(outputs_from(&pool, drawing_version).await?, 1);
        Ok(())
    }

    /// A document that another transaction adds to the item at the same moment is part of the check.
    /// The delete waits for that transaction, and then sees the document and its release PDF.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_item_sees_a_document_added_while_it_waited()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (part, part_version) = test_item(&pool, org.id, project, user, "RP-P").await?;
        let release = test_revision(&pool, part, part_version, "A").await?;
        let (owner, _) = test_item(&pool, org.id, project, user, "RP-X").await?;
        let (document, document_version) =
            test_item(&pool, org.id, project, user, "RP-D").await?;
        test_release_pdf(&pool, org.id, part, document_version, release, "d1").await?;

        let mut tx = pool.begin().await?;
        sqlx::query("UPDATE items SET document_of = $1 WHERE id = $2")
            .bind(owner)
            .bind(document)
            .execute(&mut *tx)
            .await?;
        let task_pool = pool.clone();
        let org_id = org.id;
        let task = tokio::spawn(async move { delete_item(&task_pool, org_id, owner).await });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!task.is_finished(), "the delete did not wait for the new document");
        tx.commit().await?;

        let message = refusal_message(task.await?, "release_pdf_in_use")?;
        assert!(message.contains("RP-X or its documents"), "{message}");
        assert!(message.contains("RP-P release A"), "{message}");
        assert!(item_exists(&pool, owner).await?);
        assert!(item_exists(&pool, document).await?);
        assert_eq!(outputs_from(&pool, document_version).await?, 1);
        Ok(())
    }

    /// A release of the item locks the item's row, and then its version. The delete takes the two
    /// locks in the same order, so it waits for the release, and no deadlock ends one of them.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_item_waits_for_a_release_of_the_item()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (item, version) = test_item(&pool, org.id, project, user, "RP-I").await?;

        let mut tx = pool.begin().await?;
        sqlx::query("SELECT id FROM items WHERE id = $1 FOR UPDATE")
            .bind(item)
            .execute(&mut *tx)
            .await?;
        let task_pool = pool.clone();
        let org_id = org.id;
        let task = tokio::spawn(async move { delete_item(&task_pool, org_id, item).await });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!task.is_finished(), "the delete did not wait for the release");
        sqlx::query("INSERT INTO file_revisions (item_id, label, version_id) VALUES ($1, 'A', $2)")
            .bind(item)
            .bind(version)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        task.await??;
        assert!(!item_exists(&pool, item).await?);
        Ok(())
    }

    /// A new version locks its file, and then the version it is based on. The delete takes the two
    /// locks in the same order, so it waits for the new version, and no deadlock ends one of them.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_item_waits_for_a_new_version_of_its_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (item, version) = test_item(&pool, org.id, project, user, "RP-I").await?;

        let mut tx = pool.begin().await?;
        sqlx::query("SELECT id FROM files WHERE item_id = $1 FOR KEY SHARE")
            .bind(item)
            .execute(&mut *tx)
            .await?;
        let task_pool = pool.clone();
        let org_id = org.id;
        let task = tokio::spawn(async move { delete_item(&task_pool, org_id, item).await });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!task.is_finished(), "the delete did not wait for the new version");
        sqlx::query(
            "INSERT INTO file_versions (file_id, seq, blob_id, author_id, base_version_id)
             SELECT file_id, 2, blob_id, author_id, id FROM file_versions WHERE id = $1",
        )
        .bind(version)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        task.await??;
        assert!(!item_exists(&pool, item).await?);
        Ok(())
    }

    /// A version that another version uses still refuses the delete with `version_in_use`.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_item_keeps_the_version_in_use_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (user_item, user_version) =
            test_item(&pool, org.id, project, user, "RP-A").await?;
        let (used, used_version) = test_item(&pool, org.id, project, user, "RP-B").await?;
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id) VALUES ($1, $2)",
        )
        .bind(user_version)
        .bind(used_version)
        .execute(&pool)
        .await?;

        let message = refusal_message(delete_item(&pool, org.id, used).await, "version_in_use")?;
        assert!(message.contains("used by another item"), "{message}");
        assert!(item_exists(&pool, used).await?);
        assert!(item_exists(&pool, user_item).await?);
        Ok(())
    }

    /// Part RP-A in project P1 uses the version of RP-B in project P2. The delete of P2 refuses and
    /// names the pair. Then both projects go, in that order.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_project_refuses_when_an_item_outside_uses_a_version()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project1 = test_project(&pool, org.id, "P1").await?;
        let project2 = test_project(&pool, org.id, "P2").await?;
        let (user_item, user_version) = test_item(&pool, org.id, project1, user, "RP-A").await?;
        let (used, used_version) = test_item(&pool, org.id, project2, user, "RP-B").await?;
        let (used2, used2_version) = test_item(&pool, org.id, project2, user, "RP-B2").await?;
        for to_version in [used_version, used2_version] {
            sqlx::query(
                "INSERT INTO version_references (from_version_id, to_version_id) VALUES ($1, $2)",
            )
            .bind(user_version)
            .bind(to_version)
            .execute(&pool)
            .await?;
        }

        // RP-A is one outside item, so the message names it once, with the first part it uses. The
        // full stop tells RP-B from RP-B2.
        let message =
            refusal_message(delete_project(&pool, org.id, project2).await, "project_version_in_use")?;
        assert!(message.contains("items outside P2 "), "{message}");
        assert!(message.contains(": RP-A uses RP-B. "), "{message}");
        assert!(item_exists(&pool, used).await?);
        assert!(item_exists(&pool, used2).await?);

        delete_project(&pool, org.id, project1).await?;
        assert!(!item_exists(&pool, user_item).await?);
        delete_project(&pool, org.id, project2).await?;
        assert!(!item_exists(&pool, used).await?);
        assert!(!item_exists(&pool, used2).await?);
        Ok(())
    }

    /// A release of RP-A in project P1 pins the version of RP-B in project P2, through a BOM line
    /// (case bom) or a release document (case document). Each case has an organization of its own.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_project_refuses_a_version_that_an_outside_release_pins()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        for case in ["bom", "document"] {
            let stamp = Uuid::new_v4();
            let (org, user) = test_org(&pool, stamp).await?;
            let project1 = test_project(&pool, org.id, "P1").await?;
            let project2 = test_project(&pool, org.id, "P2").await?;
            let (part, part_version) = test_item(&pool, org.id, project1, user, "RP-A").await?;
            let release = test_revision(&pool, part, part_version, "A").await?;
            let (used, used_version) = test_item(&pool, org.id, project2, user, "RP-B").await?;
            if case == "bom" {
                sqlx::query(
                    "INSERT INTO release_bom_lines
                       (org_id, revision_id, child_item_id, child_version_id, child_seq, kind, occurrences)
                     VALUES ($1, $2, $3, $4, 1, 'model', 1)",
                )
                .bind(org.id)
                .bind(release)
                .bind(used)
                .bind(used_version)
                .execute(&pool)
                .await?;
            } else {
                sqlx::query(
                    "INSERT INTO release_documents
                       (org_id, revision_id, item_id, document_id, version_id, seq)
                     VALUES ($1, $2, $3, $4, $5, 1)",
                )
                .bind(org.id)
                .bind(release)
                .bind(part)
                .bind(used)
                .bind(used_version)
                .execute(&pool)
                .await?;
            }

            let message =
                refusal_message(delete_project(&pool, org.id, project2).await, "project_version_in_use")?;
            assert!(message.contains("RP-A uses RP-B"), "{case}: {message}");
            assert!(item_exists(&pool, used).await?, "{case}");
        }
        Ok(())
    }

    /// Part RP-A in a project uses the version of RP-B in the same project. The project goes with
    /// both of them. Only RP-A uses RP-B here.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_project_takes_an_item_and_its_user_together()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project = test_project(&pool, org.id, "P").await?;
        let (item_a, version_a) = test_item(&pool, org.id, project, user, "RP-A").await?;
        let (item_b, version_b) = test_item(&pool, org.id, project, user, "RP-B").await?;
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id) VALUES ($1, $2)",
        )
        .bind(version_a)
        .bind(version_b)
        .execute(&pool)
        .await?;

        delete_project(&pool, org.id, project).await?;
        assert!(!item_exists(&pool, item_a).await?);
        assert!(!item_exists(&pool, item_b).await?);
        Ok(())
    }

    /// Part RP-A in P1 owns the document RP-DOC-A, and part RP-B in P2 owns RP-DOC-B. RP-DOC-A uses
    /// the version of RP-DOC-B. The refusal names the two parts, not the documents.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_project_names_the_parts_that_own_the_documents()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project1 = test_project(&pool, org.id, "P1").await?;
        let project2 = test_project(&pool, org.id, "P2").await?;
        let mut documents = Vec::new();
        for (project, part_number, document_number) in
            [(project1, "RP-A", "RP-DOC-A"), (project2, "RP-B", "RP-DOC-B")]
        {
            let (part, _) = test_item(&pool, org.id, project, user, part_number).await?;
            let (document, version) =
                test_item(&pool, org.id, project, user, document_number).await?;
            sqlx::query("UPDATE items SET document_of = $1 WHERE id = $2")
                .bind(part)
                .bind(document)
                .execute(&pool)
                .await?;
            documents.push((document, version));
        }
        let [(_, user_version), (used, used_version)] = documents[..] else {
            return Err("two documents".into());
        };
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id) VALUES ($1, $2)",
        )
        .bind(user_version)
        .bind(used_version)
        .execute(&pool)
        .await?;

        let message =
            refusal_message(delete_project(&pool, org.id, project2).await, "project_version_in_use")?;
        assert!(message.contains(": RP-A uses RP-B. "), "{message}");
        assert!(item_exists(&pool, used).await?);
        Ok(())
    }

    /// A check-in commits a reference to the version of RP-B while the delete of P2 runs. The check
    /// of the deferred foreign key locks the version at that commit. `SET CONSTRAINTS` runs the same
    /// check early, so that the test can hold the commit open. The delete waits, then refuses.
    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn delete_project_waits_for_a_reference_being_committed()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = test_pool().await?;
        let stamp = Uuid::new_v4();
        let (org, user) = test_org(&pool, stamp).await?;
        let project1 = test_project(&pool, org.id, "P1").await?;
        let project2 = test_project(&pool, org.id, "P2").await?;
        let (user_item, user_version) = test_item(&pool, org.id, project1, user, "RP-A").await?;
        let (used, used_version) = test_item(&pool, org.id, project2, user, "RP-B").await?;

        let mut tx = pool.begin().await?;
        sqlx::query(
            "INSERT INTO version_references (from_version_id, to_version_id) VALUES ($1, $2)",
        )
        .bind(user_version)
        .bind(used_version)
        .execute(&mut *tx)
        .await?;
        sqlx::query("SET CONSTRAINTS ALL IMMEDIATE").execute(&mut *tx).await?;
        let task_pool = pool.clone();
        let org_id = org.id;
        let task = tokio::spawn(async move { delete_project(&task_pool, org_id, project2).await });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!task.is_finished(), "the delete did not wait for the open transaction");
        tx.commit().await?;

        let message = refusal_message(task.await?, "project_version_in_use")?;
        assert!(message.contains("RP-A uses RP-B"), "{message}");
        assert!(item_exists(&pool, used).await?);
        assert!(item_exists(&pool, user_item).await?);
        Ok(())
    }
}

#[cfg(test)]
mod required_properties_db_tests {
    use super::*;
    use pdm_core::{DesignKind, KindRule, RequireMode};
    use serde_json::json;
    use sqlx::postgres::PgPoolOptions;
    use std::collections::BTreeMap;

    async fn pool() -> Result<PgPool, Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        migrate(&pool).await?;
        Ok(pool)
    }

    fn rule(mode: RequireMode, keys: &[&str]) -> KindRule {
        KindRule { mode, keys: keys.iter().map(|k| k.to_string()).collect() }
    }

    /// One change to one kind.
    fn one(kind: DesignKind, rule: KindRule) -> BTreeMap<DesignKind, KindRule> {
        BTreeMap::from([(kind, rule)])
    }

    /// Makes a new version of a new item, with a blob of its own.
    #[allow(clippy::too_many_arguments)]
    async fn version_of(
        pool: &PgPool,
        org_id: Uuid,
        project_id: Uuid,
        user_id: Uuid,
        stamp: Uuid,
        pn: &str,
        filename: &str,
        n: u32,
    ) -> Result<(Uuid, FileVersion), Box<dyn std::error::Error>> {
        let item = create_item(pool, org_id, project_id, None, pn, "Panel", "BE", None).await?;
        let file = ensure_file(pool, item.id, filename, "application/octet-stream").await?;
        let sha = format!("{}{:032}", stamp.simple(), n);
        let blob = upload_blob(pool, org_id, &sha, 1, &sha).await?;
        let version = create_version(pool, file.id, blob.id, user_id, "", None, "", false).await?;
        Ok((item.id, version))
    }

    /// Makes a release of a version with `kind`. Returns the result.
    async fn release(
        pool: &PgPool,
        org_id: Uuid,
        item_id: Uuid,
        version_id: Uuid,
        user_id: Uuid,
        kind: ReleaseKind,
    ) -> Result<FileRevision, PdmError> {
        release_revision(pool, org_id, item_id, None, version_id, Some(user_id), "", "alpha", kind)
            .await
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn strict_refuses_a_production_release_until_the_value_is_set()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = pool().await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("rp-strict-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "rp1@test.invalid", "RP", "editor", None).await?;
        let project = create_project(&pool, org.id, "RP", "").await?;
        set_required_properties(&pool, org.id, &one(DesignKind::Part, rule(RequireMode::Strict, &["material"]))).await?;

        let (item, v1) = version_of(&pool, org.id, project.id, editor.id, stamp, "RP-1", "panel.sldprt", 1).await?;
        // The version uses another one, so its release writes a BOM line.
        let (_, used) = version_of(&pool, org.id, project.id, editor.id, stamp, "RP-USED", "used.sldprt", 3).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 2)")
            .bind(v1.id)
            .bind(used.id)
            .execute(&pool)
            .await?;
        let refused = release(&pool, org.id, item, v1.id, editor.id, ReleaseKind::Production).await;
        match refused {
            Err(PdmError::ConflictBecause { reason, message }) => {
                assert_eq!(reason, "properties_missing");
                assert_eq!(
                    message,
                    "RP-1 was not released. A production release of a part needs a value for: material. Set each value on the item page. Then release again."
                );
            }
            other => return Err(format!("not refused: {other:?}").into()),
        }
        assert!(list_revisions(&pool, item).await?.is_empty(), "no revision is stored");
        // The check runs after the BOM lines are written, so the refusal must take them back.
        const BOM_LINES: &str = "SELECT COUNT(*) FROM release_bom_lines WHERE org_id = $1";
        let lines: i64 = sqlx::query_scalar(BOM_LINES).bind(org.id).fetch_one(&pool).await?;
        assert_eq!(lines, 0, "no BOM line stays");
        let state: String = sqlx::query_scalar("SELECT lifecycle_state FROM items WHERE id = $1")
            .bind(item)
            .fetch_one(&pool)
            .await?;
        assert_ne!(state, "released", "the item keeps its state");

        // A preliminary release works while the value is missing.
        let (other, v2) = version_of(&pool, org.id, project.id, editor.id, stamp, "RP-2", "panel-two.sldprt", 2).await?;
        let prelim = release(&pool, org.id, other, v2.id, editor.id, ReleaseKind::Preliminary).await?;
        assert_eq!(prelim.kind, "preliminary");

        // With the value set, the same production release works.
        upsert_property(&pool, org.id, item, "material", "text", &json!("oak")).await?;
        let released = release(&pool, org.id, item, v1.id, editor.id, ReleaseKind::Production).await?;
        assert_eq!(released.kind, "production");
        let lines: i64 = sqlx::query_scalar(BOM_LINES).bind(org.id).fetch_one(&pool).await?;
        assert_eq!(lines, 1, "the release that works writes its BOM line");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn warn_releases_and_the_check_lists_the_missing_key() -> Result<(), Box<dyn std::error::Error>> {
        let pool = pool().await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("rp-warn-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "rp2@test.invalid", "RP", "editor", None).await?;
        let project = create_project(&pool, org.id, "RP", "").await?;
        set_required_properties(&pool, org.id, &one(DesignKind::Part, rule(RequireMode::Warn, &["material", "finish"]))).await?;

        let (item, v1) = version_of(&pool, org.id, project.id, editor.id, stamp, "RW-1", "w.sldprt", 1).await?;
        upsert_property(&pool, org.id, item, "material", "text", &json!("oak")).await?;
        release(&pool, org.id, item, v1.id, editor.id, ReleaseKind::Production).await?;

        let mut conn = pool.acquire().await?;
        let check = check_release_properties(&mut conn, org.id, v1.id, None)
            .await?
            .ok_or("the version is the organization's")?;
        assert_eq!(check.kind, Some(DesignKind::Part));
        assert_eq!(check.mode, RequireMode::Warn);
        assert_eq!(check.missing, vec!["finish"]);
        assert_eq!(check.refusal("RW-1"), None);
        // Another organization cannot read the check.
        let other = create_org(&pool, &format!("rp-warn-other-{stamp}")).await?;
        assert_eq!(check_release_properties(&mut conn, other.id, v1.id, None).await?, None);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn the_hint_names_the_design_for_a_design_file_and_a_copied_key_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = pool().await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("rp-hint-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "rp6@test.invalid", "RP", "editor", None).await?;
        let project = create_project(&pool, org.id, "RP", "").await?;
        let mut rules = one(DesignKind::Part, rule(RequireMode::Strict, &["material"]));
        rules.insert(DesignKind::Drawing, rule(RequireMode::Strict, &["material"]));
        set_required_properties(&pool, org.id, &rules).await?;

        let (_, sc_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RH-SC", "panel.sc", 1).await?;
        let (_, drw_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RH-DRW", "sheet.scdwg", 2).await?;

        let mut conn = pool.acquire().await?;
        let sc = check_release_properties(&mut conn, org.id, sc_v.id, None)
            .await?
            .ok_or("the version is the organization's")?;
        assert_eq!(sc.from_design, vec!["material"]);
        assert!(sc.refusal("RH-SC").ok_or("refused")?.contains("or set material in the design properties"));
        let drw = check_release_properties(&mut conn, org.id, drw_v.id, None)
            .await?
            .ok_or("the version is the organization's")?;
        assert!(drw.from_design.is_empty());
        let text = drw.refusal("RH-DRW").ok_or("refused")?;
        assert!(!text.contains("design properties"), "{text}");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn approval_refuses_a_missing_value_at_request_and_at_approval()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = pool().await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("rp-approve-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "rp3@test.invalid", "RP", "editor", None).await?;
        let project = create_project(&pool, org.id, "RP", "").await?;
        set_required_properties(&pool, org.id, &one(DesignKind::Part, rule(RequireMode::Strict, &["material"]))).await?;
        let (item, v1) = version_of(&pool, org.id, project.id, editor.id, stamp, "RA-1", "a.sldprt", 1).await?;
        let ask = ReleaseAsk { version_id: v1.id, label: None, note: None, kind: ReleaseKind::Production };

        let made = create_approval_request(&pool, org.id, item, Some(editor.id), &[editor.id], Some(&ask)).await;
        assert!(matches!(made, Err(PdmError::ConflictBecause { reason: "properties_missing", .. })));
        let requests: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM approval_requests WHERE item_id = $1")
            .bind(item)
            .fetch_one(&pool)
            .await?;
        assert_eq!(requests, 0, "a refused request stores nothing");

        // A request made while the mode was off waits. Strict then refuses its approval.
        set_required_properties(&pool, org.id, &one(DesignKind::Part, rule(RequireMode::Off, &["material"]))).await?;
        let request = create_approval_request(&pool, org.id, item, Some(editor.id), &[editor.id], Some(&ask)).await?;
        set_required_properties(&pool, org.id, &one(DesignKind::Part, rule(RequireMode::Strict, &["material"]))).await?;
        let approved = decide_approval_request(&pool, org.id, request.id, editor.id, false, "approve", "").await;
        match approved {
            Err(PdmError::ConflictBecause { reason, message }) => {
                assert_eq!(reason, "properties_missing");
                assert!(message.ends_with(" Reject this request first, because it keeps the values that the approver saw."));
            }
            other => return Err(format!("approve not refused: {other:?}").into()),
        }
        assert!(list_revisions(&pool, item).await?.is_empty());
        let status: String = sqlx::query_scalar("SELECT status FROM approval_requests WHERE id = $1")
            .bind(request.id)
            .fetch_one(&pool)
            .await?;
        assert_eq!(status, "pending", "the request stays pending");
        decide_approval_request(&pool, org.id, request.id, editor.id, false, "reject", "").await?;
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn the_kind_comes_from_the_name_and_the_uses() -> Result<(), Box<dyn std::error::Error>> {
        let pool = pool().await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("rp-kind-{stamp}")).await?;
        let editor = create_user(&pool, org.id, "rp4@test.invalid", "RP", "editor", None).await?;
        let project = create_project(&pool, org.id, "RP", "").await?;
        let (_, leaf_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RK-LEAF", "leaf.sc", 1).await?;
        let mut n = 10;
        let mut next = || {
            n += 1;
            n
        };

        // A design that uses a model: an assembly.
        let (_, asm_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RK-ASM", "asm.sc", next()).await?;
        sqlx::query("UPDATE file_versions SET references_reported = true, own_bodies = false WHERE id = $1")
            .bind(asm_v.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'model', 1)")
            .bind(asm_v.id).bind(leaf_v.id).execute(&pool).await?;
        // Only a reference use: a part.
        let (_, refd_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RK-REF", "ref.sc", next()).await?;
        sqlx::query("UPDATE file_versions SET references_reported = true WHERE id = $1").bind(refd_v.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences, reference_count) VALUES ($1, $2, 'model', 1, 1)")
            .bind(refd_v.id).bind(leaf_v.id).execute(&pool).await?;
        // A name the PDM does not hold: an assembly.
        let (_, named_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RK-NAME", "named.sc", next()).await?;
        sqlx::query("UPDATE file_versions SET references_reported = true WHERE id = $1").bind(named_v.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_unresolved_references (from_version_id, name, kind, occurrences) VALUES ($1, 'far.sc', 'model', 1)")
            .bind(named_v.id).execute(&pool).await?;
        // A drawing use and no bodies: a drawing.
        let (_, drw_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RK-DRW", "sheet.sc", next()).await?;
        sqlx::query("UPDATE file_versions SET references_reported = true, own_bodies = false WHERE id = $1").bind(drw_v.id).execute(&pool).await?;
        sqlx::query("INSERT INTO version_references (from_version_id, to_version_id, kind, occurrences) VALUES ($1, $2, 'drawing', 1)")
            .bind(drw_v.id).bind(leaf_v.id).execute(&pool).await?;
        // A PDF is never checked.
        let (_, pdf_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RK-PDF", "spec.pdf", next()).await?;
        // A design with no report: an assumed part.
        let (_, assumed_v) = version_of(&pool, org.id, project.id, editor.id, stamp, "RK-ASSUMED", "old.sc", next()).await?;

        // The rules: part and assembly differ, so the assumed kind counts.
        set_required_properties(&pool, org.id, &one(DesignKind::Part, rule(RequireMode::Warn, &["material"]))).await?;
        let mut conn = pool.acquire().await?;
        let kind_of = |check: Option<pdm_core::RequiredPropertiesCheck>| check.map(|c| (c.kind, c.kind_assumed));
        assert_eq!(kind_of(check_release_properties(&mut conn, org.id, asm_v.id, None).await?), Some((Some(DesignKind::Assembly), false)));
        assert_eq!(kind_of(check_release_properties(&mut conn, org.id, refd_v.id, None).await?), Some((Some(DesignKind::Part), false)));
        assert_eq!(kind_of(check_release_properties(&mut conn, org.id, named_v.id, None).await?), Some((Some(DesignKind::Assembly), false)));
        assert_eq!(kind_of(check_release_properties(&mut conn, org.id, drw_v.id, None).await?), Some((Some(DesignKind::Drawing), false)));
        assert_eq!(kind_of(check_release_properties(&mut conn, org.id, pdf_v.id, None).await?), Some((None, false)));
        assert_eq!(kind_of(check_release_properties(&mut conn, org.id, assumed_v.id, None).await?), Some((Some(DesignKind::Part), true)));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn two_kinds_saved_together_keep_both_and_other_organizations_keep_theirs()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = pool().await?;
        let stamp = Uuid::new_v4();
        let org = create_org(&pool, &format!("rp-merge-{stamp}")).await?;
        let other = create_org(&pool, &format!("rp-other-{stamp}")).await?;
        let project = create_project(&pool, org.id, "RP", "").await?;
        let editor = create_user(&pool, org.id, "rp5@test.invalid", "RP", "editor", None).await?;

        set_required_properties(&pool, org.id, &one(DesignKind::Part, rule(RequireMode::Warn, &["material"]))).await?;
        let after = set_required_properties(&pool, org.id, &one(DesignKind::Drawing, rule(RequireMode::Strict, &["title"]))).await?;
        assert_eq!(after.part, rule(RequireMode::Warn, &["material"]));
        assert_eq!(after.drawing, rule(RequireMode::Strict, &["title"]));
        assert_eq!(after.assembly, KindRule::default());
        assert_eq!(required_properties(&pool, org.id).await?, after);
        assert_eq!(required_properties(&pool, other.id).await?, pdm_core::RequiredProperties::default());

        // The keys that the org's items use, sorted and without duplicates.
        let (item, _) = version_of(&pool, org.id, project.id, editor.id, stamp, "RU-1", "u.sc", 1).await?;
        upsert_property(&pool, org.id, item, "zinc", "text", &json!("a")).await?;
        upsert_property(&pool, org.id, item, "alloy", "text", &json!("b")).await?;
        let keys = used_property_keys(&pool, org.id).await?;
        assert!(keys.windows(2).all(|w| w[0] < w[1]), "sorted and distinct: {keys:?}");
        assert!(keys.contains(&"alloy".to_string()) && keys.contains(&"zinc".to_string()));
        assert!(!used_property_keys(&pool, other.id).await?.contains(&"zinc".to_string()));
        Ok(())
    }
}
