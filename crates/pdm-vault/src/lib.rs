//! The folder-backed vault: the mounted directory tree *is* the structure.
//!
//! Projects, folders and items are directories; an item is a folder holding an `item.toml`
//! with its stable id, part number, properties, tooling and links. Versions live next to the
//! item in `.history/`, releases in `revisions/<label>/`. The database becomes an index that
//! can be rebuilt from the tree at any time.
//!
//! See `docs/vault-folder-tree.md` for the full design. This crate is the pilot:
//!
//! - [`layout`]: the file formats (`vault.toml`, `item.toml`, `history.toml`, `release.toml`),
//!   the name rules and the atomic write.
//! - [`lock`]: the single-writer lock (`.foundrypdm/writer.lock`).
//! - [`scan`]: read the tree into an index; flag duplicates, external edits and stray files.
//! - [`checkin`]: record a check-in (history first, then working file, then head) and finish
//!   one that was interrupted.
//! - [`export`]: write a folder tree from the database and blob store (the migration), with a
//!   dry run, and [`verify_export`], which rebuilds an index from the tree and compares it
//!   with the database.
//! - [`reindex`]: the diff a database rebuild from the tree would apply.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

pub mod checkin;
pub mod export;
pub mod layout;
pub mod lock;
pub mod reindex;
pub mod scan;

pub use checkin::{CheckinOutcome, Recovery, recover_item, record_checkin};
pub use export::{ExportReport, VerifyReport, export, verify_export};
pub use layout::{
    HISTORY_DIR, HISTORY_TOML, ITEM_KINDS, ITEM_TOML, ItemHead, ItemKind, ItemLink, ItemToml,
    LAYOUT, ReleaseRecord, REVISIONS_DIR, SCHEMA, ToolingRef, VaultMeta, VAULT_TOML, VLT_DIR,
    WRITER_LOCK,
};
pub use lock::WriterLock;
pub use reindex::{ReindexReport, reindex_diff};
pub use scan::{
    IndexDiff, ItemMoveEvent, ScannedItem, ScanIssue, ScanIssueKind, VaultIndex, diff_indexes, scan,
};