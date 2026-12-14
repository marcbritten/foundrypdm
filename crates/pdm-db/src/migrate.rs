use futures::StreamExt;
use pdm_core::PdmError;
use sqlx::Executor;
use sqlx::PgPool;

const MIGRATION_0001: &str = include_str!("../migrations/0001_init.sql");
const MIGRATION_0002: &str = include_str!("../migrations/0002_thumbnails.sql");
const MIGRATION_0003: &str = include_str!("../migrations/0003_client_settings.sql");
const MIGRATION_0004: &str = include_str!("../migrations/0004_comments.sql");
const MIGRATION_0005: &str = include_str!("../migrations/0005_manufacturing.sql");
const MIGRATION_0006: &str = include_str!("../migrations/0006_manufacturing_chain.sql");
const MIGRATION_0007: &str = include_str!("../migrations/0007_nc_outdated.sql");
const MIGRATION_0008: &str = include_str!("../migrations/0008_printing_sheetmetal.sql");
const MIGRATION_0009: &str = include_str!("../migrations/0009_sheet_material_standards.sql");
const MIGRATION_0010: &str = include_str!("../migrations/0010_archive.sql");
const MIGRATION_0011: &str = include_str!("../migrations/0011_derived_cad.sql");
const MIGRATION_0012: &str = include_str!("../migrations/0012_preview_errors.sql");
const MIGRATION_0013: &str = include_str!("../migrations/0013_part_number_prefixes.sql");
const MIGRATION_0014: &str = include_str!("../migrations/0014_lifecycle_seed.sql");
const MIGRATION_0015: &str = include_str!("../migrations/0015_project_image.sql");
const MIGRATION_0016: &str = include_str!("../migrations/0016_solidcraft_artifacts.sql");
const MIGRATION_0017: &str = include_str!("../migrations/0017_main_assembly.sql");
const MIGRATION_0018: &str = include_str!("../migrations/0018_onshape_folder_sync.sql");
const MIGRATION_0019: &str = include_str!("../migrations/0019_version_revisions.sql");
const MIGRATION_0020: &str = include_str!("../migrations/0020_tool_library.sql");
const MIGRATION_0021: &str = include_str!("../migrations/0021_nesting.sql");
const MIGRATION_0022: &str = include_str!("../migrations/0022_nest_default_unit.sql");
const MIGRATION_0023: &str = include_str!("../migrations/0023_nest_grain_spacing.sql");
const MIGRATION_0024: &str = include_str!("../migrations/0024_nest_sheet_part_options.sql");
const MIGRATION_0025: &str = include_str!("../migrations/0025_nest_sheet_defs.sql");
const MIGRATION_0026: &str = include_str!("../migrations/0026_server_secrets.sql");
const MIGRATION_0027: &str = include_str!("../migrations/0027_org_branding.sql");
const MIGRATION_0028: &str = include_str!("../migrations/0028_session_expiry.sql");
const MIGRATION_0029: &str = include_str!("../migrations/0029_host_admin.sql");
const MIGRATION_0030: &str = include_str!("../migrations/0030_audit_org_id.sql");
const MIGRATION_0031: &str = include_str!("../migrations/0031_operator_role.sql");
const MIGRATION_0032: &str = include_str!("../migrations/0032_user_menu.sql");
const MIGRATION_0033: &str = include_str!("../migrations/0033_approval_release.sql");
const MIGRATION_0034: &str = include_str!("../migrations/0034_job_progress.sql");
const MIGRATION_0035: &str = include_str!("../migrations/0035_project_external_ids.sql");
const MIGRATION_0036: &str = include_str!("../migrations/0036_nest_in_cutouts.sql");
const MIGRATION_0037: &str = include_str!("../migrations/0037_sign_in_failures.sql");
const MIGRATION_0038: &str = include_str!("../migrations/0038_outside_accounts.sql");
const MIGRATION_0039: &str = include_str!("../migrations/0039_password_links.sql");
const MIGRATION_0040: &str = include_str!("../migrations/0040_oidc_sign_in.sql");
const MIGRATION_0041: &str = include_str!("../migrations/0041_scim.sql");
const MIGRATION_0042: &str = include_str!("../migrations/0042_mail_oauth.sql");
const MIGRATION_0043: &str = include_str!("../migrations/0043_nest_layer_roles.sql");
const MIGRATION_0044: &str = include_str!("../migrations/0044_job_cancel.sql");
const MIGRATION_0045: &str = include_str!("../migrations/0045_nc_program_releases.sql");
const MIGRATION_0046: &str = include_str!("../migrations/0046_nc_program_pulls.sql");
const MIGRATION_0047: &str = include_str!("../migrations/0047_nc_program_floor_edits.sql");
const MIGRATION_0048: &str = include_str!("../migrations/0048_nc_program_provenance.sql");
const MIGRATION_0049: &str = include_str!("../migrations/0049_cam_project_events.sql");
const MIGRATION_0050: &str = include_str!("../migrations/0050_device_sign_in.sql");
const MIGRATION_0051: &str = include_str!("../migrations/0051_name_rules.sql");
const MIGRATION_0052: &str = include_str!("../migrations/0052_lease_session.sql");
const MIGRATION_0053: &str = include_str!("../migrations/0053_nc_program_checks.sql");
const MIGRATION_0054: &str = include_str!("../migrations/0054_version_workstation.sql");
const MIGRATION_0055: &str = include_str!("../migrations/0055_version_references.sql");
const MIGRATION_0056: &str = include_str!("../migrations/0056_version_unresolved_references.sql");
const MIGRATION_0057: &str = include_str!("../migrations/0057_agent_jobs.sql");
const MIGRATION_0058: &str = include_str!("../migrations/0058_release_snapshot.sql");
const MIGRATION_0059: &str = include_str!("../migrations/0059_preliminary_release.sql");
const MIGRATION_0060: &str = include_str!("../migrations/0060_model_preview.sql");
const MIGRATION_0061: &str = include_str!("../migrations/0061_tool_settings.sql");

