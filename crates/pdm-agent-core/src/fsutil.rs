//! File writes the agent makes: crash-safe replacement and the read-only attribute.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Name the file and the action in an I/O error. The kind of `e` stays, so callers that match on
/// the kind still work. The text reads `the agent could not {doing} {path}: {e}`, and it adds
/// advice for some kinds of error.
pub fn file_error(e: std::io::Error, doing: &str, path: &Path) -> std::io::Error {
    let text = format!("the agent could not {doing} {}: {e}{}", path.display(), advice(&e));
    std::io::Error::new(e.kind(), text)
}

/// The advice that ends a file error, by its kind. Empty when no advice applies.
fn advice(e: &std::io::Error) -> &'static str {
    #[cfg(windows)]
    {
        // ERROR_SHARING_VIOLATION (32) and ERROR_LOCK_VIOLATION (33).
        if matches!(e.raw_os_error(), Some(32 | 33)) {
            return ". Another program has it open. Close it there";
        }
    }
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => ". Make sure that this account has access to it and to its folder, and that no other program has it open",
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => ". Make room on that disk",
        std::io::ErrorKind::ReadOnlyFilesystem => ". That disk is read-only",
        std::io::ErrorKind::InvalidFilename => ". Its name or path is too long, or has a character that is not allowed",
        _ => "",
    }
}

/// Read the whole file. An error names the file.
pub fn read_file(path: &Path) -> std::io::Result<Vec<u8>> {
    std::fs::read(path).map_err(|e| file_error(e, "read", path))
}

/// Make the folder and its parents. An error names the folder.
pub fn make_folder(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path).map_err(|e| file_error(e, "make the folder", path))
}

/// Write `bytes` to a temp file beside `path`, flush it, and rename it over `path`. A crash at
/// any moment leaves the old file or the new one. The temp name starts with a dot and ends in
/// `.tmp`, so the folder watcher ignores it. On failure the temp file is removed.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = temp_beside(path);
    let result = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|e| file_error(e, "write", path))
}

/// Replace the file at `path` with `bytes` (making folders as needed), whether or not it is
/// read-only now, and leave it read-only or writable as asked. When the write fails, the old file
/// keeps its content and its read-only mark, and the error of the write is returned.
pub fn replace_file(path: &Path, bytes: &[u8], read_only_after: bool) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        make_folder(parent)?;
    }
    let was_read_only = path.exists() && is_read_only(path)?;
    if was_read_only {
        set_read_only(path, false)?;
    }
    if let Err(e) = write_atomic(path, bytes) {
        if was_read_only {
            let _ = set_read_only(path, true);
        }
        return Err(e);
    }
    set_read_only(path, read_only_after)
}

/// Replace the file at `path` with `bytes`, like [`replace_file`], and keep the file that is
/// there now at `keep_to`. The folders of `keep_to` are made first. Then the new bytes go to a
/// temp file beside `path` and are synced. Then the old file moves to `keep_to`. Then the temp
/// file is renamed onto `path`. If the move fails, the temp file is removed and `path` is
/// unchanged. If the last rename fails, the old file moves back (best effort) and the error is
/// returned. `keep_to` must not exist: the function returns `AlreadyExists` before it writes
/// anything.
pub fn replace_file_keeping_old(path: &Path, bytes: &[u8], read_only_after: bool, keep_to: &Path) -> std::io::Result<()> {
    if keep_to.try_exists().map_err(|e| file_error(e, "look for", keep_to))? {
        return Err(file_error(std::io::Error::from(std::io::ErrorKind::AlreadyExists), "keep the changed file at", keep_to));
    }
    if let Some(parent) = keep_to.parent() {
        make_folder(parent)?;
    }
    let tmp = temp_beside(path);
    let written = (|| {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(file_error(e, "write", path));
    }
    if let Err(e) = std::fs::rename(path, keep_to) {
        let _ = std::fs::remove_file(&tmp);
        return Err(file_error(e, "move", path));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::rename(keep_to, path);
        let _ = std::fs::remove_file(&tmp);
        return Err(file_error(e, "write", path));
    }
    set_read_only(path, read_only_after)
}

fn temp_beside(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    path.with_file_name(format!(".{name}.pdm-agent.{}.{nanos}.tmp", std::process::id()))
}

/// Set or clear the file's read-only attribute (Windows) or its write bits (elsewhere: the owner's
/// write bit when cleared, every write bit when set).
pub fn set_read_only(path: &Path, read_only: bool) -> std::io::Result<()> {
    let doing = if read_only { "set the read-only mark of" } else { "clear the read-only mark of" };
    let mut perms = std::fs::metadata(path).map_err(|e| file_error(e, doing, path))?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = perms.mode();
        perms.set_mode(if read_only { mode & !0o222 } else { mode | 0o200 });
    }
    #[cfg(not(unix))]
    {
        // On Windows this is the file's read-only attribute, nothing wider.
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(read_only);
    }
    std::fs::set_permissions(path, perms).map_err(|e| file_error(e, doing, path))
}

