//! Recording a check-in and finishing one that was interrupted.
//!
//! A check-in writes, in this order ([`record_checkin`]):
//!
//! 1. the `.history` entry and its blob,
//! 2. the working file,
//! 3. the `item.toml` head.
//!
//! If the server stops between steps, [`recover_item`] finishes the check-in from `.history`:
//! the newest history entry is the truth. A check-in is either complete or absent; no half
//! version is visible. Every write goes through [`write_atomic`], so a reader never sees a half
//! file. See `docs/vault-folder-tree.md` §5.
use std::path::Path;

use chrono::Utc;

use crate::layout::*;

/// What [`record_checkin`] produced.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckinOutcome {
    /// The history entry the check-in recorded.
    pub entry: HistoryEntry,
    /// The name of the history blob in `.history/`.
    pub blob_file: String,
}

/// Record `data` as the next checked-in version of the item at `item_dir`.
///
/// The item must have a working file name (`file` in `item.toml`). Identical content is refused,
/// matching the server's `checkin_same_bytes` behaviour.
pub async fn record_checkin(
    item_dir: &Path,
    data: &[u8],
    author: Option<&str>,
    message: &str,
) -> Result<CheckinOutcome, pdm_core::PdmError> {
    let item_path = item_dir.join(ITEM_TOML);
    let mut item: ItemToml = read_toml_file(&item_path).await?;
    if item.file.is_empty() {
        return Err(pdm_core::PdmError::Validation(format!(
            "{}: the item has no working file name; set `file` in {} first",
            item_dir.display(),
            item_path.display()
        )));
    }

    let mut history = read_history(item_dir).await?;
    let sha = sha256_hex(data);
    if item.head.as_ref().is_some_and(|head| head.sha256 == sha) {
        return Err(pdm_core::PdmError::Validation(
            "this content is already the head version".into(),
        ));
    }
    let seq = history.next_seq();
    let version = item.head.as_ref().map_or(1, |head| head.version + 1);

    // 1. The history entry and its blob.
    let entry = HistoryEntry {
        seq,
        version,
        sha256: sha.clone(),
        file: item.file.clone(),
        author: author.map(str::to_string),
        committed_at: Utc::now(),
        message: message.to_string(),
        base_seq: item.head.as_ref().map(|head| head.seq),
    };
    let blob_file = history_blob_name(seq, &sha, &item.file);
    let history_dir = item_dir.join(HISTORY_DIR);
    write_atomic(&history_dir.join(&blob_file), data).await?;
    // A blob of the same seq from an interrupted check-in is an orphan: this check-in's blob
    // and the log below are the truth, so clean the orphan away (best effort).
    let prefix = format!("{seq:04}-");
    let (siblings, _) = child_names(&history_dir).await;
    for name in siblings {
        if name.starts_with(&prefix) && name != blob_file {
            let _ = tokio::fs::remove_file(history_dir.join(&name)).await;
        }
    }
    history.entries.push(entry.clone());
    write_toml_file(&history_dir.join(HISTORY_TOML), &history).await?;

    // 2. The working file.
    write_atomic(&item_dir.join(&item.file), data).await?;

    // 3. The head.
    item.head = Some(ItemHead {
        seq,
        version,
        sha256: sha.clone(),
    });
    write_toml_file(&item_path, &item).await?;

    Ok(CheckinOutcome { entry, blob_file })
}

/// What [`recover_item`] fixed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recovery {
    /// The seq of the check-in it finished.
    pub seq: i32,
    /// What it rewrote: the working file, the head, or both.
    pub fixed: Vec<&'static str>,
}

