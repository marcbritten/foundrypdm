//! The folder-backed vault file formats: `vault.toml`, `item.toml`, `.history/history.toml`
//! and `revisions/<label>/release.toml`, plus the name rules and the atomic write every write
//! goes through.
//!
//! Every file here is plain TOML (or plain bytes), readable with ordinary tools without
//! FoundryPDM. See `docs/vault-folder-tree.md` §2–§4.
use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde::de::DeserializeOwned;
use uuid::Uuid;

/// The schema version every file in this crate writes, and the only one readers accept.
pub const SCHEMA: u32 = 1;
/// The layout version of the tree rules (what may contain what).
pub const LAYOUT: u32 = 1;

/// The vault metadata directory at the root.
pub const VLT_DIR: &str = ".foundrypdm";
/// `vault.toml`: vault id, layout version, org id.
pub const VAULT_TOML: &str = "vault.toml";
/// `writer.lock`: held by the one server that writes (see [`crate::lock`]).
pub const WRITER_LOCK: &str = "writer.lock";
/// `item.toml`: the identity file. A directory that holds one is an item.
pub const ITEM_TOML: &str = "item.toml";
/// `.history/`: one entry per check-in, plus the bytes of each check-in.
pub const HISTORY_DIR: &str = ".history";
/// `.history/history.toml`: the check-in log of one item.
pub const HISTORY_TOML: &str = "history.toml";
/// `revisions/`: one directory per released label, holding `release.toml` and the frozen bytes.
pub const REVISIONS_DIR: &str = "revisions";
/// `files/`: documents that belong to the part (issue #83; layout only in the pilot).
pub const FILES_DIR: &str = "files";
/// `outputs/`: generated files with a provenance record (issue #86; layout only in the pilot).
pub const OUTPUTS_DIR: &str = "outputs";
/// `release.toml`: the record inside a `revisions/<label>/` directory.
pub const RELEASE_TOML: &str = "release.toml";

/// The item kinds the format knows.
pub const ITEM_KINDS: [&str; 5] = ["part", "assembly", "drawing", "document", "output-set"];

/// `vault.toml`: what this directory is.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultMeta {
    /// Always [`SCHEMA`]; a reader refuses what it does not know.
    pub schema: u32,
    /// Stable id of this vault, generated once and kept on every later write.
    pub vault_id: Uuid,
    /// Layout version of the tree rules (see [`LAYOUT`]).
    pub layout: u32,
    /// The org this vault serves, when it serves one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<Uuid>,
}

impl VaultMeta {
    /// A fresh metadata for a vault of `org_id` (or none), with a new vault id.
    pub fn fresh(org_id: Option<Uuid>) -> Self {
        Self {
            schema: SCHEMA,
            vault_id: Uuid::new_v4(),
            layout: LAYOUT,
            org_id,
        }
    }
}

/// What an item is. Exported items are all [`ItemKind::Part`]: the database has no item-kind
/// concept yet. A shared document and an output made from many items are items too, so each
/// gets an id, a history and a where-used list.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ItemKind {
    Part,
    Assembly,
    Drawing,
    Document,
    OutputSet,
}

impl ItemKind {
    /// The kind string, for reports.
    pub fn as_str(&self) -> &'static str {
        match self {
            ItemKind::Part => "part",
            ItemKind::Assembly => "assembly",
            ItemKind::Drawing => "drawing",
            ItemKind::Document => "document",
            ItemKind::OutputSet => "output-set",
        }
    }
}

/// The newest checked-in version of an item, as recorded in `item.toml`. `seq` is the per-item
/// check-in counter (matching `file_versions.seq`), `version` the major version. `seq` is what
/// lets recovery finish an interrupted check-in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ItemHead {
    pub seq: i32,
    pub version: i32,
    /// Full SHA-256 (hex) of the working file.
    pub sha256: String,
}

/// One tooling reference of an item. Richer tooling data belongs in `properties` until a schema
/// version says otherwise.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolingRef {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantity: Option<i64>,
}

/// An id → id reference. Links point at ids, never paths, so they survive moves.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ItemLink {
    pub item: Uuid,
}

/// `item.toml`: the identity and current state of one item (schema [`SCHEMA`]).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ItemToml {
    /// Always [`SCHEMA`]; a reader refuses what it does not know.
    pub schema: u32,
    /// The identity. Survives every move and rename.
    pub id: Uuid,
    pub kind: ItemKind,
    pub part_number: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The working file, in this folder. Empty while the item has no working file.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    /// The newest checked-in version; absent while the item has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<ItemHead>,
    /// Free properties: string, number, bool, table or array. The database's typed properties
    /// map onto this (see [`crate::export`]); computed properties are not stored here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, toml::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tooling: Vec<ToolingRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<ItemLink>,
}

impl ItemToml {
    /// A fresh `item.toml` for a known id, part number and kind.
    pub fn new(id: Uuid, kind: ItemKind, part_number: &str) -> Self {
        Self {
            schema: SCHEMA,
            id,
            kind,
            part_number: part_number.to_string(),
            description: String::new(),
            file: String::new(),
            head: None,
            properties: BTreeMap::new(),
            tooling: Vec::new(),
            links: Vec::new(),
        }
    }
}

