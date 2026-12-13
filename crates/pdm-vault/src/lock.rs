//! The single-writer lock: the one server that writes a vault holds an OS lock on
//! `.foundrypdm/writer.lock`; a second server refuses to open the vault for writing.
//!
//! The lock is an advisory OS lock (`flock` on Unix, `LockFileEx` on Windows, via `fs2`) held
//! for the lifetime of the [`WriterLock`]. A holder note (pid, nonce, time) is written beside
//! it for humans; the note is informational, the lock is the rule. Readers need no lock.
//!
//! Issue #81 checks that the storage supports this before production writes: `flock` does not
//! behave the same on every SMB mount. The pilot implements and tests the mechanism on local
//! disks.
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::Utc;
use uuid::Uuid;

use crate::layout::{VLT_DIR, WRITER_LOCK};

/// The held writer lock of one vault. Dropping it closes the file and releases the lock.
pub struct WriterLock {
    /// Held, never read: closing it releases the OS lock.
    #[allow(dead_code)]
    file: std::fs::File,
    path: PathBuf,
}

impl WriterLock {
    /// Take the writer lock of the vault at `vault_dir`, or refuse with a conflict because
    /// another process holds it. Creates `.foundrypdm/` when missing.
    ///
    /// The open, the lock and the holder note are small blocking operations done once when the
    /// vault opens; they are not part of any request path.
    pub fn acquire(vault_dir: &Path) -> Result<Self, pdm_core::PdmError> {
        let dir = vault_dir.join(VLT_DIR);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(WRITER_LOCK);
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        use fs2::FileExt;
        match file.try_lock_exclusive() {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(pdm_core::PdmError::Conflict(format!(
                    "another FoundryPDM process holds the writer lock of {}",
                    vault_dir.display()
                )))
            }
            Err(e) => {
                return Err(pdm_core::PdmError::Validation(format!(
                    "cannot lock {}: {e}",
                    path.display()
                )))
            }
        }
        // The holder note is best effort: it helps a human see who writes, the lock is the rule.
        let note = format!(
            "pid {} vault-write {} {}\n",
            std::process::id(),
            Uuid::new_v4(),
            Utc::now().to_rfc3339()
        );
        let _ = file.set_len(0);
        let _ = file.write_all(note.as_bytes());
        let _ = file.sync_all();
        Ok(Self { file, path })
    }

    /// The path of the lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn temp_vault(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pdm-vault-lock-{}-{name}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn one_writer_at_a_time() {
        let vault = temp_vault("one");
        let first = WriterLock::acquire(&vault);
        assert!(first.is_ok(), "the first writer must get the lock");
        let second = WriterLock::acquire(&vault);
        assert!(second.is_err(), "a second writer must be refused");
        drop(first);
        // The lock is released when the holder drops it.
        let third = WriterLock::acquire(&vault);
        assert!(third.is_ok(), "after the holder drops, the next writer gets the lock");
        std::fs::remove_dir_all(&vault).unwrap();
    }

    #[test]
    fn the_holder_note_names_a_process() {
        let vault = temp_vault("note");
        let lock = WriterLock::acquire(&vault).unwrap();
        let note = std::fs::read_to_string(lock.path()).unwrap();
        assert!(note.contains("pid "), "the note names the pid: {note}");
        assert!(note.contains("vault-write"), "the note carries a nonce: {note}");
        drop(lock);
        std::fs::remove_dir_all(&vault).unwrap();
    }
}