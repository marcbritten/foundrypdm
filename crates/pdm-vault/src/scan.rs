//! Read the folder tree into an index: projects → folders → items, with history and release
//! counts. The scan is the read side of "the tree is authoritative": it finds every item by the
//! `id` in its `item.toml`, wherever the file manager put it, and flags what is wrong —
//! duplicate ids, external edits, interrupted check-ins, names that cannot be mirrored, stray
//! releases.
//!
//! Diffing two scans reports moves and changes ([`diff_indexes`]). See
//! `docs/vault-folder-tree.md` §6–§7.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use pdm_core::name_problem;
use serde::Serialize;
use uuid::Uuid;

use crate::layout::*;

/// One item as the scan found it.
#[derive(Debug, Clone, Serialize)]
pub struct ScannedItem {
    /// The identity from `item.toml`. Survives every move.
    pub id: Uuid,
    pub kind: ItemKind,
    pub part_number: String,
    /// Path relative to the vault root, `/`-separated, e.g. `Fixtures/Brackets/Bracket`.
    pub rel_path: String,
    /// The parsed `item.toml`.
    pub item: ItemToml,
    /// Entries in `.history/history.toml`.
    pub versions: usize,
    /// Labels found under `revisions/`.
    pub releases: Vec<String>,
    /// SHA-256 of the working file on disk, when it exists and could be read.
    pub working_sha: Option<String>,
}

/// A lightweight reference to an item, for trees and diffs.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ItemRef {
    pub id: Uuid,
    pub part_number: String,
    pub rel_path: String,
}

/// What the scan found wrong with part of the tree.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ScanIssueKind {
    /// Two directories claim the same id (a copied folder). The item at the indexed path keeps
    /// the id; every claiming path is listed.
    DuplicateId,
    /// `item.toml` could not be parsed.
    BadItemToml,
    /// `item.toml` has a schema the reader does not know.
    UnknownSchema,
    /// The working file named in `item.toml` does not exist.
    MissingWorkingFile,
    /// The working file does not match the head: edited outside the server, or a file with no
    /// head at all.
    ExternalEdit,
    /// A name no user on Windows, macOS or Linux can mirror (see [`name_problem`]).
    UnsafeName,
    /// Two names in one directory differ only by case.
    DuplicateName,
    /// An `item.toml` directly at the vault root, outside any project.
    ItemOutsideProject,
    /// A `revisions/<label>` directory without a readable `release.toml` or its frozen bytes.
    StrayRevision,
    /// The history has a newer entry than the head: an interrupted check-in. Recovery finishes
    /// it from `.history`.
    StaleHead,
    /// A directory or file could not be read.
    UnreadableDirectory,
}

/// One problem the scan found.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ScanIssue {
    pub kind: ScanIssueKind,
    /// Path relative to the vault root.
    pub path: String,
    pub detail: String,
}

/// One folder of the tree.
#[derive(Debug, Clone, Serialize)]
pub struct FolderNode {
    pub name: String,
    pub rel_path: String,
    pub subfolders: Vec<FolderNode>,
    /// The items directly in this folder.
    pub items: Vec<ItemRef>,
}

/// One project of the tree.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectNode {
    pub name: String,
    pub rel_path: String,
    pub subfolders: Vec<FolderNode>,
    /// Items directly in the project directory (`folder_id` NULL in the database).
    pub items: Vec<ItemRef>,
}

/// The whole tree as the scan read it.
#[derive(Debug, Clone, Serialize)]
pub struct VaultIndex {
    pub vault_id: Uuid,
    pub scanned_at: DateTime<Utc>,
    /// Projects sorted by name.
    pub projects: Vec<ProjectNode>,
    /// Every item, flat, sorted by `rel_path`.
    pub items: Vec<ScannedItem>,
    /// Every problem, sorted by path then kind.
    pub issues: Vec<ScanIssue>,
}

impl VaultIndex {
    /// The item with this id, wherever the tree put it.
    pub fn item(&self, id: Uuid) -> Option<&ScannedItem> {
        self.items.iter().find(|i| i.id == id)
    }
}