/// Finish a check-in that was interrupted between the history entry and the head. The newest
/// `.history` entry is the truth: rewrite the working file from its blob when it is missing or
/// different, then bring the head up to it. Idempotent, and safe to run for every item at
/// startup. Returns `None` when nothing was interrupted.
///
/// An external edit is *not* recovered: when the head is already the newest history entry, the
/// working file is left alone (the scan flags it as [`ScanIssueKind::ExternalEdit`], and the
/// editor decides). Recovery only finishes check-ins the server itself started.
///
/// [`ScanIssueKind::ExternalEdit`]: crate::scan::ScanIssueKind::ExternalEdit
pub async fn recover_item(item_dir: &Path) -> Result<Option<Recovery>, pdm_core::PdmError> {
    let item_path = item_dir.join(ITEM_TOML);
    let mut item: ItemToml = read_toml_file(&item_path).await?;
    let history = read_history(item_dir).await?;
    let Some(latest) = history.latest().cloned() else {
        return Ok(None);
    };
    let complete = match &item.head {
        Some(head) => head.seq == latest.seq && head.sha256 == latest.sha256,
        None => false,
    };
    if complete {
        return Ok(None);
    }

    // The history blob of the latest entry: its name is deterministic from the entry (seq,
    // SHA, file), so an exact lookup can never pick a stale blob of an interrupted check-in.
    let history_dir = item_dir.join(HISTORY_DIR);
    let blob_name = history_blob_name(latest.seq, &latest.sha256, &latest.file);
    let blob_path = history_dir.join(&blob_name);
    if !tokio::fs::try_exists(&blob_path).await.unwrap_or(false) {
        return Err(pdm_core::PdmError::Validation(format!(
            "{}: the history entry seq {} has no blob {} in {}; the check-in cannot be finished",
            item_dir.display(),
            latest.seq,
            blob_name,
            history_dir.display()
        )));
    }
    let bytes = tokio::fs::read(&blob_path).await?;

    let mut fixed = Vec::new();
    let working = item_dir.join(&latest.file);
    let working_ok = sha256_file(&working).await.ok().as_deref() == Some(latest.sha256.as_str());
    if !working_ok {
        write_atomic(&working, &bytes).await?;
        fixed.push("working file");
    }
    item.head = Some(ItemHead {
        seq: latest.seq,
        version: latest.version,
        sha256: latest.sha256.clone(),
    });
    write_toml_file(&item_path, &item).await?;
    fixed.push("head");

    Ok(Some(Recovery { seq: latest.seq, fixed }))
}

/// The `.history/history.toml` of an item, or a fresh empty log when there is none.
async fn read_history(item_dir: &Path) -> Result<HistoryFile, pdm_core::PdmError> {
    let path = item_dir.join(HISTORY_DIR).join(HISTORY_TOML);
    if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
        return Ok(HistoryFile::fresh());
    }
    read_toml_file(&path).await
}