/// One check-in, as recorded in `.history/history.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    /// The per-item check-in counter; entries are unique and increasing by this.
    pub seq: i32,
    /// The major version this check-in produced.
    pub version: i32,
    /// Full SHA-256 (hex) of the checked-in bytes.
    pub sha256: String,
    /// The file name at check-in time.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub committed_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// The seq this check-in was based on, when the writer knew it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_seq: Option<i32>,
}

/// `.history/history.toml`: the check-in log of one item.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct HistoryFile {
    pub schema: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<HistoryEntry>,
}

impl HistoryFile {
    pub fn fresh() -> Self {
        Self {
            schema: SCHEMA,
            entries: Vec::new(),
        }
    }

    /// The entry with the highest seq, if any.
    pub fn latest(&self) -> Option<&HistoryEntry> {
        self.entries.iter().max_by_key(|e| e.seq)
    }

    /// The seq the next check-in gets.
    pub fn next_seq(&self) -> i32 {
        self.entries.iter().map(|e| e.seq).max().map_or(1, |m| m + 1)
    }
}

/// `revisions/<label>/release.toml`: a release pins a version; later check-ins never touch it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReleaseRecord {
    pub schema: u32,
    /// The label, such as `A` or `P1`.
    pub label: String,
    /// `production` or `preliminary` (matching the database's revision kinds).
    #[serde(default = "default_release_kind")]
    pub kind: String,
    /// The seq of the pinned version.
    pub seq: i32,
    /// The major version of the pinned version.
    pub version: i32,
    /// Full SHA-256 (hex) of the frozen bytes.
    pub sha256: String,
    /// The file name of the frozen bytes inside the release directory.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_by: Option<String>,
    pub released_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

fn default_release_kind() -> String {
    "production".to_string()
}

// ── Name rules ────────────────────────────────────────────────────────────

/// The first pair of `names` that differ only by case, or `None` when all are distinct. Two
/// names in one folder that differ only by case are refused: Windows and macOS stores, and SMB
/// mounts, are case-insensitive. The character rules themselves are [`pdm_core::name_problem`],
/// the one rule set for every client.
pub fn case_duplicate_pair(names: &[String]) -> Option<(String, String)> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for name in names {
        let key = name.to_lowercase();
        if let Some(previous) = seen.insert(key.clone(), name.clone()) {
            return Some((previous, name.clone()));
        }
    }
    None
}

// ── Hashing and atomic writes ─────────────────────────────────────────────

/// The SHA-256 of `bytes`, hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// The SHA-256 of a file on disk, hex, read in bounded chunks.
pub async fn sha256_file(path: &Path) -> Result<String, pdm_core::PdmError> {
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncReadExt, BufReader};
    let file = tokio::fs::File::open(path).await?;
    let mut reader = BufReader::new(file);
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Write `bytes` to `path` so a reader sees either the old or the new file, never a half file:
/// a temporary file in the same directory, fsync, rename over the target, then fsync the
/// parent directory.
pub async fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), pdm_core::PdmError> {
    let dir = path
        .parent()
        .ok_or_else(|| pdm_core::PdmError::Validation(format!("{} has no parent", path.display())))?;
    tokio::fs::create_dir_all(dir).await?;
    let tmp = dir.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into()),
        Uuid::new_v4()
    ));
    {
        use tokio::io::AsyncWriteExt;
        let mut file = tokio::fs::File::create(&tmp).await?;
        file.write_all(bytes).await?;
        file.sync_all().await?;
    }
    tokio::fs::rename(&tmp, path).await?;
    // Best effort: some platforms refuse to open a directory for syncing.
    if let Ok(dir_file) = tokio::fs::File::open(dir).await {
        let _ = dir_file.sync_all().await;
    }
    Ok(())
}

// ── TOML helpers ──────────────────────────────────────────────────────────

/// Parse TOML, naming what was being read when it fails.
pub fn parse_toml<T: DeserializeOwned>(text: &str, what: &str) -> Result<T, pdm_core::PdmError> {
    toml::from_str(text).map_err(|e| {
        pdm_core::PdmError::Validation(format!("{what} is not valid TOML: {e}"))
    })
}

/// Serialize to TOML.
pub fn to_toml_string<T: Serialize>(value: &T) -> Result<String, pdm_core::PdmError> {
    toml::to_string(value)
        .map_err(|e| pdm_core::PdmError::Validation(format!("cannot serialize to TOML: {e}")))
}

/// Read and parse a TOML file.
pub async fn read_toml_file<T: DeserializeOwned>(path: &Path) -> Result<T, pdm_core::PdmError> {
    let text = tokio::fs::read_to_string(path).await?;
    let what = path.display().to_string();
    parse_toml(&text, &what)
}

/// Serialize and write a TOML file atomically.
pub async fn write_toml_file<T: Serialize>(path: &Path, value: &T) -> Result<(), pdm_core::PdmError> {
    let text = to_toml_string(value)?;
    write_atomic(path, text.as_bytes()).await
}