pub async fn run_migrations(pool: &PgPool) -> Result<(), PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    // API and dedicated worker may start together. Serialize migration discovery
    // and application in this database, including creation of the tracking table.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(0x50444d_i64)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
             version INTEGER PRIMARY KEY, \
             applied_at TIMESTAMPTZ NOT NULL DEFAULT now())",
    )
    .execute(&mut *tx)
    .await
    .map_err(PdmError::Db)?;

    let applied: Vec<i32> = sqlx::query_scalar("SELECT version FROM schema_migrations")
        .fetch_all(&mut *tx)
        .await
        .map_err(PdmError::Db)?;

    let migrations: &[(i32, &str)] = &[
        (1, MIGRATION_0001),
        (2, MIGRATION_0002),
        (3, MIGRATION_0003),
        (4, MIGRATION_0004),
        (5, MIGRATION_0005),
        (6, MIGRATION_0006),
        (7, MIGRATION_0007),
        (8, MIGRATION_0008),
        (9, MIGRATION_0009),
        (10, MIGRATION_0010),
        (11, MIGRATION_0011),
        (12, MIGRATION_0012),
        (13, MIGRATION_0013),
        (14, MIGRATION_0014),
        (15, MIGRATION_0015),
        (16, MIGRATION_0016),
        (17, MIGRATION_0017),
        (18, MIGRATION_0018),
        (19, MIGRATION_0019),
        (20, MIGRATION_0020),
        (21, MIGRATION_0021),
        (22, MIGRATION_0022),
        (23, MIGRATION_0023),
        (24, MIGRATION_0024),
        (25, MIGRATION_0025),
        (26, MIGRATION_0026),
        (27, MIGRATION_0027),
        (28, MIGRATION_0028),
        (29, MIGRATION_0029),
        (30, MIGRATION_0030),
        (31, MIGRATION_0031),
        (32, MIGRATION_0032),
        (33, MIGRATION_0033),
        (34, MIGRATION_0034),
        (35, MIGRATION_0035),
        (36, MIGRATION_0036),
        (37, MIGRATION_0037),
        (38, MIGRATION_0038),
        (39, MIGRATION_0039),
        (40, MIGRATION_0040),
        (41, MIGRATION_0041),
        (42, MIGRATION_0042),
        (43, MIGRATION_0043),
        (44, MIGRATION_0044),
        (45, MIGRATION_0045),
        (46, MIGRATION_0046),
        (47, MIGRATION_0047),
        (48, MIGRATION_0048),
        (49, MIGRATION_0049),
        (50, MIGRATION_0050),
        (51, MIGRATION_0051),
        (52, MIGRATION_0052),
        (53, MIGRATION_0053),
        (54, MIGRATION_0054),
        (55, MIGRATION_0055),
        (56, MIGRATION_0056),
        (57, MIGRATION_0057),
        (58, MIGRATION_0058),
        (59, MIGRATION_0059),
        (60, MIGRATION_0060),
        (61, MIGRATION_0061),
    ];
    let mut pinned_tool_versions = false;
    for (version, sql) in migrations {
        if !applied.contains(version) {
            {
                let mut stream = tx.execute_many(*sql).map(|res| res.map_err(PdmError::Db));
                while let Some(res) = stream.next().await {
                    res?;
                }
            }
            sqlx::query("INSERT INTO schema_migrations (version) VALUES ($1)")
                .bind(version)
                .execute(&mut *tx)
                .await
                .map_err(PdmError::Db)?;
            tracing::info!(version, "applied migration");
            if *version == 61 {
                pinned_tool_versions = true;
            }
        }
    }

    tx.commit().await.map_err(PdmError::Db)?;
    // Migration 0061 moved the Dutchman channel into its tool record and left
    // the auto-update switches where they are. A tool whose switch was off
    // keeps the build it has: pin its version to the tag the installed build
    // came from (best effort, after the commit so a slow binary read cannot
    // hold the migration transaction). Runs once per database, with the
    // migration that needs it.
    if pinned_tool_versions {
        pin_auto_update_off_tools(pool).await;
    }
    Ok(())
}

