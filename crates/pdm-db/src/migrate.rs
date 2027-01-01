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
const MIGRATION_0061: &str = include_str!("../migrations/0061_part_documents.sql");
const MIGRATION_0062: &str = include_str!("../migrations/0062_tool_settings.sql");
const MIGRATION_0063: &str = include_str!("../migrations/0063_router_programs.sql");
const MIGRATION_0064: &str = include_str!("../migrations/0064_onshape_router_parts.sql");
const MIGRATION_0065: &str = include_str!("../migrations/0065_release_approval_link.sql");
const MIGRATION_0067: &str = include_str!("../migrations/0067_release_messages.sql");
const MIGRATION_0068: &str = include_str!("../migrations/0068_item_outputs.sql");
const MIGRATION_0069: &str = include_str!("../migrations/0069_unit_settings.sql");
const MIGRATION_0070: &str = include_str!("../migrations/0070_worker_registry.sql");
const MIGRATION_0071: &str = include_str!("../migrations/0071_handoff_and_event_kinds.sql");
const MIGRATION_0072: &str = include_str!("../migrations/0072_references_reported.sql");
const MIGRATION_0073: &str = include_str!("../migrations/0073_release_bom.sql");
const MIGRATION_0074: &str = include_str!("../migrations/0074_release_drawings.sql");
const MIGRATION_0075: &str = include_str!("../migrations/0075_release_drawings_message.sql");
const MIGRATION_0076: &str = include_str!("../migrations/0076_erp_writeback.sql");
const MIGRATION_0077: &str = include_str!("../migrations/0077_bom_types.sql");
const MIGRATION_0078: &str = include_str!("../migrations/0078_cam_runner_reports.sql");
const MIGRATION_0079: &str = include_str!("../migrations/0079_nest_filler_parts.sql");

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
        (62, MIGRATION_0062),
        (63, MIGRATION_0063),
        (64, MIGRATION_0064),
        (65, MIGRATION_0065),
        (67, MIGRATION_0067),
        (68, MIGRATION_0068),
        (69, MIGRATION_0069),
        (70, MIGRATION_0070),
        (71, MIGRATION_0071),
        (72, MIGRATION_0072),
        (73, MIGRATION_0073),
        (74, MIGRATION_0074),
        (75, MIGRATION_0075),
        (76, MIGRATION_0076),
        (77, MIGRATION_0077),
        (78, MIGRATION_0078),
        (79, MIGRATION_0079),
    ];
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
        }
    }

    tx.commit().await.map_err(PdmError::Db)?;
    Ok(())
}