// ── History blob naming ───────────────────────────────────────────────────

/// The file extension of `file` (".sc" for "Bracket.sc", "" when there is none), dot included.
pub fn file_ext(file: &str) -> String {
    match Path::new(file).extension() {
        Some(ext) => format!(".{}", ext.to_string_lossy()),
        None => String::new(),
    }
}

/// The name of a history blob: `<seq:04>-<sha8><ext>`, for example `0007-3f2a9c1e.sc`.
pub fn history_blob_name(seq: i32, sha256: &str, file: &str) -> String {
    let short = &sha256[..8.min(sha256.len())];
    format!("{seq:04}-{short}{}", file_ext(file))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn name_rules_come_from_pdm_core() {
        // The vault uses the one rule set for every client.
        assert!(pdm_core::name_problem("Bracket").is_none());
        assert!(pdm_core::name_problem("100-0042_v2 (left)").is_none());
        assert!(pdm_core::name_problem("").is_some());
        assert!(pdm_core::name_problem(".").is_some());
        assert!(pdm_core::name_problem("a/b").is_some());
        assert!(pdm_core::name_problem("a:b").is_some());
        assert!(pdm_core::name_problem("trailing.").is_some());
        assert!(pdm_core::name_problem("trailing ").is_some());
        assert!(pdm_core::name_problem("CON").is_some());
        assert!(pdm_core::name_problem("con.txt").is_some());
        assert!(pdm_core::name_problem("LPT9").is_some());
        assert!(pdm_core::name_problem("console").is_none());
    }

    #[test]
    fn case_duplicates_are_found() {
        assert_eq!(
            case_duplicate_pair(&["Bracket".to_string(), "bracket".to_string()]),
            Some(("Bracket".to_string(), "bracket".to_string()))
        );
        assert!(case_duplicate_pair(&["a".to_string(), "b".to_string()]).is_none());
    }

    #[test]
    fn history_blob_names_carry_seq_and_sha() {
        let sha = "3f2a9c1e9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a099887766554433a2b1";
        assert_eq!(history_blob_name(7, sha, "Bracket.sc"), "0007-3f2a9c1e.sc");
        assert_eq!(history_blob_name(12, "abcdef1234567890", "noext"), "0012-abcdef12");
    }

    #[test]
    fn item_toml_round_trips_through_plain_toml() {
        let id = Uuid::new_v4();
        let mut item = ItemToml::new(id, ItemKind::Part, "100-0042");
        item.description = "Bracket, left".into();
        item.file = "Bracket.sc".into();
        item.head = Some(ItemHead {
            seq: 7,
            version: 3,
            sha256: "3f2a9c1e".repeat(8),
        });
        item.properties
            .insert("material".into(), toml::Value::String("6061-T6".into()));
        item.tooling.push(ToolingRef {
            name: "1/4 in flat end mill".into(),
            kind: "cutter".into(),
            quantity: Some(2),
        });
        item.links.push(ItemLink { item: Uuid::new_v4() });

        let text = to_toml_string(&item).unwrap();
        // Readable without FoundryPDM: plain TOML, parsed by a standalone parser.
        let back: ItemToml = parse_toml(&text, "round trip").unwrap();
        assert_eq!(back, item);
        assert!(text.contains("schema = 1"));
        assert!(text.contains(&format!("id = \"{id}\"")));
        assert!(text.contains("kind = \"part\""));
    }

    #[tokio::test]
    async fn write_atomic_leaves_no_temp_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("pdm-vault-layout-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join("item.toml");
        write_atomic(&path, b"schema = 1\n").await?;
        write_atomic(&path, b"schema = 1\nid = \"x\"\n").await?;
        assert_eq!(tokio::fs::read_to_string(&path).await?, "schema = 1\nid = \"x\"\n");
        let mut leftovers = 0;
        let mut entries = tokio::fs::read_dir(&dir).await?;
        while let Some(e) = entries.next_entry().await? {
            if e.file_name().to_string_lossy().contains(".tmp-") {
                leftovers += 1;
            }
        }
        assert_eq!(leftovers, 0, "no temporary file may remain");
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[tokio::test]
    async fn sha256_file_matches_the_bytes() -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("pdm-vault-sha-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await?;
        let path = dir.join("blob.bin");
        let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        tokio::fs::write(&path, &bytes).await?;
        assert_eq!(sha256_file(&path).await?, sha256_hex(&bytes));
        tokio::fs::remove_dir_all(&dir).await?;
        Ok(())
    }

    #[test]
    fn history_file_picks_the_latest() {
        let mut history = HistoryFile::fresh();
        assert_eq!(history.next_seq(), 1);
        assert!(history.latest().is_none());
        let entry = |seq: i32| HistoryEntry {
            seq,
            version: seq,
            sha256: format!("sha{seq}"),
            file: String::new(),
            author: None,
            committed_at: Utc::now(),
            message: String::new(),
            base_seq: None,
        };
        history.entries.push(entry(2));
        history.entries.push(entry(5));
        history.entries.push(entry(3));
        assert_eq!(history.latest().unwrap().seq, 5);
        assert_eq!(history.next_seq(), 6);
    }
}