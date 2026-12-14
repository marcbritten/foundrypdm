//! The migration: write a folder tree from the database and blob store, then verify an
//! exported tree against the database.
//!
//! `pdm-cli vault export` keeps every item's current id, puts every version into `.history`
//! (bytes copied from the blob store) and every release into `revisions/<label>/`. It writes
//! only to the new directory: the old database and blob store stay unchanged, so the migration
//! is reversible by keeping using the old store or deleting the new directory.
//!
//! `pdm-cli vault verify` rebuilds an index from the tree and compares it with the database:
//! item ids, per-version SHA-256 recomputed from the bytes on disk, version counts, head and
//! release records, properties. It is the check an admin runs before switching storage.
//!
//! Bytes are downloaded one blob at a time per item; the server integration will stream. See
//! `docs/vault-folder-tree.md` §8.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pdm_storage::BlobStore;
use sqlx::PgPool;
use uuid::Uuid;

use crate::layout::*;
use crate::scan::scan;

/// What an export wrote, or would write with `--dry-run`.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ExportReport {
    pub dry_run: bool,
    pub org_id: Uuid,
    pub vault_dir: PathBuf,
    pub projects: usize,
    pub folders: usize,
    pub items: usize,
    pub versions: usize,
    pub releases: usize,
    pub properties: usize,
    /// Bytes planned (dry run) or written, counted once per file.
    pub bytes: u64,
    /// What could not be mapped, and what a human should know.
    pub notes: Vec<String>,
}

/// What a verify found. `diffs` empty means the tree rebuilds the database exactly.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct VerifyReport {
    pub items: usize,
    pub versions: usize,
    pub releases: usize,
    /// One line per difference.
    pub diffs: Vec<String>,
}

/// One version of one item as the export sees it: the database row joined with its blob.
#[derive(Clone)]
struct ExportVersion {
    seq: i32,
    version: i32,
    sha256: String,
    size_bytes: i64,
    committed_at: DateTime<Utc>,
    message: String,
    author: Option<String>,
    base_seq: Option<i32>,
}

/// Write the folder tree of `org_name` into `vault_dir`. With `dry_run`, report the plan and
/// what cannot be mapped without writing anything.
pub async fn export(
    pool: &PgPool,
    store: &BlobStore,
    org_name: &str,
    vault_dir: &Path,
    dry_run: bool,
) -> Result<ExportReport, pdm_core::PdmError> {
    let org = pdm_db::get_org_by_name(pool, org_name)
        .await?
        .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{org_name}'")))?;
    let mut report = ExportReport {
        dry_run,
        org_id: org.id,
        vault_dir: vault_dir.to_path_buf(),
        ..Default::default()
    };

    // vault.toml: keep an existing vault id, refuse a different one.
    let meta_path = vault_dir.join(VLT_DIR).join(VAULT_TOML);
    let meta = if tokio::fs::try_exists(&meta_path).await.unwrap_or(false) {
        let existing: VaultMeta = read_toml_file(&meta_path).await?;
        if existing.schema != SCHEMA || existing.layout != LAYOUT {
            return Err(pdm_core::PdmError::Validation(format!(
                "{} is a vault of another schema or layout; refusing to export into it",
                meta_path.display()
            )));
        }
        if let Some(other) = existing.org_id.filter(|other| *other != org.id) {
            return Err(pdm_core::PdmError::Conflict(format!(
                "{} serves org {other}, not '{org_name}'",
                meta_path.display()
            )));
        }
        existing
    } else {
        VaultMeta::fresh(Some(org.id))
    };
    if !dry_run {
        tokio::fs::create_dir_all(vault_dir.join(VLT_DIR)).await?;
        write_toml_file(&meta_path, &meta).await?;
    }

    let projects = pdm_db::list_projects(pool, org.id, false).await?;
    let mut users: BTreeMap<Uuid, String> = BTreeMap::new();

    let mut used_roots: BTreeSet<String> = BTreeSet::new();
    for project in &projects {
        let mut notes = Vec::new();
        let proj_name = unique_name(&safe_name(&project.name, project.id, &mut notes), &mut used_roots, &mut notes);
        report.notes.extend(notes);
        report.projects += 1;
        let proj_dir = vault_dir.join(&proj_name);
        if !dry_run {
            tokio::fs::create_dir_all(&proj_dir).await?;
        }

        // Folders: the tree under the project, mirroring the folders table. Empty folders get
        // their directory too, so the tree keeps the whole structure.
        let folders = pdm_db::list_folders(pool, org.id, project.id).await?;
        let folder_dirs = folder_directory_map(&folders, vault_dir, &proj_name, &mut report.notes);
        report.folders += folders.len();
        if !dry_run {
            for dir in folder_dirs.values() {
                tokio::fs::create_dir_all(dir).await?;
            }
        }

        let items = pdm_db::list_items(pool, org.id, project.id, false).await?;
        // Items sharing a parent directory need distinct names (case-insensitive).
        let mut used_in_dir: BTreeMap<PathBuf, BTreeSet<String>> = BTreeMap::new();

        for item in &items {
            let mut item_notes = Vec::new();
            let parent = match item.folder_id {
                Some(folder_id) => match folder_dirs.get(&folder_id) {
                    Some(dir) => dir.clone(),
                    None => {
                        item_notes.push(format!(
                            "item '{}' references unknown folder {}; put in the project directory",
                            item.part_number, folder_id
                        ));
                        proj_dir.clone()
                    }
                },
                None => {
                    // The tree cannot hold two items in one directory: a folder-less item gets
                    // its own folder under the project.
                    item_notes.push(format!(
                        "item '{}' has no folder; it got its own folder",
                        item.part_number
                    ));
                    proj_dir.clone()
                }
            };
            let base = safe_name(&item.part_number, item.id, &mut item_notes);
            let used = used_in_dir.entry(parent.clone()).or_default();
            let dir_name = unique_name(&base, used, &mut item_notes);
            report.notes.extend(item_notes);
            let item_dir = parent.join(dir_name);

            if export_item(pool, store, &mut users, item, &item_dir, &mut report, dry_run).await? {
                report.items += 1;
            }
        }
    }

    Ok(report)
}