/// An item that changed path between two scans.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ItemMoveEvent {
    pub id: Uuid,
    pub part_number: String,
    pub from: String,
    pub to: String,
}

/// What changed between two scans of the same vault.
#[derive(Debug, Clone, Serialize, Default, PartialEq, Eq)]
pub struct IndexDiff {
    /// Ids in the new index but not the old.
    pub added: Vec<ItemRef>,
    /// Ids in the old index but not the new.
    pub removed: Vec<ItemRef>,
    /// Ids in both, at a different path.
    pub moved: Vec<ItemMoveEvent>,
    /// Ids in both at the same path, but with a different head SHA-256 or version count.
    pub changed_head: Vec<ItemRef>,
}

/// Diff two scans: moves carry both paths, so clients can move their working copies.
pub fn diff_indexes(old: &VaultIndex, new: &VaultIndex) -> IndexDiff {
    let mut diff = IndexDiff::default();
    for item in &new.items {
        match old.item(item.id) {
            None => diff.added.push(ItemRef {
                id: item.id,
                part_number: item.part_number.clone(),
                rel_path: item.rel_path.clone(),
            }),
            Some(previous) if previous.rel_path != item.rel_path => {
                diff.moved.push(ItemMoveEvent {
                    id: item.id,
                    part_number: item.part_number.clone(),
                    from: previous.rel_path.clone(),
                    to: item.rel_path.clone(),
                })
            }
            Some(previous)
                if previous.item.head != item.item.head || previous.versions != item.versions =>
            {
                diff.changed_head.push(ItemRef {
                    id: item.id,
                    part_number: item.part_number.clone(),
                    rel_path: item.rel_path.clone(),
                })
            }
            Some(_) => {}
        }
    }
    for item in &old.items {
        if new.item(item.id).is_none() {
            diff.removed.push(ItemRef {
                id: item.id,
                part_number: item.part_number.clone(),
                rel_path: item.rel_path.clone(),
            });
        }
    }
    diff
}

// ── The scan ──────────────────────────────────────────────────────────────

struct Scanner {
    issues: Vec<ScanIssue>,
    items: Vec<ScannedItem>,
    /// Every path that claims each id, for duplicate detection.
    claims: BTreeMap<Uuid, Vec<String>>,
}

/// Read the vault at `vault_dir` into an index. Refuses a directory that is not a vault (no
/// `.foundrypdm/vault.toml`) or one with a schema or layout the reader does not know.
pub async fn scan(vault_dir: &Path) -> Result<VaultIndex, pdm_core::PdmError> {
    let meta_path = vault_dir.join(VLT_DIR).join(VAULT_TOML);
    if !tokio::fs::try_exists(&meta_path).await.unwrap_or(false) {
        return Err(pdm_core::PdmError::NotFound(format!(
            "{} is not a vault: {} is missing",
            vault_dir.display(),
            meta_path.display()
        )));
    }
    let meta: VaultMeta = read_toml_file(&meta_path).await?;
    if meta.schema != SCHEMA {
        return Err(pdm_core::PdmError::Validation(format!(
            "{} has vault schema {}, this reader knows {SCHEMA}",
            meta_path.display(),
            meta.schema
        )));
    }
    if meta.layout != LAYOUT {
        return Err(pdm_core::PdmError::Validation(format!(
            "{} has layout version {}, this reader knows {LAYOUT}",
            meta_path.display(),
            meta.layout
        )));
    }

    let mut scanner = Scanner {
        issues: Vec::new(),
        items: Vec::new(),
        claims: BTreeMap::new(),
    };

    let mut projects = Vec::new();
    let (root_children, root_read_error) = child_directories(vault_dir).await;
    if let Some(e) = root_read_error {
        scanner.issue(
            ScanIssueKind::UnreadableDirectory,
            "",
            format!("cannot read the vault root: {e}"),
        );
    }
    for (name, path) in root_children {
        if name == VLT_DIR {
            continue;
        }
        if let Some(problem) = name_problem(&name) {
            scanner.issue(ScanIssueKind::UnsafeName, &name, format!("name {problem}"));
        }
        let project = scanner.scan_project(&name, &path).await?;
        projects.push(project);
    }

    // An item.toml directly at the vault root is outside every project.
    if tokio::fs::try_exists(vault_dir.join(ITEM_TOML)).await.unwrap_or(false) {
        scanner.issue(
            ScanIssueKind::ItemOutsideProject,
            "",
            "an item.toml at the vault root is outside every project".into(),
        );
    }

    // Duplicate ids: every path that claims an id seen more than once.
    let mut duplicates: Vec<(Uuid, Vec<String>)> = scanner
        .claims
        .iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(id, paths)| (*id, paths.clone()))
        .collect();
    duplicates.sort_by_key(|(id, _)| *id);
    for (id, paths) in duplicates {
        scanner.issue(
            ScanIssueKind::DuplicateId,
            &paths[0],
            format!("id {id} is claimed by {} paths: {}", paths.len(), paths.join(", ")),
        );
    }

    scanner.items.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    scanner
        .issues
        .sort_by(|a, b| (&a.path, a.kind).cmp(&(&b.path, b.kind)));
    projects.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(VaultIndex {
        vault_id: meta.vault_id,
        scanned_at: Utc::now(),
        projects,
        items: std::mem::take(&mut scanner.items),
        issues: std::mem::take(&mut scanner.issues),
    })
}

