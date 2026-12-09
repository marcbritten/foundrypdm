//! Open-file lock files, as a convention a connector may supply.
//!
//! Some programs leave a small file beside each document they have open (SolidCraft writes
//! `.~<file>.lock`; Office writes `~$<file>`). A connector that knows its program's convention
//! hands it to the watcher, which then reports "open" and "closed" for those documents.
//!
//! Such formats belong to the program and may change, so anything that is there but doesn't
//! read counts as open: the agent must never take a document for closed, and replace it,
//! because a format moved under it.

use std::path::{Path, PathBuf};

/// Who has a document open, as a lock file says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockInfo {
    pub user: String,
    /// The computer's name.
    pub host: String,
    /// The program and version that wrote it, as the lock says.
    pub app: String,
    /// Unix seconds.
    pub opened: u64,
    /// Unix seconds; the last time the program wrote the lock again.
    pub refreshed: u64,
    /// A lock not refreshed for this many seconds belongs to a program that is gone.
    pub stale_after: u64,
    /// The process that wrote it, when the lock says.
    pub pid: Option<u32>,
}

impl LockInfo {
    /// Stale at `now`: not refreshed for `stale_after`, or dated further ahead than that (a
    /// computer's clock far off).
    pub fn is_stale(&self, now: u64) -> bool {
        now.saturating_sub(self.refreshed) > self.stale_after || self.refreshed.saturating_sub(now) > self.stale_after
    }
}

/// What is at a document's lock path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LockState {
    /// No lock file.
    Absent,
    /// A lock that reads. Check [`LockInfo::is_stale`].
    Held(LockInfo),
    /// Something is there but doesn't read as a lock. Treat the document as open.
    Unreadable(String),
}

impl LockState {
    /// Whether the document should be treated as open somewhere at `now`.
    pub fn is_open(&self, now: u64) -> bool {
        match self {
            LockState::Absent => false,
            LockState::Held(lock) => !lock.is_stale(now),
            LockState::Unreadable(_) => true,
        }
    }
}

/// A program's lock-file convention.
pub trait LockConvention: Send + Sync {
    /// The lock file of the document at `document`.
    fn lock_for(&self, document: &Path) -> PathBuf;
    /// The document a lock file belongs to, if `lock_file` is one of this convention's.
    fn document_for(&self, lock_file: &Path) -> Option<PathBuf>;
    /// What is at a lock file's path.
    fn read(&self, lock_file: &Path) -> LockState;
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Now, as `2026-11-24T17:15:26Z` (the agent's log lines).
pub fn utc_now() -> String {
    let secs = now_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(refreshed: u64) -> LockInfo {
        LockInfo { user: "u".into(), host: "h".into(), app: "a".into(), opened: 0, refreshed, stale_after: 180, pid: None }
    }

    #[test]
    fn stale_both_ways() {
        let l = info(1060);
        assert!(!l.is_stale(1060 + 180));
        assert!(l.is_stale(1060 + 181));
        assert!(!l.is_stale(1060 - 180));
        assert!(l.is_stale(1060 - 181));
    }

    #[test]
    fn only_absent_and_stale_count_as_closed() {
        assert!(!LockState::Absent.is_open(1000));
        assert!(LockState::Held(info(1000)).is_open(1000));
        assert!(!LockState::Held(info(1000)).is_open(2000));
        assert!(LockState::Unreadable("new format".into()).is_open(1000));
    }
}