/// Export one item into `item_dir`. Returns whether the item was exported (or would be).
#[allow(clippy::too_many_lines)]
async fn export_item(
    pool: &PgPool,
    store: &BlobStore,
    users: &mut BTreeMap<Uuid, String>,
    item: &pdm_core::ItemSummary,
    item_dir: &Path,
    report: &mut ExportReport,
    dry_run: bool,
) -> Result<bool, pdm_core::PdmError> {
    // The item's file record (one per item) and its versions.
    let file: Option<pdm_core::FileRecord> = sqlx::query_as(
        "SELECT id, item_id, filename, mime_type, created_at FROM files WHERE item_id = $1",
    )
    .bind(item.id)
    .fetch_optional(pool)
    .await
    .map_err(pdm_core::PdmError::Db)?;

    let mut versions: Vec<ExportVersion> = Vec::new();
    if let Some(file) = &file {
        let rows = pdm_db::list_versions(pool, file.id).await?;
        let by_id: BTreeMap<Uuid, i32> = rows.iter().map(|v| (v.id, v.seq)).collect();
        for row in rows {
            let blob = pdm_db::get_blob_by_id(pool, row.blob_id)
                .await?
                .ok_or_else(|| {
                    pdm_core::PdmError::NotFound(format!("blob of version seq {}", row.seq))
                })?;
            let author = user_email(pool, users, row.author_id).await?;
            versions.push(ExportVersion {
                seq: row.seq,
                version: row.version,
                sha256: blob.sha256.clone(),
                size_bytes: blob.size_bytes,
                committed_at: row.committed_at,
                message: row.commit_message,
                author: Some(author),
                base_seq: row.base_version_id.and_then(|b| by_id.get(&b).copied()),
            });
        }
        versions.sort_by_key(|v| v.seq);
    }
    let head = versions.last().cloned();

    // Properties: computed ones are derived and stay out; JSON nulls have no TOML form.
    let mut properties = BTreeMap::new();
    for prop in pdm_db::list_properties(pool, item.id).await? {
        if prop.computed {
            continue;
        }
        match json_to_toml(&prop.value) {
            Some(value) => {
                properties.insert(prop.prop_key.clone(), value);
            }
            None => report.notes.push(format!(
                "property '{}' of item '{}' is JSON null and has no TOML form; not exported",
                prop.prop_key, item.part_number
            )),
        }
    }
    report.properties += properties.len();

    let mut item_toml = ItemToml::new(item.id, ItemKind::Part, &item.part_number);
    item_toml.description = item.description.clone();
    item_toml.properties = properties;
    // Shared documents linked to this item (issue #83): the tree keeps each link as the
    // document's id, never a path, so a move keeps it working.
    let links: Vec<Uuid> = sqlx::query_scalar(
        "SELECT document_id FROM document_links WHERE org_id = $1 AND item_id = $2
          ORDER BY document_id",
    )
    .bind(item.org_id)
    .bind(item.id)
    .fetch_all(pool)
    .await
    .map_err(pdm_core::PdmError::Db)?;
    item_toml.links = links.into_iter().map(|id| ItemLink { item: id }).collect();
    // Documents the part owns live under the part in its `files/` folder; the folder-tree
    // format for them is not decided yet (docs/vault-folder-tree.md §11), so the export
    // reports them instead of writing them.
    let owned: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM items WHERE org_id = $1 AND document_of = $2",
    )
    .bind(item.org_id)
    .bind(item.id)
    .fetch_one(pool)
    .await
    .map_err(pdm_core::PdmError::Db)?;
    if owned > 0 {
        report.notes.push(format!(
            "item '{}' owns {} document(s); the files/ folder layout is not exported yet",
            item.part_number, owned
        ));
    }
    if let Some(file) = &file {
        item_toml.file = safe_file_name(&file.filename, &mut report.notes);
    }
    if let Some(head) = &head {
        item_toml.head = Some(ItemHead {
            seq: head.seq,
            version: head.version,
            sha256: head.sha256.clone(),
        });
    }

    // Releases pin versions of this item's file.
    let mut releases: Vec<(pdm_core::FileRevision, ExportVersion)> = Vec::new();
    for revision in pdm_db::list_revisions(pool, item.id).await? {
        let pinned = version_seq(pool, revision.version_id).await?;
        match pinned.and_then(|seq| versions.iter().find(|v| v.seq == seq).cloned()) {
            Some(version) => releases.push((revision, version)),
            None => report.notes.push(format!(
                "revision '{}' of item '{}' pins a version outside the file's history; not exported",
                revision.label, item.part_number
            )),
        }
    }

    // The bytes the item needs: one download per distinct SHA within the item.
    let mut needed: BTreeSet<String> = BTreeSet::new();
    for version in &versions {
        needed.insert(version.sha256.clone());
    }
    for (_, version) in &releases {
        needed.insert(version.sha256.clone());
    }

    if dry_run {
        let mut missing = Vec::new();
        for sha in &needed {
            if !store.exists(sha).await {
                missing.push(short_sha(sha));
            }
        }
        if !missing.is_empty() {
            report.notes.push(format!(
                "item '{}' needs blobs missing from the store: {}",
                item.part_number,
                missing.join(", ")
            ));
        }
        let mut planned = 0u64;
        for version in &versions {
            planned += version.size_bytes.max(0) as u64;
        }
        if let Some(head) = &head {
            planned += head.size_bytes.max(0) as u64;
        }
        for (_, version) in &releases {
            planned += version.size_bytes.max(0) as u64;
        }
        report.bytes += planned;
        report.versions += versions.len();
        report.releases += releases.len();
        return Ok(true);
    }

    let mut blob_bytes: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for sha in &needed {
        let bytes = store
            .get_by_sha(sha)
            .await
            .map_err(|e| pdm_core::PdmError::Validation(format!("blob {sha} cannot be read: {e}")))?;
        blob_bytes.insert(sha.clone(), bytes);
    }

    // Write: history blobs, history log, working file, item.toml, releases.
    tokio::fs::create_dir_all(item_dir.join(HISTORY_DIR)).await?;
    let file_name = item_toml.file.clone();
    for version in &versions {
        let bytes = blob_bytes.get(&version.sha256).cloned().ok_or_else(|| {
            pdm_core::PdmError::Validation(format!("blob {} was not downloaded", version.sha256))
        })?;
        let blob_file = history_blob_name(version.seq, &version.sha256, &file_name);
        write_atomic(&item_dir.join(HISTORY_DIR).join(blob_file), &bytes).await?;
        report.bytes += bytes.len() as u64;
    }
    let history = HistoryFile {
        schema: SCHEMA,
        entries: versions
            .iter()
            .map(|v| HistoryEntry {
                seq: v.seq,
                version: v.version,
                sha256: v.sha256.clone(),
                file: file_name.clone(),
                author: v.author.clone(),
                committed_at: v.committed_at,
                message: v.message.clone(),
                base_seq: v.base_seq,
            })
            .collect(),
    };
    write_toml_file(&item_dir.join(HISTORY_DIR).join(HISTORY_TOML), &history).await?;

    if let Some(head) = head.as_ref().filter(|_| !file_name.is_empty()) {
        let bytes = blob_bytes.get(&head.sha256).cloned().ok_or_else(|| {
            pdm_core::PdmError::Validation(format!("head blob {} missing", head.sha256))
        })?;
        write_atomic(&item_dir.join(&file_name), &bytes).await?;
        report.bytes += bytes.len() as u64;
    }

    write_toml_file(&item_dir.join(ITEM_TOML), &item_toml).await?;

    for (revision, version) in &releases {
        let rel_dir = item_dir.join(REVISIONS_DIR).join(revision_dir_name(revision));
        tokio::fs::create_dir_all(&rel_dir).await?;
        let bytes = blob_bytes.get(&version.sha256).cloned().ok_or_else(|| {
            pdm_core::PdmError::Validation(format!("release blob {} missing", version.sha256))
        })?;
        let frozen_name = if file_name.is_empty() {
            "design".to_string()
        } else {
            file_name.clone()
        };
        write_atomic(&rel_dir.join(&frozen_name), &bytes).await?;
        report.bytes += bytes.len() as u64;
        let released_by = match revision.released_by {
            Some(id) => Some(user_email(pool, users, id).await?),
            None => None,
        };
        write_toml_file(
            &rel_dir.join(RELEASE_TOML),
            &ReleaseRecord {
                schema: SCHEMA,
                label: revision.label.clone(),
                kind: revision.kind.clone(),
                seq: version.seq,
                version: version.version,
                sha256: version.sha256.clone(),
                file: frozen_name,
                released_by,
                released_at: revision.released_at,
                note: revision.release_note.clone(),
            },
        )
        .await?;
    }

    report.versions += versions.len();
    report.releases += releases.len();
    Ok(true)
}