/// A directory frame of the iterative walk: the directory being scanned, its children not yet
/// visited, and what has been found so far.
struct Frame {
    name: String,
    rel: String,
    pending: Vec<(String, PathBuf)>,
    items: Vec<ItemRef>,
    subfolders: Vec<FolderNode>,
}

impl Scanner {
    fn issue(&mut self, kind: ScanIssueKind, rel_path: &str, detail: String) {
        self.issues.push(ScanIssue {
            kind,
            path: rel_path.to_string(),
            detail,
        });
    }

    /// One project directory: it may hold an `item.toml` itself (a `folder_id` NULL item in the
    /// database) plus folders and item directories.
    async fn scan_project(&mut self, name: &str, path: &Path) -> Result<ProjectNode, pdm_core::PdmError> {
        let mut node = ProjectNode {
            name: name.to_string(),
            rel_path: name.to_string(),
            subfolders: Vec::new(),
            items: Vec::new(),
        };
        // The project directory itself may be an item (folder_id NULL in the database).
        if tokio::fs::try_exists(path.join(ITEM_TOML)).await.unwrap_or(false)
            && let Some(item_ref) = self.scan_item(name, path, "").await?
        {
            node.items.push(item_ref);
        }
        let (children, read_error) = child_directories(path).await;
        if let Some(e) = read_error {
            self.issue(
                ScanIssueKind::UnreadableDirectory,
                name,
                format!("cannot read the project directory: {e}"),
            );
        }
        self.scan_children(name, children, &mut node.items, &mut node.subfolders)
            .await?;
        Ok(node)
    }