/// Pin the version of every tool whose legacy auto-update switch (`auto_update_*`)
/// is off to the tag its installed build came from, best effort: the marker
/// files the updaters write next to their installs, and the CAD CLI's
/// `--version`. A tool whose installed tag cannot be read keeps `latest`; its
/// env opt-out (`PDM_CLI_UPDATE` and friends) still applies.
async fn pin_auto_update_off_tools(pool: &PgPool) {
    // (legacy switch key, tool record key)
    let tools: [(&str, &str); 5] = [
        ("auto_update_cad_cli", "tool.cad_cli"),
        ("auto_update_solidcraft_web", "tool.solidcraft_web"),
        ("auto_update_dutchman", "tool.dutchman"),
        ("auto_update_craft", "tool.pdfcraft"),
        ("auto_update_craft", "tool.cadcraft"),
    ];
    for (switch_key, tool_key) in tools {
        let off: Option<bool> =
            sqlx::query_scalar("SELECT value = 'true'::jsonb FROM host_settings WHERE key = $1")
                .bind(switch_key)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);
        if !matches!(off, Some(false)) {
            continue;
        }
        // Only an unpinned record (version `latest`) is pinned; a channel or a
        // tag an admin picked stays.
        let version: Option<String> =
            sqlx::query_scalar("SELECT value ->> 'version' FROM host_settings WHERE key = $1")
                .bind(tool_key)
                .fetch_optional(pool)
                .await
                .unwrap_or(None);
        if version.as_deref() != Some("latest") {
            continue;
        }
        let Some(tag) = installed_tag_for(tool_key).await else {
            continue;
        };
        let res = sqlx::query(
            "UPDATE host_settings SET value = jsonb_set(value, '{version}', to_jsonb($2::text)), updated_at = now() WHERE key = $1",
        )
        .bind(tool_key)
        .bind(&tag)
        .execute(pool)
        .await;
        match res {
            Ok(_) => tracing::info!(tool = tool_key, tag = %tag, "pinned the tool version to the installed build (auto-update was off)"),
            Err(e) => tracing::debug!(%e, tool_key, "could not pin the tool version"),
        }
    }
}

/// The tag of the installed build of one tool, best effort: the marker files
/// the updaters write next to their installs, and the CAD CLI's `--version`.
pub(crate) async fn installed_tag_for(tool_key: &str) -> Option<String> {
    match tool_key {
        "tool.cad_cli" => installed_cad_cli_tag().await,
        "tool.solidcraft_web" => installed_solidcraft_web_tag(),
        "tool.dutchman" => installed_dutchman_tag(),
        "tool.pdfcraft" => installed_craft_tag("pdfcraft"),
        "tool.cadcraft" => installed_craft_tag("cadcraft"),
        _ => None,
    }
}

/// The tag of the installed SolidCraft CAD CLI (`<binary> --version`, 3 s
/// timeout; the image builds it without a version marker file).
async fn installed_cad_cli_tag() -> Option<String> {
    let path = std::env::var("PDM_SOLVECRAFT_CLI")
        .unwrap_or_else(|_| "/usr/local/bin/solidcraft-cli".to_string());
    if !std::path::Path::new(&path).exists() {
        return None;
    }
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::process::Command::new(&path)
            .arg("--version")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    version_token(&stdout).or_else(|| version_token(&stderr))
}

/// The tag of the installed SolidCraft web build (`build.json`, as the image
/// and the updater leave it).
fn installed_solidcraft_web_tag() -> Option<String> {
    let portal = std::env::var("PDM_PORTAL_DIR").ok()?;
    let bytes = std::fs::read(
        std::path::Path::new(&portal)
            .join("editors")
            .join("solidcraft")
            .join("build.json"),
    )
    .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let full = value.get("version")?.as_str()?.trim();
    let tag = full.split('-').next()?.trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

/// The tag recorded in a Dutchman install's info file (`<binary>.info`).
fn installed_dutchman_tag() -> Option<String> {
    let path = std::env::var("PDM_DUTCHMAN_CLI")
        .unwrap_or_else(|_| "/usr/local/bin/dutchman".to_string());
    let bytes = std::fs::read(format!("{path}.info")).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let tag = value.get("tag")?.as_str()?.trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

/// The version recorded in a Craft editor's info file (`editors/<app>/.pdm-craft-info`).
fn installed_craft_tag(app: &str) -> Option<String> {
    let portal = std::env::var("PDM_PORTAL_DIR").ok()?;
    let bytes = std::fs::read(
        std::path::Path::new(&portal)
            .join("editors")
            .join(app)
            .join(".pdm-craft-info"),
    )
    .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let version = value.get("version")?.as_str()?.trim();
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

/// The first version-shaped token of a `--version` output (e.g.
/// `solidcraft-cli 0.27.1` → `0.27.1`).
fn version_token(text: &str) -> Option<String> {
    text.lines().rev().find_map(|line| {
        line.split_whitespace()
            .find(|tok| {
                let t = tok.trim_start_matches('v');
                !t.is_empty()
                    && t.chars().next().is_some_and(|c| c.is_ascii_digit())
                    && t
                        .chars()
                        .all(|c| c.is_ascii_digit() || c == '.' || c == '-')
            })
            .map(str::to_string)
    })
}