/// The seq of a version, or `None` when the version is gone.
async fn version_seq(pool: &PgPool, version_id: Uuid) -> Result<Option<i32>, pdm_core::PdmError> {
    sqlx::query_scalar("SELECT seq FROM file_versions WHERE id = $1")
        .bind(version_id)
        .fetch_optional(pool)
        .await
        .map_err(pdm_core::PdmError::Db)
}

/// The email of a user, cached per export run.
async fn user_email(
    pool: &PgPool,
    users: &mut BTreeMap<Uuid, String>,
    id: Uuid,
) -> Result<String, pdm_core::PdmError> {
    if let Some(email) = users.get(&id) {
        return Ok(email.clone());
    }
    let email = pdm_db::get_user_by_id(pool, id)
        .await?
        .map(|u| u.email)
        .unwrap_or_else(|| "unknown".to_string());
    users.insert(id, email.clone());
    Ok(email)
}

/// The first eight hex characters of a SHA, for reports.
fn short_sha(sha: &str) -> String {
    sha.chars().take(8).collect()
}

/// A name that can be a directory name, or the id when it cannot (with a note). The rules are
/// [`pdm_core::name_problem`], the one rule set for every client.
fn safe_name(name: &str, id: Uuid, notes: &mut Vec<String>) -> String {
    match pdm_core::name_problem(name) {
        None => name.to_string(),
        Some(problem) => {
            notes.push(format!("'{name}' cannot be a directory name: {problem}; its id was used"));
            id.to_string()
        }
    }
}

