//! Making a read-only SolidCraft tab writable after a check-out.
//!
//! SolidCraft 0.70.0 and later open a design read-only when its file is read-only on disk. The agent
//! keeps each checked-in file read-only, so after a check-out the file is writable but the open tab
//! stays read-only, and Save is refused. This module closes that tab and opens the file again, but
//! only when the tab is the active one, has no unsaved changes and has a `document_id` to close.
//! It never activates, closes or opens another tab, and it never discards changes.

use crate::channel::{self, Connection};
use crate::panel::same_path;
use pdm_agent_core::connector::Reopen;
use serde_json::json;
use std::path::Path;

/// Whether SolidCraft's path `shown` names `file`. The text decides first. Else both paths are
/// resolved on disk, because SolidCraft keeps the path that a design was opened by, also through a
/// symbolic link or a junction.
fn same_file(shown: &str, file: &Path, ignore_case: bool) -> bool {
    if same_path(shown, &file.to_string_lossy(), ignore_case) {
        return true;
    }
    match (std::fs::canonicalize(shown), std::fs::canonicalize(file)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Make the open copy of `file` writable, if SolidCraft has it open read-only. `ignore_case` is for
/// a file system that ignores case. `lock_open` tells whether a design has a lock file, which SolidCraft
/// keeps only for a writable tab. A channel error goes back as `Err`.
pub fn reopen_writable(
    conn: &mut Connection,
    file: &Path,
    ignore_case: bool,
    lock_open: &dyn Fn(&Path) -> bool,
) -> channel::Result<Reopen> {
    let info = conn.execute("doc.info", json!({}))?;
    if info["path"].as_str().is_some_and(|p| same_file(p, file, ignore_case)) {
        if info["read_only"] != true {
            return Ok(Reopen::Nothing);
        }
        match info["unsaved"].as_bool() {
            Some(true) => return Ok(Reopen::Unsaved),
            Some(false) => {}
            None => return Ok(Reopen::CannotTell("this SolidCraft does not say whether the design has unsaved changes".into())),
        }
        let Some(document_id) = info["document_id"].as_str() else {
            return Ok(Reopen::CannotTell("this SolidCraft gives no document_id, so the agent does not close the design".into()));
        };
        if let Err(e) = conn.execute("document.close", json!({"document_id": document_id})) {
            return Ok(Reopen::CannotTell(format!("SolidCraft did not close the design: {e}")));
        }
        let wait_before = conn.reply_wait();
        conn.set_reply_wait(channel::REPLY_WAIT);
        let opened = conn.open(file, false);
        conn.set_reply_wait(wait_before);
        if let Err(e) = opened {
            return Ok(Reopen::Closed(e.to_string()));
        }
        return match conn.execute("doc.info", json!({})) {
            Ok(after) => {
                let same = after["path"].as_str().is_some_and(|p| same_file(p, file, ignore_case));
                if !same {
                    Ok(Reopen::CannotTell("SolidCraft has another design active after the open".into()))
                } else if after["read_only"] == true {
                    Ok(Reopen::CannotTell("SolidCraft opened the design read-only again".into()))
                } else {
                    Ok(Reopen::Reopened)
                }
            }
            Err(e) => Ok(Reopen::CannotTell(format!("the check after the open failed: {e}"))),
        };
    }
    // Another design is active, or the active one has no path. Only the tab list is read.
    let list = conn.execute("document.list", json!({}))?;
    let found = list["documents"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|d| d["path"].as_str().is_some_and(|p| same_file(p, file, ignore_case)));
    if !found {
        return Ok(Reopen::NotOpen);
    }
    if lock_open(file) {
        // SolidCraft keeps a lock file only for a writable tab, so this tab is writable.
        return Ok(Reopen::Nothing);
    }
    Ok(Reopen::Background)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::same_file;

    #[cfg(unix)]
    #[test]
    fn a_path_through_a_symbolic_link_names_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("PDM");
        std::fs::create_dir_all(real.join("Job")).unwrap();
        std::fs::write(real.join("Job/box.sc"), b"x").unwrap();
        std::fs::write(real.join("Job/other.sc"), b"x").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        let shown = dir.path().join("link/Job/box.sc");
        assert!(same_file(&shown.to_string_lossy(), &real.join("Job/box.sc"), false));
        assert!(!same_file(&shown.to_string_lossy(), &real.join("Job/other.sc"), false));
        assert!(!same_file("/no/such/box.sc", &real.join("Job/box.sc"), false));
    }
}
