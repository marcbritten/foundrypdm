//! Validation of an admin-provided vault folder (roadmap issue #81).
//!
//! The host admin points `PDM_STORAGE_LOCAL` at an existing folder — a local disk, a mounted
//! SMB/NFS share or a cloud-synced directory. Before the server writes a single blob, this
//! module checks what the folder must support and reports what it does not:
//!
//! - **permissions** — the path exists, is a directory and can be listed;
//! - **writes** — a probe file can be created, written, fsynced, read back and deleted;
//! - **atomic_replace** — a file in the folder can be renamed over another file, replacing it
//!   (how the store replaces blobs and how interrupted writes stay invisible);
//! - **locking** — an exclusive non-blocking advisory lock (`flock(2)`) is held by one opener
//!   and refused by the next; a failure here is a warning, never a hard failure: the store
//!   replaces blobs by atomic rename and never takes advisory locks, so a filesystem that
//!   cannot provide them must not block uploads over a capability nothing uses. An NFS mount
//!   with `local_lock=flock|posix|all` keeps the locks on the node, which the check reports;
//! - **filesystem** — which filesystem backs the folder (from `/proc/self/mountinfo`), with a
//!   warning for network shares;
//! - **sync_compat** — cloud-sync compatibility: provider markers in the path, conflict copies
//!   and interrupted-write leftovers among the folder's entries.
//!
//! Hard failures (`CheckStatus::Fail`) mean the folder must not take blobs until they are
//! fixed; warnings (`CheckStatus::Warn`) are reported but do not block. The probes clean up
//! after themselves: every file they create is removed again, so a failed check leaves the
//! folder as it was.
//!
//! Online-only placeholders (Windows/macOS files-on-demand) cannot be told apart from real
//! files by a portable probe, but they fail through the checks above when the provider cannot
//! hydrate them: reading a placeholder fetches it, and a fetch that fails or stalls makes the
//! write or read-back probe fail.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

/// What one check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    /// The folder meets the requirement.
    Pass,
    /// Usable, but the admin should know (a network share, cloud-sync traces).
    Warn,
    /// The folder does not meet the requirement; blob writes must stay off.
    Fail,
}

/// One check's result.
#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    /// Stable identifier: `permissions`, `writes`, `atomic_replace`, `locking`, `filesystem`
    /// or `sync_compat`.
    pub name: &'static str,
    pub status: CheckStatus,
    /// What was found, in one or two sentences.
    pub detail: String,
}

/// The full validation report for one folder.
#[derive(Debug, Clone, Serialize)]
pub struct VaultReport {
    /// The folder that was checked, as given.
    pub path: String,
    /// `false` when at least one check failed: blob writes must stay blocked.
    pub ok: bool,
    pub checks: Vec<CheckResult>,
}

impl VaultReport {
    /// The checks that failed, in order.
    pub fn failures(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
    }

    /// The checks that warned, in order.
    pub fn warnings(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks
            .iter()
            .filter(|c| c.status == CheckStatus::Warn)
    }

    /// One line for the log, the toast and the CLI summary.
    pub fn summary(&self) -> String {
        let failed = self.failures().count();
        let warned = self.warnings().count();
        if failed == 0 && warned == 0 {
            format!("vault folder {} is ready", self.path)
        } else {
            format!(
                "vault folder {}: {} check(s) failed, {} warning(s)",
                self.path, failed, warned
            )
        }
    }
}

/// Validate a vault folder. Runs the probes in order and returns the report; it never fails
/// the call itself — every problem becomes a `CheckResult`.
pub fn validate_vault_dir(path: &Path) -> VaultReport {
    let checks = vec![
        check_permissions(path),
        check_writes(path),
        check_atomic_replace(path),
        check_locking(path),
        check_filesystem(path),
        check_sync_compat(path),
    ];
    let ok = !checks.iter().any(|c| c.status == CheckStatus::Fail);
    VaultReport {
        path: path.display().to_string(),
        ok,
        checks,
    }
}