/// A stored file name the tree can hold. Older rows (from before the name rules) may hold a
/// name such as `../x` or `/abs`; joining that to the item directory would write outside the
/// tree, so it becomes `design<ext>` (or `design`), with a note.
fn safe_file_name(name: &str, notes: &mut Vec<String>) -> String {
    if name.is_empty() || pdm_core::name_problem(name).is_none() {
        return name.to_string();
    }
    let ext = crate::layout::file_ext(name);
    let candidate = format!("design{ext}");
    let fallback = if pdm_core::name_problem(&candidate).is_none() {
        candidate
    } else {
        "design".to_string()
    };
    notes.push(format!("file name '{name}' cannot be a file name in the tree; '{fallback}' was used"));
    fallback
}

/// The directory of a release under `revisions/`: its label, or its id when the label cannot be
/// a directory name (a label such as `../../x` would otherwise escape the item directory). The
/// label itself stays in `release.toml`.
fn revision_dir_name(revision: &pdm_core::FileRevision) -> String {
    label_dir_name(&revision.label, revision.id)
}

fn label_dir_name(label: &str, id: Uuid) -> String {
    match pdm_core::name_problem(label) {
        None => label.to_string(),
        Some(_) => id.to_string(),
    }
}

/// `name`, or `name-2`, `name-3`, … while `used` (lower-cased names) already holds it. A
/// collision gets a note.
fn unique_name(name: &str, used: &mut BTreeSet<String>, notes: &mut Vec<String>) -> String {
    if used.insert(name.to_lowercase()) {
        return name.to_string();
    }
    for n in 2..=1000 {
        let candidate = format!("{name}-{n}");
        if used.insert(candidate.to_lowercase()) {
            notes.push(format!("'{name}' collides case-insensitively; '{candidate}' was used"));
            return candidate;
        }
    }
    let candidate = format!("{name}-{}", &Uuid::new_v4().to_string()[..8]);
    notes.push(format!("'{name}' collides; '{candidate}' was used"));
    candidate
}