/// The file names of a directory, sorted.
async fn child_names(dir: &Path) -> (Vec<String>, Option<std::io::Error>) {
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_vault(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("pdm-vault-checkin-{}-{name}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An item directory ready for check-ins: `item.toml` with a file name, no head.
    async fn fresh_item(name: &str) -> std::path::PathBuf {
        let dir = temp_vault(name);
        let mut item = ItemToml::new(Uuid::new_v4(), ItemKind::Part, "100-0042");
        item.file = "Bracket.sc".into();
        std::fs::write(
            dir.join(ITEM_TOML),
            to_toml_string(&item).unwrap(),
        )
        .unwrap();
        dir
    }

    #[tokio::test]
    async fn a_checkin_writes_history_then_working_file_then_head() {
        let dir = fresh_item("full").await;
        let outcome = record_checkin(&dir, b"first bytes", Some("a@acme.com"), "first").await.unwrap();
        assert_eq!(outcome.entry.seq, 1);
        assert_eq!(outcome.entry.version, 1);
        assert!(outcome.blob_file.starts_with("0001-"));
        assert!(outcome.blob_file.ends_with(".sc"));

        // The history blob, the log, the working file and the head are all there.
        let blob = std::fs::read(dir.join(HISTORY_DIR).join(&outcome.blob_file)).unwrap();
        assert_eq!(blob, b"first bytes");
        let history: HistoryFile =
            toml::from_str(&std::fs::read_to_string(dir.join(HISTORY_DIR).join(HISTORY_TOML)).unwrap())
                .unwrap();
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].author.as_deref(), Some("a@acme.com"));
        assert_eq!(std::fs::read(dir.join("Bracket.sc")).unwrap(), b"first bytes");
        let item: ItemToml =
            toml::from_str(&std::fs::read_to_string(dir.join(ITEM_TOML)).unwrap()).unwrap();
        let head = item.head.unwrap();
        assert_eq!(head.seq, 1);
        assert_eq!(head.version, 1);
        assert_eq!(head.sha256, sha256_hex(b"first bytes"));

        // A second check-in appends and bumps the version.
        let second = record_checkin(&dir, b"second bytes", None, "second").await.unwrap();
        assert_eq!(second.entry.seq, 2);
        assert_eq!(second.entry.version, 2);
        assert_eq!(second.entry.base_seq, Some(1));
        let item: ItemToml =
            toml::from_str(&std::fs::read_to_string(dir.join(ITEM_TOML)).unwrap()).unwrap();
        assert_eq!(item.head.unwrap().seq, 2);
        assert_eq!(std::fs::read(dir.join("Bracket.sc")).unwrap(), b"second bytes");
        let history: HistoryFile =
            toml::from_str(&std::fs::read_to_string(dir.join(HISTORY_DIR).join(HISTORY_TOML)).unwrap())
                .unwrap();
        assert_eq!(history.entries.len(), 2);
        // Both versions are readable from history, with their bytes.
        assert_eq!(
            std::fs::read(
                dir.join(HISTORY_DIR)
                    .join(history_blob_name(1, &sha256_hex(b"first bytes"), "Bracket.sc"))
            )
            .unwrap(),
            b"first bytes"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn identical_content_is_refused() {
        let dir = fresh_item("same").await;
        record_checkin(&dir, b"same bytes", None, "first").await.unwrap();
        let again = record_checkin(&dir, b"same bytes", None, "again").await;
        assert!(again.is_err(), "identical content must be refused");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn an_item_without_a_file_name_is_refused() {
        let dir = temp_vault("nofile");
        let item = ItemToml::new(Uuid::new_v4(), ItemKind::Part, "100-0042");
        std::fs::write(dir.join(ITEM_TOML), to_toml_string(&item).unwrap()).unwrap();
        let result = record_checkin(&dir, b"bytes", None, "m").await;
        assert!(result.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Interrupted after step 1 (history written), before the working file: recovery rewrites
    /// both.
    #[tokio::test]
    async fn recovery_finishes_a_check_in_interrupted_before_the_working_file() {
        let dir = fresh_item("interrupted-early").await;
        // Step 1 only: history entry + blob, no working file, no head.
        let entry = HistoryEntry {
            seq: 1,
            version: 1,
            sha256: sha256_hex(b"v1 bytes"),
            file: "Bracket.sc".into(),
            author: None,
            committed_at: Utc::now(),
            message: "first".into(),
            base_seq: None,
        };
        std::fs::create_dir_all(dir.join(HISTORY_DIR)).unwrap();
        std::fs::write(
            dir.join(HISTORY_DIR).join(history_blob_name(1, &entry.sha256, "Bracket.sc")),
            b"v1 bytes",
        )
        .unwrap();
        std::fs::write(
            dir.join(HISTORY_DIR).join(HISTORY_TOML),
            to_toml_string(&HistoryFile {
                schema: SCHEMA,
                entries: vec![entry],
            })
            .unwrap(),
        )
        .unwrap();

        let recovery = recover_item(&dir).await.unwrap();
        let recovery = recovery.expect("an interrupted check-in must be recovered");
        assert_eq!(recovery.seq, 1);
        assert_eq!(recovery.fixed, vec!["working file", "head"]);
        assert_eq!(std::fs::read(dir.join("Bracket.sc")).unwrap(), b"v1 bytes");
        let item: ItemToml =
            toml::from_str(&std::fs::read_to_string(dir.join(ITEM_TOML)).unwrap()).unwrap();
        assert_eq!(item.head.unwrap().seq, 1);

        // Idempotent: a second pass changes nothing.
        assert!(recover_item(&dir).await.unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Interrupted after step 2 (working file written), before the head: recovery only brings
    /// the head up.
    #[tokio::test]
    async fn recovery_finishes_a_check_in_interrupted_before_the_head() {
        let dir = fresh_item("interrupted-late").await;
        let entry = HistoryEntry {
            seq: 4,
            version: 2,
            sha256: sha256_hex(b"v4 bytes"),
            file: "Bracket.sc".into(),
            author: None,
            committed_at: Utc::now(),
            message: "fourth".into(),
            base_seq: Some(3),
        };
        std::fs::create_dir_all(dir.join(HISTORY_DIR)).unwrap();
        std::fs::write(
            dir.join(HISTORY_DIR).join(history_blob_name(4, &entry.sha256, "Bracket.sc")),
            b"v4 bytes",
        )
        .unwrap();
        std::fs::write(
            dir.join(HISTORY_DIR).join(HISTORY_TOML),
            to_toml_string(&HistoryFile {
                schema: SCHEMA,
                entries: vec![entry],
            })
            .unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("Bracket.sc"), b"v4 bytes").unwrap();

        let recovery = recover_item(&dir).await.unwrap().expect("recovered");
        assert_eq!(recovery.fixed, vec!["head"]);
        let item: ItemToml =
            toml::from_str(&std::fs::read_to_string(dir.join(ITEM_TOML)).unwrap()).unwrap();
        let head = item.head.unwrap();
        assert_eq!((head.seq, head.version), (4, 2));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A missing history blob makes recovery fail loudly rather than guess.
    #[tokio::test]
    async fn recovery_fails_when_the_history_blob_is_gone() {
        let dir = fresh_item("noblob").await;
        let entry = HistoryEntry {
            seq: 1,
            version: 1,
            sha256: sha256_hex(b"v1"),
            file: "Bracket.sc".into(),
            author: None,
            committed_at: Utc::now(),
            message: String::new(),
            base_seq: None,
        };
        std::fs::create_dir_all(dir.join(HISTORY_DIR)).unwrap();
        std::fs::write(
            dir.join(HISTORY_DIR).join(HISTORY_TOML),
            to_toml_string(&HistoryFile {
                schema: SCHEMA,
                entries: vec![entry],
            })
            .unwrap(),
        )
        .unwrap();
        let result = recover_item(&dir).await;
        assert!(result.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Interrupted after the blob write but before the history log: the log is the truth, so
    /// there is nothing to recover, and the next check-in reuses the seq and overwrites the
    /// orphan blob. A check-in is either complete or absent.
    #[tokio::test]
    async fn an_orphan_history_blob_is_harmless() {
        let dir = fresh_item("orphan").await;
        // The blob of seq 1 exists, but history.toml was never written.
        std::fs::create_dir_all(dir.join(HISTORY_DIR)).unwrap();
        std::fs::write(
            dir.join(HISTORY_DIR).join(history_blob_name(1, &sha256_hex(b"lost bytes"), "Bracket.sc")),
            b"lost bytes",
        )
        .unwrap();

        // Nothing to recover: no history entry means no interrupted check-in.
        assert!(recover_item(&dir).await.unwrap().is_none());
        // The next check-in takes seq 1 again and overwrites the orphan.
        let outcome = record_checkin(&dir, b"real bytes", None, "first").await.unwrap();
        assert_eq!(outcome.entry.seq, 1);
        assert_eq!(
            std::fs::read(dir.join(HISTORY_DIR).join(&outcome.blob_file)).unwrap(),
            b"real bytes"
        );
        let mut entries = tokio::fs::read_dir(dir.join(HISTORY_DIR)).await.unwrap();
        let mut blobs = 0;
        while let Some(e) = entries.next_entry().await.unwrap() {
            if e.file_name().to_string_lossy().ends_with(".sc") {
                blobs += 1;
            }
        }
        assert_eq!(blobs, 1, "the orphan was overwritten, not left beside the real blob");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An external edit with an up-to-date head is left alone: recovery does not silently
    /// overwrite what a human changed.
    #[tokio::test]
    async fn recovery_does_not_touch_an_external_edit() {
        let dir = fresh_item("external").await;
        record_checkin(&dir, b"checked in", None, "first").await.unwrap();
        std::fs::write(dir.join("Bracket.sc"), b"hand edited").unwrap();
        assert!(recover_item(&dir).await.unwrap().is_none());
        assert_eq!(std::fs::read(dir.join("Bracket.sc")).unwrap(), b"hand edited");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}