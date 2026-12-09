//! SolidCraft's open-design lock files (SolidCraft `crates/io/src/design_lock.rs`, #5467), as an
//! `pdm_agent_core` lock convention.
//!
//! While the desktop app has a design open it keeps `.~<file name>.lock` beside it: a small JSON
//! object with the computer, the user, the app version, the process and when it was opened and
//! last refreshed (Unix seconds). The app rewrites it every 60 s and removes it on close, so one
//! not refreshed for 180 s belongs to an app that is gone.
//!
//! This is an internal SolidCraft format with no promise that it stays the same: unknown fields
//! are ignored, and a file that is there but doesn't read counts as open.

use pdm_agent_core::lock::{LockConvention, LockInfo, LockState};
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};

/// A lock not refreshed for this long is stale (SolidCraft: three missed 60 s refreshes).
pub const STALE_SECS: u64 = 180;
/// SolidCraft never reads more than this of a lock file; neither do we.
pub const MAX_LOCK_BYTES: u64 = 4096;

/// SolidCraft's lock, as its JSON holds it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Lock {
    pub host: String,
    pub user: String,
    /// The SolidCraft version that wrote it.
    pub app: String,
    pub pid: u32,
    pub opened: u64,
    pub refreshed: u64,
}

impl Lock {
    fn info(self) -> LockInfo {
        LockInfo {
            user: self.user,
            host: self.host,
            app: format!("SolidCraft {}", self.app),
            opened: self.opened,
            refreshed: self.refreshed,
            stale_after: STALE_SECS,
            pid: Some(self.pid),
        }
    }
}

/// SolidCraft's convention: `.~<file name>.lock` in the same folder.
#[derive(Clone, Copy, Debug, Default)]
pub struct SolidCraftLocks;

impl LockConvention for SolidCraftLocks {
    fn lock_for(&self, design: &Path) -> PathBuf {
        lock_path(design)
    }

    fn document_for(&self, lock_file: &Path) -> Option<PathBuf> {
        design_for_lock(lock_file)
    }

    fn read(&self, lock_file: &Path) -> LockState {
        read_lock_file(lock_file)
    }
}

/// The lock file of the design at `design`.
pub fn lock_path(design: &Path) -> PathBuf {
    let name = design.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "design".into());
    design.with_file_name(format!(".~{name}.lock"))
}

/// Whether a file name is a lock file's.
pub fn is_lock_file_name(name: &str) -> bool {
    name.len() > ".~.lock".len() && name.starts_with(".~") && name.ends_with(".lock")
}

/// The design a lock file belongs to.
pub fn design_for_lock(lock_file: &Path) -> Option<PathBuf> {
    let name = lock_file.file_name()?.to_str()?;
    if !is_lock_file_name(name) {
        return None;
    }
    Some(lock_file.with_file_name(&name[2..name.len() - ".lock".len()]))
}

/// The lock state beside the design at `design`.
pub fn read(design: &Path) -> LockState {
    read_lock_file(&lock_path(design))
}

/// The lock state of a lock file, by its own path. No more than [`MAX_LOCK_BYTES`] is read.
pub fn read_lock_file(file: &Path) -> LockState {
    let meta = match std::fs::symlink_metadata(file) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LockState::Absent,
        Err(e) => return LockState::Unreadable(e.to_string()),
    };
    if !meta.is_file() {
        return LockState::Unreadable("not a regular file".into());
    }
    if meta.len() > MAX_LOCK_BYTES {
        return LockState::Unreadable(format!("{} bytes, more than a lock holds", meta.len()));
    }
    let mut bytes = Vec::new();
    let read = std::fs::File::open(file).and_then(|f| f.take(MAX_LOCK_BYTES + 1).read_to_end(&mut bytes));
    match read {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => LockState::Absent,
        Err(e) => LockState::Unreadable(e.to_string()),
        Ok(_) if bytes.len() as u64 > MAX_LOCK_BYTES => LockState::Unreadable("grew past a lock's size".into()),
        Ok(_) => match serde_json::from_slice::<Lock>(&bytes) {
            Ok(lock) => LockState::Held(lock.info()),
            Err(e) => LockState::Unreadable(format!("doesn't read as a SolidCraft lock: {e}")),
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// What SolidCraft writes (`serde_json::to_vec_pretty` of its `Lock`).
    const SAMPLE: &str = r#"{
  "host": "SHOP-PC1",
  "user": "designer",
  "app": "0.45.0",
  "pid": 4242,
  "opened": 1000,
  "refreshed": 1060
}"#;

    #[test]
    fn names() {
        let d = Path::new("C:/work/Bracket.sc");
        assert_eq!(lock_path(d), Path::new("C:/work/.~Bracket.sc.lock"));
        assert_eq!(design_for_lock(&lock_path(d)).unwrap(), d);
        assert!(is_lock_file_name(".~Bracket.sc.lock"));
        assert!(!is_lock_file_name(".~.lock"));
        assert!(!is_lock_file_name("Bracket.sc"));
        // SolidCraft writes the lock itself through a temp file; that name is not a lock.
        assert!(!is_lock_file_name("..~Bracket.sc.lock.lock.4242.17.tmp"));
    }

    #[test]
    fn reads_solidcrafts_format_and_ignores_new_fields() {
        let dir = tempfile::tempdir().unwrap();
        let design = dir.path().join("Bracket.sc");
        std::fs::write(lock_path(&design), SAMPLE).unwrap();
        let LockState::Held(lock) = read(&design) else { unreachable!() };
        assert_eq!((lock.host.as_str(), lock.user.as_str(), lock.app.as_str()), ("SHOP-PC1", "designer", "SolidCraft 0.45.0"));
        assert_eq!((lock.refreshed, lock.stale_after), (1060, STALE_SECS));
        assert_eq!(lock.pid, Some(4242));

        let with_extra = SAMPLE.replace("\"pid\"", "\"read_only\": true,\n  \"pid\"");
        std::fs::write(lock_path(&design), with_extra).unwrap();
        assert!(matches!(read(&design), LockState::Held(_)));
    }

    #[test]
    fn missing_is_absent_and_anything_unreadable_counts_as_open() {
        let dir = tempfile::tempdir().unwrap();
        let design = dir.path().join("Bracket.sc");
        assert_eq!(read(&design), LockState::Absent);
        assert!(!read(&design).is_open(1060));

        std::fs::write(lock_path(&design), b"not json").unwrap();
        assert!(matches!(read(&design), LockState::Unreadable(_)));
        assert!(read(&design).is_open(1060));

        // A field renamed upstream: still "open", never "closed".
        std::fs::write(lock_path(&design), SAMPLE.replace("\"refreshed\"", "\"refreshed_at\"")).unwrap();
        assert!(read(&design).is_open(1060));

        let big = format!("{},\"pad\":\"{}\"}}", SAMPLE.trim_end_matches('}'), "x".repeat(5000));
        std::fs::write(lock_path(&design), big).unwrap();
        assert!(matches!(read(&design), LockState::Unreadable(_)));

        std::fs::remove_file(lock_path(&design)).unwrap();
        std::fs::create_dir(lock_path(&design)).unwrap();
        assert!(matches!(read(&design), LockState::Unreadable(_)));

        // A held lock is open until it goes stale.
        std::fs::remove_dir(lock_path(&design)).unwrap();
        std::fs::write(lock_path(&design), SAMPLE).unwrap();
        assert!(read(&design).is_open(1060));
        assert!(!read(&design).is_open(1060 + STALE_SECS + 1));
    }
}