/// The directory of every folder, keyed by folder id, built by walking parents. Every path is
/// under `vault_dir`. A cycle or a missing parent puts the folder at the project root, with a
/// note.
fn folder_directory_map(
    folders: &[pdm_core::Folder],
    vault_dir: &Path,
    proj_name: &str,
    notes: &mut Vec<String>,
) -> BTreeMap<Uuid, PathBuf> {
    let mut used: BTreeMap<Option<Uuid>, BTreeSet<String>> = BTreeMap::new();
    let mut out: BTreeMap<Uuid, PathBuf> = BTreeMap::new();
    // Parents before children: the rows come sorted by name, so a child can precede its parent.
    // Each pass places the folders whose parent is placed (or absent); what is left after a pass
    // that placed nothing has a missing or circular parent and goes to the project root.
    let known: BTreeSet<Uuid> = folders.iter().map(|f| f.id).collect();
    let mut ordered: Vec<&pdm_core::Folder> = Vec::with_capacity(folders.len());
    let mut placed: BTreeSet<Uuid> = BTreeSet::new();
    let mut pending: Vec<&pdm_core::Folder> = folders.iter().collect();
    loop {
        let (ready, rest): (Vec<_>, Vec<_>) = pending.into_iter().partition(|f| match f.parent_id {
            Some(p) if known.contains(&p) => placed.contains(&p),
            _ => true,
        });
        if ready.is_empty() {
            ordered.extend(rest);
            break;
        }
        placed.extend(ready.iter().map(|f| f.id));
        ordered.extend(ready);
        pending = rest;
    }
    for folder in ordered {
        let mut notes_here = Vec::new();
        let base = safe_name(&folder.name, folder.id, &mut notes_here);
        let placed_parent = folder.parent_id.filter(|p| out.contains_key(p));
        let parent_dir = match placed_parent.and_then(|p| out.get(&p)) {
            Some(parent) => parent.clone(),
            None => {
                if folder.parent_id.is_some() {
                    notes_here.push(format!(
                        "folder '{}' has a missing or circular parent; put at the project root",
                        folder.name
                    ));
                }
                vault_dir.join(proj_name)
            }
        };
        let used_set = used.entry(placed_parent).or_default();
        let dir_name = unique_name(&base, used_set, &mut notes_here);
        notes.extend(notes_here);
        out.insert(folder.id, parent_dir.join(dir_name));
    }
    out
}