pub fn is_read_only(path: &Path) -> std::io::Result<bool> {
    let meta = std::fs::metadata(path).map_err(|e| file_error(e, "read the read-only mark of", path))?;
    Ok(meta.permissions().readonly())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn replace_works_over_a_read_only_file_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("sub").join("A.sc");
        replace_file(&f, b"one", true).unwrap();
        assert!(is_read_only(&f).unwrap());
        replace_file(&f, b"two", false).unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"two");
        assert!(!is_read_only(&f).unwrap());
        let names: Vec<String> = std::fs::read_dir(f.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert_eq!(names, vec!["A.sc"]);
    }

    #[test]
    fn replace_keeping_old_moves_the_old_file_aside() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("A.sc");
        let kept = dir.path().join("kept").join("2026").join("A.sc");
        std::fs::write(&f, b"old").unwrap();
        replace_file_keeping_old(&f, b"new", true, &kept).unwrap();
        assert_eq!(std::fs::read(&kept).unwrap(), b"old");
        assert_eq!(std::fs::read(&f).unwrap(), b"new");
        assert!(is_read_only(&f).unwrap());
    }

    #[test]
    fn replace_keeping_old_refuses_an_existing_keep_path_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("A.sc");
        let kept = dir.path().join("A.kept");
        std::fs::write(&f, b"old").unwrap();
        std::fs::write(&kept, b"earlier").unwrap();
        let err = replace_file_keeping_old(&f, b"new", true, &kept).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&f).unwrap(), b"old");
        assert_eq!(std::fs::read(&kept).unwrap(), b"earlier");
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
    }

    #[test]
    fn replace_keeping_old_fails_when_its_folders_cannot_be_made() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("A.sc");
        std::fs::write(&f, b"old").unwrap();
        std::fs::write(dir.path().join("blocker"), b"a file").unwrap();
        let kept = dir.path().join("blocker").join("A.sc");
        assert!(replace_file_keeping_old(&f, b"new", true, &kept).is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"old");
        let names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
    }

    #[test]
    fn a_failed_replace_leaves_a_read_only_file_read_only() {
        let dir = tempfile::tempdir().unwrap();
        // 250 bytes: the file name fits, but the name of its temp file is longer than 255 bytes.
        let f = dir.path().join(format!("{}.sc", "a".repeat(247)));
        std::fs::write(&f, b"old").unwrap();
        set_read_only(&f, true).unwrap();
        let err = replace_file(&f, b"new", false).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidFilename);
        assert!(err.to_string().contains("could not write"), "{err}");
        assert!(err.to_string().contains(&f.display().to_string()), "{err}");
        assert!(is_read_only(&f).unwrap());
        assert_eq!(std::fs::read(&f).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let err = replace_file(&f, b"new", true).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidFilename);
        assert!(is_read_only(&f).unwrap());
        assert_eq!(std::fs::read(&f).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_replace_leaves_a_writable_file_writable() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join(format!("{}.sc", "a".repeat(247)));
        std::fs::write(&f, b"old").unwrap();
        let err = replace_file(&f, b"new", true).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidFilename);
        assert!(err.to_string().contains("could not write"), "{err}");
        assert!(!is_read_only(&f).unwrap());
        assert_eq!(std::fs::read(&f).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn file_error_keeps_the_kind_and_names_the_file_and_the_action() {
        let p = Path::new("/work/Items/A.sc");
        let e = file_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied), "write", p);
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        let text = e.to_string();
        assert!(text.starts_with(&format!("the agent could not write {}: ", p.display())), "{text}");
        assert!(text.contains("no other program has it open"), "{text}");
        assert!(!text.ends_with('.'), "{text}");
    }

    #[test]
    fn file_error_gives_advice_for_disk_and_name_kinds() {
        let p = Path::new("/work/A.sc");
        let full = file_error(std::io::Error::from(std::io::ErrorKind::StorageFull), "write", p);
        assert_eq!(full.kind(), std::io::ErrorKind::StorageFull);
        assert!(full.to_string().ends_with(". Make room on that disk"), "{full}");
        let name = file_error(std::io::Error::from(std::io::ErrorKind::InvalidFilename), "write", p);
        assert!(name.to_string().contains("Its name or path is too long"), "{name}");
        assert!(!name.to_string().ends_with('.'), "{name}");
    }

    #[test]
    fn file_error_adds_no_advice_for_another_kind() {
        let p = Path::new("/work/A.sc");
        let e = file_error(std::io::Error::from(std::io::ErrorKind::NotFound), "read", p);
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        assert!(e.to_string().starts_with(&format!("the agent could not read {}: ", p.display())), "{e}");
        assert!(!e.to_string().contains(". "), "{e}");
    }

    #[test]
    fn write_atomic_names_the_target_and_not_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join(format!("{}.sc", "a".repeat(247)));
        let err = write_atomic(&f, b"new").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidFilename);
        let text = err.to_string();
        assert!(text.contains(&f.display().to_string()), "{text}");
        assert!(text.contains("could not write"), "{text}");
        assert!(!text.contains(".pdm-agent."), "{text}");
    }
}