    /// A directory frame of the iterative walk lives at module level ([`Frame`]); the walk is
    /// an iterative depth-first search over an explicit stack, because an async recursive
    /// function would need boxing.
    async fn scan_children(
        &mut self,
        name: &str,
        children: Vec<(String, PathBuf)>,
        items: &mut Vec<ItemRef>,
        subfolders: &mut Vec<FolderNode>,
    ) -> Result<(), pdm_core::PdmError> {
        self.check_child_names(name, &children);
        let mut stack = vec![Frame {
            name: name.to_string(),
            rel: name.to_string(),
            pending: children,
            items: Vec::new(),
            subfolders: Vec::new(),
        }];
        while let Some(top) = stack.last_mut() {
            if top.pending.is_empty() {
                // This directory is done: attach it to its parent, or finish the walk.
                let Some(done) = stack.pop() else { break };
                match stack.last_mut() {
                    Some(parent) => parent.subfolders.push(FolderNode {
                        name: done.name,
                        rel_path: done.rel,
                        subfolders: done.subfolders,
                        items: done.items,
                    }),
                    None => {
                        *items = done.items;
                        *subfolders = done.subfolders;
                    }
                }
                continue;
            }
            let (child_name, child_path) = top.pending.remove(0);
            let frame_rel = top.rel.clone();
            let is_item = tokio::fs::try_exists(child_path.join(ITEM_TOML))
                .await
                .unwrap_or(false);
            if is_item {
                if let Some(item_ref) =
                    self.scan_item(&child_name, &child_path, &frame_rel).await?
                    && let Some(top) = stack.last_mut()
                {
                    top.items.push(item_ref);
                }
            } else {
                let rel = format!("{frame_rel}/{child_name}");
                let (grandchildren, read_error) = child_directories(&child_path).await;
                if let Some(e) = read_error {
                    self.issue(
                        ScanIssueKind::UnreadableDirectory,
                        &rel,
                        format!("cannot read the folder: {e}"),
                    );
                }
                self.check_child_names(&rel, &grandchildren);
                stack.push(Frame {
                    name: child_name,
                    rel,
                    pending: grandchildren,
                    items: Vec::new(),
                    subfolders: Vec::new(),
                });
            }
        }
        subfolders.sort_by(|a, b| a.name.cmp(&b.name));
        items.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        Ok(())
    }

    /// The name rules of one directory's children: distinct ignoring case, and mirrorable on
    /// every platform.
    fn check_child_names(&mut self, name: &str, children: &[(String, PathBuf)]) {
        let child_names: Vec<String> = children.iter().map(|(n, _)| n.clone()).collect();
        if let Some((a, b)) = case_duplicate_pair(&child_names) {
            self.issue(
                ScanIssueKind::DuplicateName,
                name,
                format!("names '{a}' and '{b}' differ only by case"),
            );
        }
        for (child_name, _) in children {
            if let Some(problem) = name_problem(child_name) {
                let rel = format!("{name}/{child_name}");
                self.issue(ScanIssueKind::UnsafeName, &rel, format!("name {problem}"));
            }
        }
    }