/// A JSON property value as a TOML value, or `None` when it has no TOML form (JSON null).
fn json_to_toml(value: &serde_json::Value) -> Option<toml::Value> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(toml::Value::Boolean(*b)),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(toml::Value::Integer)
            .or_else(|| n.as_f64().map(toml::Value::Float)),
        serde_json::Value::String(s) => Some(toml::Value::String(s.clone())),
        serde_json::Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(json_to_toml(item)?);
            }
            Some(toml::Value::Array(out))
        }
        serde_json::Value::Object(map) => {
            let mut out = toml::map::Map::new();
            for (key, value) in map {
                out.insert(key.clone(), json_to_toml(value)?);
            }
            Some(toml::Value::Table(out))
        }
    }
}

/// Verify the tree at `vault_dir` against the database: rebuild an index from the tree and
/// compare ids, per-version SHA-256 recomputed from the bytes on disk, version counts, head and
/// release records, and properties with the database.
#[allow(clippy::too_many_lines)]
pub async fn verify_export(
    pool: &PgPool,
    org_name: &str,
    vault_dir: &Path,
) -> Result<VerifyReport, pdm_core::PdmError> {
    let org = pdm_db::get_org_by_name(pool, org_name)
        .await?
        .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{org_name}'")))?;
    let index = scan(vault_dir).await?;
    let mut report = VerifyReport::default();

    let mut db_items: BTreeMap<Uuid, pdm_core::ItemSummary> = BTreeMap::new();
    for project in pdm_db::list_projects(pool, org.id, false).await? {
        for item in pdm_db::list_items(pool, org.id, project.id, false).await? {
            db_items.insert(item.id, item);
        }
    }

    for scanned in &index.items {
        let item_dir = vault_dir.join(&scanned.rel_path);
        let Some(db_item) = db_items.get(&scanned.id) else {
            report.diffs.push(format!(
                "tree item '{}' ({}) is not in the database",
                scanned.part_number, scanned.id
            ));
            continue;
        };
        report.items += 1;
        if db_item.part_number != scanned.part_number {
            report.diffs.push(format!(
                "item {}: database part number '{}' vs tree '{}'",
                scanned.id, db_item.part_number, scanned.part_number
            ));
        }
        if db_item.description != scanned.item.description {
            report.diffs.push(format!("item {}: descriptions differ", scanned.id));
        }

        // Versions: the database's seq → SHA map against the history log, and the bytes on
        // disk recomputed against both.
        let file: Option<pdm_core::FileRecord> = sqlx::query_as(
            "SELECT id, item_id, filename, mime_type, created_at FROM files WHERE item_id = $1",
        )
        .bind(scanned.id)
        .fetch_optional(pool)
        .await
        .map_err(pdm_core::PdmError::Db)?;
        let mut db_versions: BTreeMap<i32, String> = BTreeMap::new();
        if let Some(file) = &file {
            for row in pdm_db::list_versions(pool, file.id).await? {
                match pdm_db::get_blob_by_id(pool, row.blob_id).await? {
                    Some(blob) => {
                        db_versions.insert(row.seq, blob.sha256);
                    }
                    None => report.diffs.push(format!(
                        "item {}: version seq {} references a missing blob",
                        scanned.id, row.seq
                    )),
                }
            }
        }
        let history_path = item_dir.join(HISTORY_DIR).join(HISTORY_TOML);
        let history: HistoryFile =
            if tokio::fs::try_exists(&history_path).await.unwrap_or(false) {
                read_toml_file(&history_path).await?
            } else {
                HistoryFile::fresh()
            };
        let tree_versions: BTreeMap<i32, String> =
            history.entries.iter().map(|e| (e.seq, e.sha256.clone())).collect();
        if db_versions.len() != tree_versions.len() {
            report.diffs.push(format!(
                "item {}: {} versions in the database, {} in the tree",
                scanned.id,
                db_versions.len(),
                tree_versions.len()
            ));
        }
        let (history_files, _) = child_file_names(&item_dir.join(HISTORY_DIR)).await;
        for (seq, db_sha) in &db_versions {
            match tree_versions.get(seq) {
                None => report.diffs.push(format!(
                    "item {}: version seq {} is not in the tree",
                    scanned.id, seq
                )),
                Some(tree_sha) if tree_sha != db_sha => report.diffs.push(format!(
                    "item {}: version seq {} SHA differs (database {db_sha}, tree {tree_sha})",
                    scanned.id, seq
                )),
                Some(_) => {
                    report.versions += 1;
                    let prefix = format!("{seq:04}-");
                    match history_files.iter().find(|n| n.starts_with(&prefix)) {
                        None => report.diffs.push(format!(
                            "item {}: version seq {} has no blob file in the tree",
                            scanned.id, seq
                        )),
                        Some(name) => {
                            let on_disk =
                                sha256_file(&item_dir.join(HISTORY_DIR).join(name)).await?;
                            if on_disk != *db_sha {
                                report.diffs.push(format!(
                                    "item {}: version seq {} bytes on disk hash to {on_disk}, database says {db_sha}",
                                    scanned.id, seq
                                ));
                            }
                        }
                    }
                }
            }
        }

        // Head: the database's newest version against item.toml and the working file.
        if let Some((_, head_sha)) = db_versions.iter().max_by_key(|(seq, _)| *seq) {
            match &scanned.item.head {
                None => report.diffs.push(format!(
                    "item {}: the database has a head version, the tree has no head",
                    scanned.id
                )),
                Some(head) if head.sha256 != *head_sha => report.diffs.push(format!(
                    "item {}: head SHA differs (database {head_sha}, tree {})",
                    scanned.id, head.sha256
                )),
                Some(_) => {
                    if !scanned.item.file.is_empty() {
                        let working = item_dir.join(&scanned.item.file);
                        match tokio::fs::try_exists(&working).await {
                            Ok(true) => {
                                let on_disk = sha256_file(&working).await?;
                                if on_disk != *head_sha {
                                    report.diffs.push(format!(
                                        "item {}: working file hashes to {on_disk}, head is {head_sha}",
                                        scanned.id
                                    ));
                                }
                            }
                            _ => report.diffs.push(format!(
                                "item {}: working file '{}' is missing",
                                scanned.id, scanned.item.file
                            )),
                        }
                    }
                }
            }
        }

        // Releases: labels, pinned versions and the frozen bytes.
        let revisions_dir = item_dir.join(REVISIONS_DIR);
        let (tree_labels, _) = child_dir_names(&revisions_dir).await;
        let db_revisions = pdm_db::list_revisions(pool, scanned.id).await?;
        let mut db_labels: BTreeSet<String> = BTreeSet::new();
        for revision in &db_revisions {
            db_labels.insert(revision.label.clone());
            let release_path = revisions_dir.join(revision_dir_name(revision)).join(RELEASE_TOML);
            let Ok(release) = read_toml_file::<ReleaseRecord>(&release_path).await else {
                report.diffs.push(format!(
                    "item {}: revision '{}' has no release.toml in the tree",
                    scanned.id, revision.label
                ));
                continue;
            };
            report.releases += 1;
            let pinned: Option<(i32, String)> =
                sqlx::query_as::<_, (i32, String)>(
                    "SELECT v.seq, b.sha256 FROM file_versions v \
                     JOIN file_blobs b ON b.id = v.blob_id WHERE v.id = $1",
                )
                .bind(revision.version_id)
                .fetch_optional(pool)
                .await
                .map_err(pdm_core::PdmError::Db)?;
            match pinned {
                None => report.diffs.push(format!(
                    "item {}: revision '{}' pins a version with no blob",
                    scanned.id, revision.label
                )),
                Some((seq, sha)) => {
                    if release.seq != seq || release.sha256 != sha {
                        report.diffs.push(format!(
                            "item {}: revision '{}' pins seq {} SHA {sha} in the database, seq {} SHA {} in the tree",
                            scanned.id, revision.label, seq, release.seq, release.sha256
                        ));
                    }
                    if !release.file.is_empty() {
                        let frozen = revisions_dir
                            .join(revision_dir_name(revision))
                            .join(safe_file_name(&release.file, &mut Vec::new()));
                        match tokio::fs::try_exists(&frozen).await {
                            Ok(true) => {
                                let on_disk = sha256_file(&frozen).await?;
                                if on_disk != sha {
                                    report.diffs.push(format!(
                                        "item {}: revision '{}' frozen bytes hash to {on_disk}, database says {sha}",
                                        scanned.id, revision.label
                                    ));
                                }
                            }
                            _ => report.diffs.push(format!(
                                "item {}: revision '{}' frozen file '{}' is missing",
                                scanned.id, revision.label, release.file
                            )),
                        }
                    }
                }
            }
        }
        for label in &tree_labels {
            if !db_labels.contains(label) {
                report.diffs.push(format!(
                    "item {}: revision '{}' is in the tree but not in the database",
                    scanned.id, label
                ));
            }
        }

        // Properties: every non-computed database property must be in the tree with the same
        // value, and nothing extra may be there.
        let db_props: BTreeMap<String, serde_json::Value> =
            pdm_db::list_properties(pool, scanned.id)
                .await?
                .into_iter()
                .filter(|p| !p.computed)
                .map(|p| (p.prop_key, p.value))
                .collect();
        for (key, value) in &db_props {
            let expected = match json_to_toml(value) {
                Some(expected) => expected,
                // JSON null: the export skips it, and so does this check.
                None => continue,
            };
            match scanned.item.properties.get(key) {
                None => report.diffs.push(format!(
                    "item {}: property '{key}' is missing from the tree",
                    scanned.id
                )),
                Some(got) if *got != expected => {
                    report.diffs.push(format!("item {}: property '{key}' differs", scanned.id))
                }
                Some(_) => {}
            }
        }
        for key in scanned.item.properties.keys() {
            if !db_props.contains_key(key) {
                report.diffs.push(format!(
                    "item {}: property '{key}' is in the tree but not in the database",
                    scanned.id
                ));
            }
        }
    }

    Ok(report)
}