fn pass(name: &'static str, detail: impl Into<String>) -> CheckResult {
    CheckResult {
        name,
        status: CheckStatus::Pass,
        detail: detail.into(),
    }
}

fn warn(name: &'static str, detail: impl Into<String>) -> CheckResult {
    CheckResult {
        name,
        status: CheckStatus::Warn,
        detail: detail.into(),
    }
}

fn fail(name: &'static str, detail: impl Into<String>) -> CheckResult {
    CheckResult {
        name,
        status: CheckStatus::Fail,
        detail: detail.into(),
    }
}

/// The path exists, is a directory and can be listed.
fn check_permissions(path: &Path) -> CheckResult {
    const NAME: &str = "permissions";
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            return fail(
                NAME,
                format!("the folder cannot be read: {e} — check the path, the mount and the permissions"),
            )
        }
    };
    if !meta.is_dir() {
        return fail(NAME, "the path exists but is not a directory");
    }
    let mut listing = match std::fs::read_dir(path) {
        Ok(it) => it,
        Err(e) => return fail(NAME, format!("the folder cannot be listed: {e}")),
    };
    if let Some(Err(e)) = listing.next() {
        return fail(NAME, format!("the folder's entries cannot be read: {e}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mode = meta.mode() & 0o7777;
        pass(
            NAME,
            format!(
                "the folder exists and can be listed (mode {mode:04o}); the server's user can traverse it"
            ),
        )
    }
    #[cfg(not(unix))]
    pass(NAME, "the folder exists and can be listed")
}

/// Create, write, fsync, read back and delete a probe file.
fn check_writes(path: &Path) -> CheckResult {
    const NAME: &str = "writes";
    let probe = path.join(format!(".pdm-vault-check-write-{}.tmp", uuid::Uuid::new_v4()));
    let payload: Vec<u8> = (0..8192u32).map(|i| (i % 251) as u8).collect();
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        drop(file);
        let mut back = Vec::new();
        std::fs::File::open(&probe)?.read_to_end(&mut back)?;
        if back != payload {
            return Err(std::io::Error::other("the read-back differs from what was written"));
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&probe);
    match result {
        Ok(()) => pass(NAME, "a probe file was created, written, fsynced, read back and deleted"),
        Err(e) => fail(NAME, format!("writing a probe file failed: {e}")),
    }
}

/// Rename a file over another file in the folder (what the store does to replace a blob).
fn check_atomic_replace(path: &Path) -> CheckResult {
    const NAME: &str = "atomic_replace";
    let id = uuid::Uuid::new_v4();
    let target = path.join(format!(".pdm-vault-check-rename-{id}"));
    let tmp = path.join(format!(".pdm-vault-check-rename-{id}.tmp"));
    let result = (|| -> std::io::Result<()> {
        std::fs::write(&target, b"old content")?;
        std::fs::write(&tmp, b"new content")?;
        std::fs::rename(&tmp, &target)?;
        let back = std::fs::read(&target)?;
        if back != b"new content" {
            return Err(std::io::Error::other("the rename did not replace the target file"));
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::remove_file(&tmp);
    match result {
        Ok(()) => pass(
            NAME,
            "a file was renamed over another in the folder, replacing it atomically",
        ),
        Err(e) => fail(NAME, format!("renaming a file over another failed: {e}")),
    }
}

/// An exclusive non-blocking advisory lock is held by one opener and refused by the next.
///
/// A failure is a warning, not a hard failure: the store replaces blobs by atomic rename and
/// never takes advisory locks, so a filesystem that cannot provide them (ENOLCK without a
/// lock daemon, a filesystem without locking) must not block uploads over a capability
/// nothing uses. On success, an NFS mount that keeps the locks on the node
/// (`local_lock=flock|posix|all`) warns as well: the probe proves exclusion between processes
/// on this host, not between hosts sharing the folder.
#[cfg(unix)]
fn check_locking(path: &Path) -> CheckResult {
    use std::os::unix::io::AsRawFd;

    const NAME: &str = "locking";
    let lock = path.join(format!(".pdm-vault-check-lock-{}.lock", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        let a = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock)?;
        // SAFETY: `a` owns the file descriptor for the lifetime of this scope.
        let rc = unsafe { libc::flock(a.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let b = std::fs::OpenOptions::new().read(true).write(true).open(&lock)?;
        // SAFETY: `b` owns the file descriptor for the lifetime of this scope.
        let rc2 = unsafe { libc::flock(b.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc2 == 0 {
            return Err(std::io::Error::other(
                "a second opener was accepted while the first lock is held: locking is not exclusive on this filesystem",
            ));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
            return Err(err);
        }
        // Release, then a fresh lock must succeed again.
        // SAFETY: `a` still owns the file descriptor.
        unsafe { libc::flock(a.as_raw_fd(), libc::LOCK_UN) };
        drop(a);
        let c = std::fs::OpenOptions::new().read(true).write(true).open(&lock)?;
        // SAFETY: `c` owns the file descriptor for the lifetime of this scope.
        let rc3 = unsafe { libc::flock(c.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc3 != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&lock);
    match result {
        Ok(()) => {
            #[cfg(target_os = "linux")]
            if let Some(entry) = find_mount_entry(path)
                && let Some(mode) = local_lock_mode(&entry)
            {
                return warn(
                    NAME,
                    format!(
                        "an exclusive advisory lock (flock) is held by one opener and refused by the next on this host, but the mount uses local_lock={mode}: advisory locks stay on this node, so hosts sharing the folder are not excluded by them"
                    ),
                );
            }
            pass(
                NAME,
                "an exclusive advisory lock (flock) is held by one opener and refused by the next",
            )
        }
        Err(e) => warn(
            NAME,
            format!(
                "advisory file locking is unavailable: {e} — the store replaces blobs by atomic rename and never takes advisory locks, so this does not block uploads; concurrent writers get no lock-based exclusion"
            ),
        ),
    }
}

/// NFS's `local_lock=flock|posix|all` keeps advisory locks on the node: they exclude
/// processes on this host but not hosts sharing the folder. `none` or no option leaves the
/// locks to the server; the value is reported as written.
#[cfg(target_os = "linux")]
fn local_lock_mode(entry: &MountEntry) -> Option<&str> {
    entry
        .options
        .split(',')
        .filter_map(|opt| opt.strip_prefix("local_lock="))
        .find(|value| matches!(*value, "flock" | "posix" | "all"))
}

/// Advisory locking cannot be checked on this platform.
#[cfg(not(unix))]
fn check_locking(_path: &Path) -> CheckResult {
    warn(
        "locking",
        "advisory file locking cannot be checked on this platform",
    )
}

/// Which filesystem backs the folder, from the mount table (Linux). Network shares warn.
fn check_filesystem(path: &Path) -> CheckResult {
    const NAME: &str = "filesystem";
    #[cfg(target_os = "linux")]
    {
        let Some(entry) = find_mount_entry(path) else {
            return warn(
                NAME,
                "the folder's filesystem could not be identified from /proc/self/mountinfo",
            );
        };
        let detail =
            format!("backed by {} (mounted at {})", entry.fstype, entry.mount_point.display());
        if is_network_fs(&entry.fstype) {
            warn(
                NAME,
                format!(
                    "{detail} — a network share: latency, locking and atomicity depend on the mount options and the server"
                ),
            )
        } else {
            pass(NAME, detail)
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        warn(
            NAME,
            "filesystem detection is only available on Linux; the share type could not be read",
        )
    }
}

/// Filesystems whose behaviour depends on a remote server or a userspace mount.
fn is_network_fs(fstype: &str) -> bool {
    fstype.starts_with("nfs")
        || fstype.starts_with("cifs")
        || fstype.starts_with("smb")
        || fstype.starts_with("9p")
        || fstype.starts_with("fuse")
        || fstype.starts_with("afp")
        || fstype.starts_with("afs")
        || fstype.starts_with("glusterfs")
        || fstype.starts_with("lustre")
        || fstype == "moosefs"
        || fstype == "orangefs"
        || fstype == "sshfs"
}

/// One entry of `/proc/self/mountinfo` that matches a path.
#[cfg(target_os = "linux")]
struct MountEntry {
    mount_point: PathBuf,
    fstype: String,
    /// The mount's own options and the filesystem's super options, joined with a comma, for
    /// reading options like NFS's `local_lock` (which of the two carries them depends on the
    /// filesystem; checking both covers either).
    options: String,
}

/// The mount whose point is the longest prefix of `path`, from `/proc/self/mountinfo`.
///
/// Mount points hold escaped spaces (`\040`); the mount point is field 5 and the filesystem
/// type the field after the optional `-` separator.
#[cfg(target_os = "linux")]
fn find_mount_entry(path: &Path) -> Option<MountEntry> {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let table = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let mut best: Option<(usize, MountEntry)> = None;
    for line in table.lines() {
        let mut parts = line.split_whitespace();
        let mount_point = parts.nth(4)?;
        let rest: Vec<&str> = parts.collect();
        // Fields after the mount point: the mount's own options, then the optional
        // "master:..." tag, then the separator "-", then the filesystem type, the mount
        // source and the filesystem's super options.
        let sep = rest.iter().position(|f| *f == "-")?;
        let fstype = rest.get(sep + 1)?;
        let mount_point = unescape_mount_field(mount_point);
        let depth = mount_point.components().count();
        if is_prefix_of(&mount_point, &canonical)
            && best.as_ref().is_none_or(|(d, _)| depth >= *d)
        {
            let mut options = String::new();
            if let Some(mount_opts) = rest.first() {
                options.push_str(mount_opts);
                options.push(',');
            }
            if let Some(super_opts) = rest.get(sep + 3) {
                options.push_str(super_opts);
            }
            best = Some((
                depth,
                MountEntry {
                    mount_point,
                    fstype: fstype.to_string(),
                    options,
                },
            ));
        }
    }
    best.map(|(_, entry)| entry)
}

/// `/proc/self/mountinfo` escapes spaces, tabs, newlines and backslashes in field values.
#[cfg(target_os = "linux")]
fn unescape_mount_field(field: &str) -> PathBuf {
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let code: String = chars.by_ref().take(3).collect();
            match code.as_str() {
                "040" => out.push(' '),
                "011" => out.push('\t'),
                "012" => out.push('\n'),
                "134" => out.push('\\'),
                _ => {
                    out.push('\\');
                    out.push_str(&code);
                }
            }
        } else {
            out.push(c);
        }
    }
    PathBuf::from(out)
}

/// Whether `mount` is `path` itself or one of its parent directories.
#[cfg(target_os = "linux")]
fn is_prefix_of(mount: &Path, path: &Path) -> bool {
    let mut m = mount.components().peekable();
    let mut p = path.components().peekable();
    loop {
        match (m.next(), p.next()) {
            (None, _) => return true,
            (Some(a), Some(b)) if a == b => continue,
            _ => return false,
        }
    }
}

/// Cloud-sync compatibility: provider markers in the path, conflict copies and
/// interrupted-write leftovers among the folder's entries. Warnings only — a synced folder
/// can still work, but the admin should know what the sync client will do with the blobs.
fn check_sync_compat(path: &Path) -> CheckResult {
    const NAME: &str = "sync_compat";
    const SCAN_LIMIT: usize = 5000;

    let mut problems: Vec<String> = Vec::new();
    if let Some(provider) = provider_in_path(path) {
        problems.push(format!(
            "the path lives inside a {provider} folder: the sync client owns mounting and syncing; online-only placeholders are fetched on first read and can stall or fail a check-in"
        ));
    }

    // Scan the top level for what sync clients leave behind. The vault holds content-addressed
    // blobs (hex names), so any of these names is a trace, not vault data.
    let mut conflicts = 0usize;
    let mut markers = 0usize;
    let mut leftovers = 0usize;
    let mut examples: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    if let Ok(listing) = std::fs::read_dir(path) {
        for entry in listing.flatten() {
            scanned += 1;
            if scanned > SCAN_LIMIT {
                truncated = true;
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_lowercase();
            let is_conflict =
                lower.contains("conflicted copy") || lower.contains("conflict");
            let is_marker = lower == ".dropbox.attr"
                || lower.starts_with("~syncthing")
                || lower.starts_with(".syncthing");
            let is_leftover = name.starts_with(".~")
                || name.starts_with("~$")
                || is_staged_upload(&name)
                || crate::is_upload_temp_name(&name)
                || matches!(
                    Path::new(&name).extension().and_then(|e| e.to_str()),
                    Some("tmp") | Some("part") | Some("partial")
                );
            if is_conflict {
                conflicts += 1;
            } else if is_marker {
                markers += 1;
            } else if is_leftover {
                leftovers += 1;
            }
            if (is_conflict || is_marker || is_leftover) && examples.len() < 3 {
                examples.push(name);
            }
        }
    }
    let found = conflicts + markers + leftovers;
    if found > 0 {
        let mut detail = format!(
            "{found} cloud-sync trace(s) among {scanned} entr{}: {conflicts} conflict cop{}, {markers} sync marker(s), {}",
            if scanned == 1 { "y" } else { "ies" },
            if conflicts == 1 { "y" } else { "ies" },
            leftover_note(leftovers),
        );
        if !examples.is_empty() {
            detail.push_str(&format!(" (e.g. {})", examples.join(", ")));
        }
        if truncated {
            detail.push_str(" — the scan stopped at the limit");
        }
        detail.push_str(
            ". A sync client can turn these into new files or re-upload stale ones; prefer marking the folder offline-available or keeping the vault outside the sync root",
        );
        problems.push(detail);
    }

    if problems.is_empty() {
        return pass(
            NAME,
            if scanned == 0 {
                "the folder is empty; no cloud-sync markers, conflict copies or interrupted-write leftovers".into()
            } else {
                format!(
                    "no cloud-sync markers, conflict copies or interrupted-write leftovers among {scanned} entries"
                )
            },
        );
    }
    warn(NAME, problems.join("; "))
}

fn leftover_note(count: usize) -> String {
    if count == 1 {
        "1 interrupted-write leftover".into()
    } else {
        format!("{count} interrupted-write leftovers")
    }
}

/// object_store's `LocalFileSystem` stages multipart uploads as `<key>#<part>` files beside
/// the blob and concatenates them on completion; an interrupted upload leaves them behind.
/// A vault key is the 64-hex SHA-256 of the content, so `<hex>#<digits>` is such a staging
/// file, never vault data.
fn is_staged_upload(name: &str) -> bool {
    let Some((base, part)) = name.split_once('#') else {
        return false;
    };
    base.len() == 64
        && base.bytes().all(|b| b.is_ascii_hexdigit())
        && !part.is_empty()
        && part.bytes().all(|b| b.is_ascii_digit())
}

/// Path components that name a known cloud-sync provider, case-insensitively.
fn provider_in_path(path: &Path) -> Option<&'static str> {
    const EXACT: &[(&str, &str)] = &[
        ("onedrive", "OneDrive"),
        ("dropbox", "Dropbox"),
        ("nextcloud", "Nextcloud"),
        ("icloud", "iCloud"),
        ("pcloud", "pCloud"),
        ("syncthing", "Syncthing"),
        ("seafile", "Seafile"),
        ("mega", "MEGA"),
        ("gdrive", "Google Drive"),
        ("box", "Box"),
    ];
    const CONTAINS: &[(&str, &str)] = &[
        ("google drive", "Google Drive"),
        ("cloud storage", "cloud storage"),
        ("one drive", "OneDrive"),
    ];
    for component in path.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        let Some(part) = part.to_str() else {
            continue;
        };
        let lower = part.to_lowercase();
        for (needle, name) in EXACT {
            if lower == *needle {
                return Some(name);
            }
        }
        for (needle, name) in CONTAINS {
            if lower.contains(needle) {
                return Some(name);
            }
        }
    }
    None
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pdm-vault-check-{}-{}",
            tag,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn remove_dir(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    fn find_check<'a>(report: &'a VaultReport, name: &str) -> &'a CheckResult {
        report
            .checks
            .iter()
            .find(|c| c.name == name)
            .expect("check present")
    }

    #[test]
    fn a_fresh_folder_passes_every_check() {
        let dir = temp_dir("ok");
        let report = validate_vault_dir(&dir);
        assert!(report.ok, "{:?}", report.checks);
        assert_eq!(report.checks.len(), 6);
        for check in &report.checks {
            assert_eq!(check.status, CheckStatus::Pass, "{}: {}", check.name, check.detail);
        }
        assert!(report.summary().contains("is ready"));
        // The probes cleaned up after themselves.
        let mut listing = std::fs::read_dir(&dir).expect("list");
        assert!(listing.next().is_none(), "the folder must be left empty");
        remove_dir(&dir);
    }

    #[test]
    fn a_missing_folder_fails_on_permissions() {
        let dir = std::env::temp_dir().join(format!("pdm-vault-check-gone-{}", uuid::Uuid::new_v4()));
        let report = validate_vault_dir(&dir);
        assert!(!report.ok);
        assert_eq!(find_check(&report, "permissions").status, CheckStatus::Fail);
        // The write probes cannot run on a missing folder either, and must not create it.
        assert!(!dir.exists());
    }

    #[test]
    fn a_file_instead_of_a_folder_fails() {
        let dir = temp_dir("notadir");
        let file = dir.join("plain");
        std::fs::write(&file, b"x").expect("write");
        let report = validate_vault_dir(&file);
        remove_dir(&dir);
        assert!(!report.ok);
        assert_eq!(find_check(&report, "permissions").status, CheckStatus::Fail);
        assert!(find_check(&report, "permissions").detail.contains("not a directory"));
    }

    #[test]
    fn a_folder_that_cannot_be_written_fails_on_writes() {
        // Root ignores permission bits, so the probe only means something for unprivileged runs.
        if is_root() {
            return;
        }
        let dir = temp_dir("readonly");
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o555))
            .expect("chmod");
        let report = validate_vault_dir(&dir);
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod back");
        remove_dir(&dir);
        assert!(!report.ok);
        assert_eq!(find_check(&report, "writes").status, CheckStatus::Fail);
        // A read-only folder still passes the read-only checks.
        assert_eq!(find_check(&report, "permissions").status, CheckStatus::Pass);
    }

    fn is_root() -> bool {
        #[cfg(unix)]
        {
            // SAFETY: geteuid takes no arguments.
            unsafe { libc::geteuid() == 0 }
        }
        #[cfg(not(unix))]
        false
    }

    #[test]
    fn conflict_copies_and_sync_markers_warn() {
        let dir = temp_dir("sync");
        std::fs::write(
            dir.join("bracket (conflicted copy 2026-12-01).step"),
            b"stale",
        )
        .expect("write");
        std::fs::write(dir.join(".dropbox.attr"), b"marker").expect("write");
        std::fs::write(dir.join(".~lock.part.stp"), b"interrupted").expect("write");
        let report = validate_vault_dir(&dir);
        remove_dir(&dir);
        assert!(report.ok, "sync traces are warnings, not failures: {:?}", report.checks);
        let sync = find_check(&report, "sync_compat");
        assert_eq!(sync.status, CheckStatus::Warn);
        assert!(sync.detail.contains("conflict"), "{}", sync.detail);
        assert!(sync.detail.contains("marker"), "{}", sync.detail);
        assert!(sync.detail.contains("leftover"), "{}", sync.detail);
    }

    #[test]
    fn a_provider_in_the_path_warns() {
        // The provider hint comes from the path alone; no need for a real sync folder.
        let fake = Path::new("/home/admin/OneDrive/vault");
        assert_eq!(provider_in_path(fake), Some("OneDrive"));
        assert_eq!(provider_in_path(Path::new("/srv/pdm/blobs")), None);
        assert_eq!(provider_in_path(Path::new("/srv/Google Drive/pdm")), Some("Google Drive"));
    }

    #[test]
    fn the_report_serialises() {
        let dir = temp_dir("json");
        let report = validate_vault_dir(&dir);
        remove_dir(&dir);
        let json = serde_json::to_value(&report).expect("json");
        assert_eq!(json["ok"], serde_json::json!(report.ok));
        assert!(json["checks"].is_array());
        assert_eq!(json["checks"][0]["name"], serde_json::json!("permissions"));
        assert_eq!(json["checks"][0]["status"], serde_json::json!("pass"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mountinfo_parsing_finds_a_mount_for_root() {
        // Every Linux process runs under some mount; "/" matches at least the root mount.
        let entry = find_mount_entry(Path::new("/")).expect("a mount for /");
        assert!(!entry.fstype.is_empty());
        assert!(
            entry.mount_point == Path::new("/") || Path::new("/").starts_with(&entry.mount_point)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn node_local_lock_options_are_found() {
        let entry = |options: &str| MountEntry {
            mount_point: PathBuf::from("/mnt/share"),
            fstype: "nfs4".into(),
            options: options.into(),
        };
        assert_eq!(
            local_lock_mode(&entry("rw,vers=4.2,local_lock=flock,proto=tcp")),
            Some("flock")
        );
        assert_eq!(local_lock_mode(&entry("rw,local_lock=all,vers=3")), Some("all"));
        assert_eq!(local_lock_mode(&entry("local_lock=posix")), Some("posix"));
        // none or no option: the server arbitrates the locks; nothing to report.
        assert_eq!(local_lock_mode(&entry("rw,local_lock=none")), None);
        assert_eq!(local_lock_mode(&entry("rw,relatime,vers=4.2")), None);
    }

    #[test]
    fn staged_upload_files_count_as_interrupted_write_leftovers() {
        let dir = temp_dir("staged");
        // object_store stages multipart parts as "<key>#<part>" next to the blob; a vault
        // key is 64 hex characters, so these are leftovers of an interrupted upload.
        let key = "ab".repeat(32); // 64 hex characters
        std::fs::write(dir.join(format!("{key}#1")), b"part one").expect("write");
        std::fs::write(dir.join(format!("{key}#2")), b"part two").expect("write");
        // A complete blob and a name that is not a staging file are not leftovers.
        std::fs::write(dir.join(format!("{}", "b".repeat(64))), b"blob").expect("write");
        std::fs::write(dir.join("notes#1.txt"), b"x").expect("write");
        let report = validate_vault_dir(&dir);
        remove_dir(&dir);
        let sync = find_check(&report, "sync_compat");
        assert_eq!(sync.status, CheckStatus::Warn, "{}", sync.detail);
        assert!(sync.detail.contains("2 interrupted-write leftovers"), "{}", sync.detail);
    }

    #[test]
    fn streamed_upload_files_count_as_interrupted_write_leftovers() {
        let dir = temp_dir("streamed");
        // A streamed upload writes "upload-<32 hex>" and its staged parts "upload-<32 hex>#<n>".
        let id = "c".repeat(32);
        std::fs::write(dir.join(format!("upload-{id}#1")), b"part one").expect("write");
        std::fs::write(dir.join(format!("upload-{id}")), b"part two").expect("write");
        let report = validate_vault_dir(&dir);
        remove_dir(&dir);
        let sync = find_check(&report, "sync_compat");
        assert_eq!(sync.status, CheckStatus::Warn, "{}", sync.detail);
        assert!(sync.detail.contains("2 interrupted-write leftovers"), "{}", sync.detail);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn escaped_mount_fields_are_decoded() {
        assert_eq!(
            unescape_mount_field("/mnt/\\040share"),
            PathBuf::from("/mnt/ share")
        );
        assert_eq!(unescape_mount_field("/plain"), PathBuf::from("/plain"));
    }

    #[test]
    fn network_filesystems_warn() {
        assert!(is_network_fs("nfs4"));
        assert!(is_network_fs("cifs"));
        assert!(is_network_fs("fuse.portal"));
        assert!(!is_network_fs("ext4"));
        assert!(!is_network_fs("overlay"));
    }
}