    /// One item directory: parse `item.toml`, check the working file against the head, count
    /// history entries and releases. Returns the item reference, or `None` when the `item.toml`
    /// is unusable.
    async fn scan_item(
        &mut self,
        name: &str,
        path: &Path,
        parent_rel: &str,
    ) -> Result<Option<ItemRef>, pdm_core::PdmError> {
        let rel_path = if parent_rel.is_empty() {
            name.to_string()
        } else {
            format!("{parent_rel}/{name}")
        };
        let item_path = path.join(ITEM_TOML);
        let text = match tokio::fs::read_to_string(&item_path).await {
            Ok(text) => text,
            Err(e) => {
                self.issue(
                    ScanIssueKind::UnreadableDirectory,
                    &rel_path,
                    format!("cannot read {}: {e}", item_path.display()),
                );
                return Ok(None);
            }
        };
        let item: ItemToml = match parse_toml(&text, &item_path.display().to_string()) {
            Ok(item) => item,
            Err(e) => {
                self.issue(ScanIssueKind::BadItemToml, &rel_path, e.to_string());
                return Ok(None);
            }
        };
        if item.schema != SCHEMA {
            self.issue(
                ScanIssueKind::UnknownSchema,
                &rel_path,
                format!("item schema {} is unknown; this reader knows {SCHEMA}", item.schema),
            );
        }

        self.claims.entry(item.id).or_default().push(rel_path.clone());

        // The working file against the head.
        let mut working_sha = None;
        if !item.file.is_empty() {
            let working = path.join(&item.file);
            match tokio::fs::try_exists(&working).await {
                Ok(false) => {
                    self.issue(
                        ScanIssueKind::MissingWorkingFile,
                        &rel_path,
                        format!("the working file '{}' is missing", item.file),
                    );
                }
                Ok(true) => match sha256_file(&working).await {
                    Ok(sha) => {
                        working_sha = Some(sha.clone());
                        match &item.head {
                            None => self.issue(
                                ScanIssueKind::ExternalEdit,
                                &rel_path,
                                format!(
                                    "'{}' is present but the item has no head: it was not \
                                     checked in through the server",
                                    item.file
                                ),
                            ),
                            Some(head) if head.sha256 != sha => self.issue(
                                ScanIssueKind::ExternalEdit,
                                &rel_path,
                                format!(
                                    "'{}' was changed outside the server: head is {}, the file \
                                     is {}",
                                    item.file, head.sha256, sha
                                ),
                            ),
                            Some(_) => {}
                        }
                    }
                    Err(e) => {
                        self.issue(
                            ScanIssueKind::UnreadableDirectory,
                            &rel_path,
                            format!("cannot read the working file: {e}"),
                        );
                    }
                },
                Err(e) => {
                    self.issue(
                        ScanIssueKind::UnreadableDirectory,
                        &rel_path,
                        format!("cannot check the working file: {e}"),
                    );
                }
            }
        }

        // History: entry count, and an interrupted check-in (history newer than head).
        let mut versions = 0;
        let history_path = path.join(HISTORY_DIR).join(HISTORY_TOML);
        if tokio::fs::try_exists(&history_path).await.unwrap_or(false) {
            match read_toml_file::<HistoryFile>(&history_path).await {
                Ok(history) => {
                    versions = history.entries.len();
                    if let Some(latest) = history.latest() {
                        let head_behind = match &item.head {
                            None => true,
                            Some(head) => head.seq < latest.seq,
                        };
                        if head_behind {
                            self.issue(
                                ScanIssueKind::StaleHead,
                                &rel_path,
                                format!(
                                    "history has seq {} but the head is older: an interrupted \
                                     check-in; recovery finishes it",
                                    latest.seq
                                ),
                            );
                        }
                    }
                }
                Err(e) => {
                    self.issue(ScanIssueKind::BadItemToml, &rel_path, format!("{}: {e}", history_path.display()));
                }
            }
        }

        // Releases: every label directory must hold a readable release.toml and its bytes.
        let mut releases = Vec::new();
        let revisions_dir = path.join(REVISIONS_DIR);
        if tokio::fs::try_exists(&revisions_dir).await.unwrap_or(false) {
            let (labels, read_error) = child_directories(&revisions_dir).await;
            if let Some(e) = read_error {
                self.issue(
                    ScanIssueKind::UnreadableDirectory,
                    &rel_path,
                    format!("cannot read the revisions directory: {e}"),
                );
            }
            for (label, label_path) in labels {
                let release_path = label_path.join(RELEASE_TOML);
                match read_toml_file::<ReleaseRecord>(&release_path).await {
                    Ok(release) => {
                        let frozen = label_path.join(&release.file);
                        let frozen_ok = !release.file.is_empty()
                            && tokio::fs::try_exists(&frozen).await.unwrap_or(false);
                        if frozen_ok {
                            releases.push(label);
                        } else {
                            self.issue(
                                ScanIssueKind::StrayRevision,
                                &rel_path,
                                format!(
                                    "revision '{label}' has no frozen bytes ('{}')",
                                    release.file
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        self.issue(
                            ScanIssueKind::StrayRevision,
                            &rel_path,
                            format!("revision '{label}' has no readable {RELEASE_TOML}: {e}"),
                        );
                    }
                }
            }
        }
        releases.sort();

        self.items.push(ScannedItem {
            id: item.id,
            kind: item.kind,
            part_number: item.part_number.clone(),
            rel_path: rel_path.clone(),
            item: item.clone(),
            versions,
            releases,
            working_sha,
        });
        Ok(Some(ItemRef {
            id: item.id,
            part_number: item.part_number.clone(),
            rel_path,
        }))
    }
}

/// The child directories of `dir`, sorted by name, plus the error when the directory could not
/// be read. A missing directory comes back empty without an error; the caller decides whether
/// that is a problem.
async fn child_directories(dir: &Path) -> (Vec<(String, PathBuf)>, Option<std::io::Error>) {
    let mut out = Vec::new();
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) => return (out, Some(e)),
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                if let Ok(file_type) = entry.file_type().await
                    && file_type.is_dir()
                {
                    out.push((entry.file_name().to_string_lossy().to_string(), entry.path()));
                }
            }
            Ok(None) => break,
            Err(e) => return (out, Some(e)),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    (out, None)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_vault(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pdm-vault-scan-{}-{name}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A minimal vault: `.foundrypdm/vault.toml` and nothing else.
    async fn new_vault(name: &str) -> PathBuf {
        let dir = temp_vault(name);
        std::fs::create_dir_all(dir.join(VLT_DIR)).unwrap();
        std::fs::write(
            dir.join(VLT_DIR).join(VAULT_TOML),
            to_toml_string(&VaultMeta::fresh(None)).unwrap(),
        )
        .unwrap();
        dir
    }

    /// An item directory with a valid `item.toml`, a working file and a head that matches.
    async fn put_item(vault: &Path, rel: &str, id: Uuid, part_number: &str, bytes: &[u8]) {
        let dir = vault.join(rel);
        std::fs::create_dir_all(dir.join(HISTORY_DIR)).unwrap();
        let sha = sha256_hex(bytes);
        std::fs::write(dir.join("design.bin"), bytes).unwrap();
        let mut item = ItemToml::new(id, ItemKind::Part, part_number);
        item.file = "design.bin".into();
        item.head = Some(ItemHead {
            seq: 1,
            version: 1,
            sha256: sha,
        });
        std::fs::write(
            dir.join(ITEM_TOML),
            to_toml_string(&item).unwrap(),
        )
        .unwrap();
        let mut history = HistoryFile::fresh();
        history.entries.push(HistoryEntry {
            seq: 1,
            version: 1,
            sha256: sha256_hex(bytes),
            file: "design.bin".into(),
            author: None,
            committed_at: Utc::now(),
            message: "first".into(),
            base_seq: None,
        });
        std::fs::write(
            dir.join(HISTORY_DIR).join(HISTORY_TOML),
            to_toml_string(&history).unwrap(),
        )
        .unwrap();
    }

    fn issue_kinds(index: &VaultIndex) -> Vec<ScanIssueKind> {
        index.issues.iter().map(|i| i.kind).collect()
    }

    #[tokio::test]
    async fn scan_refuses_a_directory_that_is_not_a_vault() {
        let dir = temp_vault("notavault");
        let result = scan(&dir).await;
        assert!(result.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn an_empty_vault_scans_clean() {
        let vault = new_vault("empty").await;
        let index = scan(&vault).await.unwrap();
        assert!(index.projects.is_empty());
        assert!(index.items.is_empty());
        assert!(index.issues.is_empty());
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn the_tree_becomes_the_index() {
        let vault = new_vault("tree").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Brackets/Bracket", id, "100-0042", b"v1 bytes").await;
        // An item directly in the project directory (folder_id NULL in the database).
        let root_item_id = Uuid::new_v4();
        put_item(&vault, "Fixtures/RootItem", root_item_id, "100-0001", b"root").await;

        let index = scan(&vault).await.unwrap();
        assert_eq!(index.projects.len(), 1);
        assert_eq!(index.projects[0].name, "Fixtures");
        assert_eq!(index.projects[0].items.len(), 1);
        assert_eq!(index.projects[0].subfolders.len(), 1);
        assert_eq!(index.projects[0].subfolders[0].name, "Brackets");
        assert_eq!(index.items.len(), 2);
        assert!(index.issues.is_empty(), "{:?}", index.issues);

        let item = index.item(id).unwrap();
        assert_eq!(item.part_number, "100-0042");
        assert_eq!(item.rel_path, "Fixtures/Brackets/Bracket");
        assert_eq!(item.versions, 1);
        assert_eq!(
            item.working_sha.as_deref(),
            Some(sha256_hex(b"v1 bytes").as_str())
        );
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn a_moved_item_keeps_its_id_and_the_diff_reports_both_paths() {
        let vault = new_vault("move").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Brackets/Bracket", id, "100-0042", b"v1").await;
        let before = scan(&vault).await.unwrap();

        // A file manager move: the whole item directory changes path.
        std::fs::create_dir_all(vault.join("Fixtures/Plates")).unwrap();
        std::fs::rename(
            vault.join("Fixtures/Brackets/Bracket"),
            vault.join("Fixtures/Plates/Bracket"),
        )
        .unwrap();
        std::fs::remove_dir_all(vault.join("Fixtures/Brackets")).unwrap();

        let after = scan(&vault).await.unwrap();
        let item = after.item(id).unwrap();
        assert_eq!(item.rel_path, "Fixtures/Plates/Bracket");
        assert_eq!(item.versions, 1);

        let diff = diff_indexes(&before, &after);
        assert_eq!(diff.moved.len(), 1);
        assert_eq!(diff.moved[0].id, id);
        assert_eq!(diff.moved[0].from, "Fixtures/Brackets/Bracket");
        assert_eq!(diff.moved[0].to, "Fixtures/Plates/Bracket");
        assert!(diff.added.is_empty());
        assert!(diff.removed.is_empty());
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn a_copied_item_folder_is_flagged_and_the_original_keeps_the_id() {
        let vault = new_vault("copy").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Bracket", id, "100-0042", b"v1").await;
        // A copy in the file manager: same item.toml, same id, new path.
        std::fs::rename(vault.join("Fixtures/Bracket"), vault.join("Fixtures/Bracket-copy")).unwrap();
        std::fs::create_dir_all(vault.join("Fixtures/Bracket")).unwrap();
        std::fs::copy(
            vault.join("Fixtures/Bracket-copy").join(ITEM_TOML),
            vault.join("Fixtures/Bracket").join(ITEM_TOML),
        )
        .unwrap();
        std::fs::copy(
            vault.join("Fixtures/Bracket-copy").join("design.bin"),
            vault.join("Fixtures/Bracket").join("design.bin"),
        )
        .unwrap();

        let index = scan(&vault).await.unwrap();
        assert!(issue_kinds(&index).contains(&ScanIssueKind::DuplicateId));
        let duplicate = index
            .issues
            .iter()
            .find(|i| i.kind == ScanIssueKind::DuplicateId)
            .unwrap();
        assert!(duplicate.detail.contains("Fixtures/Bracket"));
        assert!(duplicate.detail.contains("Fixtures/Bracket-copy"));
        // Both are in the index; the id resolves to one of them (the first by path).
        assert_eq!(index.items.len(), 2);
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn an_externally_edited_working_file_is_flagged() {
        let vault = new_vault("external").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Bracket", id, "100-0042", b"v1").await;
        // Edit the working file by hand.
        std::fs::write(vault.join("Fixtures/Bracket/design.bin"), b"hand edited").unwrap();

        let index = scan(&vault).await.unwrap();
        assert!(issue_kinds(&index).contains(&ScanIssueKind::ExternalEdit));
        let issue = index
            .issues
            .iter()
            .find(|i| i.kind == ScanIssueKind::ExternalEdit)
            .unwrap();
        assert!(issue.detail.contains("changed outside the server"));
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn a_missing_working_file_is_flagged() {
        let vault = new_vault("missing").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Bracket", id, "100-0042", b"v1").await;
        std::fs::remove_file(vault.join("Fixtures/Bracket/design.bin")).unwrap();

        let index = scan(&vault).await.unwrap();
        assert!(issue_kinds(&index).contains(&ScanIssueKind::MissingWorkingFile));
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn a_broken_item_toml_is_flagged_and_does_not_stop_the_scan() {
        let vault = new_vault("broken").await;
        let good = Uuid::new_v4();
        put_item(&vault, "Fixtures/Good", good, "100-0001", b"good").await;
        let bad_dir = vault.join("Fixtures/Bad");
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(bad_dir.join(ITEM_TOML), "schema = 1\nid = not a uuid\n").unwrap();

        let index = scan(&vault).await.unwrap();
        assert!(issue_kinds(&index).contains(&ScanIssueKind::BadItemToml));
        assert_eq!(index.items.len(), 1);
        assert!(index.item(good).is_some());
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn names_that_cannot_be_mirrored_are_flagged() {
        let vault = new_vault("names").await;
        std::fs::create_dir_all(vault.join("Fixtures/Bad:Name")).unwrap();
        std::fs::create_dir_all(vault.join("Fixtures/same")).unwrap();
        std::fs::create_dir_all(vault.join("Fixtures/SAME")).unwrap();

        let index = scan(&vault).await.unwrap();
        let kinds = issue_kinds(&index);
        assert!(kinds.contains(&ScanIssueKind::UnsafeName));
        assert!(kinds.contains(&ScanIssueKind::DuplicateName));
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn a_stray_release_directory_is_flagged() {
        let vault = new_vault("stray").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Bracket", id, "100-0042", b"v1").await;
        std::fs::create_dir_all(vault.join("Fixtures/Bracket/revisions/A")).unwrap();
        // No release.toml, no bytes.

        let index = scan(&vault).await.unwrap();
        assert!(issue_kinds(&index).contains(&ScanIssueKind::StrayRevision));
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn a_release_with_its_bytes_is_counted() {
        let vault = new_vault("released").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Bracket", id, "100-0042", b"v1").await;
        let rel = vault.join("Fixtures/Bracket/revisions/A");
        std::fs::create_dir_all(&rel).unwrap();
        std::fs::write(rel.join("design.bin"), b"v1 bytes").unwrap();
        std::fs::write(
            rel.join(RELEASE_TOML),
            to_toml_string(&ReleaseRecord {
                schema: SCHEMA,
                label: "A".into(),
                kind: "production".into(),
                seq: 1,
                version: 1,
                sha256: sha256_hex(b"v1 bytes"),
                file: "design.bin".into(),
                released_by: Some("a@acme.com".into()),
                released_at: Utc::now(),
                note: String::new(),
            })
            .unwrap(),
        )
        .unwrap();

        let index = scan(&vault).await.unwrap();
        assert!(index.issues.is_empty(), "{:?}", index.issues);
        assert_eq!(index.items[0].releases, vec!["A".to_string()]);
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn an_interrupted_check_in_is_flagged_as_stale_head() {
        let vault = new_vault("stale").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Bracket", id, "100-0042", b"v1").await;
        // History gains an entry the head never saw (the server stopped mid check-in).
        let history_path = vault.join("Fixtures/Bracket/.history/history.toml");
        let mut history: HistoryFile =
            toml::from_str(&std::fs::read_to_string(&history_path).unwrap()).unwrap();
        history.entries.push(HistoryEntry {
            seq: 2,
            version: 2,
            sha256: sha256_hex(b"v2"),
            file: "design.bin".into(),
            author: None,
            committed_at: Utc::now(),
            message: "second".into(),
            base_seq: Some(1),
        });
        std::fs::write(&history_path, to_toml_string(&history).unwrap()).unwrap();

        let index = scan(&vault).await.unwrap();
        assert!(issue_kinds(&index).contains(&ScanIssueKind::StaleHead));
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[tokio::test]
    async fn a_checkin_that_changes_the_head_shows_in_the_diff() {
        let vault = new_vault("changed").await;
        let id = Uuid::new_v4();
        put_item(&vault, "Fixtures/Bracket", id, "100-0042", b"v1").await;
        let before = scan(&vault).await.unwrap();
        // A new version, same path.
        put_item(&vault, "Fixtures/Bracket", id, "100-0042", b"v2").await;
        let after = scan(&vault).await.unwrap();
        let diff = diff_indexes(&before, &after);
        assert_eq!(diff.changed_head.len(), 1);
        assert_eq!(diff.changed_head[0].id, id);
        assert!(diff.moved.is_empty());
        std::fs::remove_dir_all(&vault).unwrap();
    }
}