/// The file names of a directory, sorted.
async fn child_file_names(dir: &Path) -> (Vec<String>, Option<std::io::Error>) {
    let mut out = Vec::new();
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) => return (out, Some(e)),
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => out.push(entry.file_name().to_string_lossy().to_string()),
            Ok(None) => break,
            Err(e) => return (out, Some(e)),
        }
    }
    out.sort();
    (out, None)
}

/// The directory names of a directory, sorted.
async fn child_dir_names(dir: &Path) -> (Vec<String>, Option<std::io::Error>) {
    let mut out = Vec::new();
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) => return (out, Some(e)),
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                if entry.file_type().await.is_ok_and(|t| t.is_dir()) {
                    out.push(entry.file_name().to_string_lossy().to_string());
                }
            }
            Ok(None) => break,
            Err(e) => return (out, Some(e)),
        }
    }
    out.sort();
    (out, None)
}
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn folder(name: &str, parent: Option<Uuid>) -> pdm_core::Folder {
        pdm_core::Folder {
            id: Uuid::new_v4(),
            org_id: Uuid::nil(),
            project_id: Uuid::nil(),
            parent_id: parent,
            name: name.to_string(),
        }
    }

    #[test]
    fn unsafe_file_names_stay_inside_the_item_directory() {
        let mut notes = Vec::new();
        assert_eq!(safe_file_name("Bracket.sc", &mut notes), "Bracket.sc");
        assert_eq!(safe_file_name("", &mut notes), "");
        assert!(notes.is_empty());
        assert_eq!(safe_file_name("../../etc/x.sc", &mut notes), "design.sc");
        assert_eq!(safe_file_name("/abs/path", &mut notes), "design");
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn a_release_label_that_is_not_a_name_uses_the_release_id() {
        let id = Uuid::new_v4();
        assert_eq!(label_dir_name("A", id), "A");
        for label in ["../../../tmp/x", "/home/x", "..", "a/b"] {
            assert_eq!(label_dir_name(label, id), id.to_string(), "{label}");
        }
    }

    #[test]
    fn a_child_sorted_before_its_parent_still_lands_under_it() {
        let zeta = folder("Zeta", None);
        let alpha = folder("Alpha", Some(zeta.id));
        let mut notes = Vec::new();
        let dirs = folder_directory_map(
            &[alpha.clone(), zeta.clone()],
            Path::new("/v"),
            "P",
            &mut notes,
        );
        assert_eq!(dirs[&zeta.id], Path::new("/v/P/Zeta"));
        assert_eq!(dirs[&alpha.id], Path::new("/v/P/Zeta/Alpha"));
        assert!(notes.is_empty(), "{notes:?}");
    }
}
