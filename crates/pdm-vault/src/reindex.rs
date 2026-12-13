//! The diff a database rebuild from the tree would apply.
//!
//! "The tree is authoritative" means the database index can be rebuilt from it. This module
//! computes what such a rebuild would change: items to add (in the tree, unknown to the
//! database), items to archive (in the database, gone from the tree) and items whose path
//! moved. The pilot reports the diff; applying it is the server's job under the writer lock
//! (see `docs/vault-folder-tree.md` §7).
use std::collections::BTreeMap;
use std::path::Path;

use sqlx::PgPool;
use uuid::Uuid;

use pdm_core::name_problem;

use crate::scan::{self, ItemMoveEvent, ItemRef};

/// What rebuilding the database index from the tree would change.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ReindexReport {
    /// Items in the tree the database does not know, by id.
    pub to_add: Vec<ItemRef>,
    /// Items the database knows but the tree does not, by id.
    pub to_archive: Vec<ItemRef>,
    /// Items in both, at a different path.
    pub moved: Vec<ItemMoveEvent>,
    /// Caveats a human should know.
    pub notes: Vec<String>,
}

/// Compare the tree at `vault_dir` with the database hierarchy of `org_name`. Changes nothing.
pub async fn reindex_diff(
    pool: &PgPool,
    org_name: &str,
    vault_dir: &Path,
) -> Result<ReindexReport, pdm_core::PdmError> {
    let org = pdm_db::get_org_by_name(pool, org_name)
        .await?
        .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{org_name}'")))?;
    let index = scan::scan(vault_dir).await?;
    let mut report = ReindexReport::default();

    // The database hierarchy: item id → (part number, the path its structure gives it).
    let mut db_items: BTreeMap<Uuid, (String, String)> = BTreeMap::new();
    let mut sanitized = false;
    for project in pdm_db::list_projects(pool, org.id, false).await? {
        if name_problem(&project.name).is_some() {
            sanitized = true;
        }
        let folders = pdm_db::list_folders(pool, org.id, project.id).await?;
        let by_id: BTreeMap<Uuid, &pdm_core::Folder> = folders.iter().map(|f| (f.id, f)).collect();
        for folder in &folders {
            if name_problem(&folder.name).is_some() {
                sanitized = true;
            }
        }
        for item in pdm_db::list_items(pool, org.id, project.id, false).await? {
            if name_problem(&item.part_number).is_some() {
                sanitized = true;
            }
            let mut chain = vec![project.name.clone()];
            let mut folder = item.folder_id.and_then(|id| by_id.get(&id).copied());
            let mut guard = 0;
            while let Some(f) = folder {
                chain.push(f.name.clone());
                folder = f.parent_id.and_then(|id| by_id.get(&id).copied());
                guard += 1;
                if guard > 64 {
                    break;
                }
            }
            // The item's own directory is named after its part number (the export's choice).
            chain.push(item.part_number.clone());
            db_items.insert(item.id, (item.part_number.clone(), chain.join("/")));
        }
    }
    if sanitized {
        report.notes.push(
            "some database names cannot be directory names; an export replaces them with ids, \
             so path comparisons involving them are approximate"
                .into(),
        );
    }

    let tree_by_id: BTreeMap<Uuid, &scan::ScannedItem> =
        index.items.iter().map(|i| (i.id, i)).collect();
    for (id, item) in &tree_by_id {
        match db_items.get(id) {
            None => report.to_add.push(ItemRef {
                id: *id,
                part_number: item.part_number.clone(),
                rel_path: item.rel_path.clone(),
            }),
            Some((_, db_path)) if db_path.as_str() != item.rel_path => report.moved.push(ItemMoveEvent {
                id: *id,
                part_number: item.part_number.clone(),
                from: db_path.clone(),
                to: item.rel_path.clone(),
            }),
            Some(_) => {}
        }
    }
    for (id, (part_number, db_path)) in &db_items {
        if !tree_by_id.contains_key(id) {
            report.to_archive.push(ItemRef {
                id: *id,
                part_number: part_number.clone(),
                rel_path: db_path.clone(),
            });
        }
    }

    report
        .to_add
        .sort_by(|a, b| a.part_number.cmp(&b.part_number).then(a.id.cmp(&b.id)));
    report
        .to_archive
        .sort_by(|a, b| a.part_number.cmp(&b.part_number).then(a.id.cmp(&b.id)));
    report
        .moved
        .sort_by(|a, b| a.part_number.cmp(&b.part_number).then(a.id.cmp(&b.id)));
    Ok(report)
}