//! Where the agent keeps its sign-in token, one entry per PDM server address (milestone M5). Never
//! in the configuration.
//!
//! - **Windows:** the Credential Manager, one generic credential per address. The vault keeps the
//!   token from other Windows users.
//! - **Unix (Linux and macOS):** [`FileTokenStore`], a file `tokens.json` in the agent's data
//!   folder. The folder is private to its user, and the file is readable by that user only.
//!
//! On both, any program running as the same user can read the token, as with any credential that
//! user's programs need.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;

#[cfg(unix)]
use serde_json::Map;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

/// A sign-in as kept: the token, whose it is, and when it expires (as the server said).
/// Its `Debug` leaves the token out, so a log line or an error can't show it.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredToken {
    pub token: String,
    pub user: String,
    pub expires_at: Option<String>,
}

impl std::fmt::Debug for StoredToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredToken")
            .field("token", &"<hidden>")
            .field("user", &self.user)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl StoredToken {
    fn to_value(&self) -> Value {
        json!({ "token": self.token, "user": self.user, "expires_at": self.expires_at })
    }

    fn from_value(v: &Value) -> Result<StoredToken, String> {
        let field = |k: &str| v[k].as_str().map(str::to_string);
        Ok(StoredToken {
            token: field("token").ok_or("the stored sign-in has no token")?,
            user: field("user").unwrap_or_default(),
            expires_at: field("expires_at"),
        })
    }

    /// The Credential Manager's blob: the JSON text of [`StoredToken::to_value`].
    #[cfg(any(windows, test))]
    fn to_bytes(&self) -> Vec<u8> {
        self.to_value().to_string().into_bytes()
    }

    #[cfg(any(windows, test))]
    fn from_bytes(bytes: &[u8]) -> Result<StoredToken, String> {
        let v: Value = serde_json::from_slice(bytes).map_err(|_| "the stored sign-in doesn't read".to_string())?;
        StoredToken::from_value(&v)
    }
}

/// A place to keep one sign-in per PDM server address.
pub trait TokenStore {
    fn get(&self, server: &str) -> Result<Option<StoredToken>, String>;
    fn put(&self, server: &str, token: &StoredToken) -> Result<(), String>;
    /// Remove it; removing one that isn't there is fine.
    fn delete(&self, server: &str) -> Result<(), String>;
}

/// The credential's name for a server address: `pdm-agent:` and the address without a trailing
/// `/`, so a scratch server's sign-in never overwrites a real one.
pub fn credential_name(server: &str) -> String {
    format!("pdm-agent:{}", server.trim().trim_end_matches('/'))
}

/// A store in memory, for tests.
#[derive(Default)]
pub struct MemoryTokenStore {
    tokens: Mutex<HashMap<String, StoredToken>>,
}

impl TokenStore for MemoryTokenStore {
    fn get(&self, server: &str) -> Result<Option<StoredToken>, String> {
        Ok(self.tokens.lock().map_err(|_| "store poisoned")?.get(&credential_name(server)).cloned())
    }
    fn put(&self, server: &str, token: &StoredToken) -> Result<(), String> {
        self.tokens.lock().map_err(|_| "store poisoned")?.insert(credential_name(server), token.clone());
        Ok(())
    }
    fn delete(&self, server: &str) -> Result<(), String> {
        self.tokens.lock().map_err(|_| "store poisoned")?.remove(&credential_name(server));
        Ok(())
    }
}

/// The sign-in file on Unix: `tokens.json` in the agent's data folder, one JSON object from
/// [`credential_name`] to the sign-in's fields.
///
/// The folder is created private (0700) when it is missing. A folder of this user that others can
/// read is set to 0700. The file is written 0600 under a temporary name and then renamed over the
/// old file, so a failed write keeps the old sign-in. It refuses a folder or file that another
/// user owns, a token file that another user can read, and a symbolic link. Each change holds an
/// exclusive lock on `tokens.lock` in the same folder. Its errors never show a token.
#[cfg(unix)]
pub struct FileTokenStore {
    dir: PathBuf,
}

#[cfg(unix)]
impl FileTokenStore {
    pub fn new(data_dir: PathBuf) -> FileTokenStore {
        FileTokenStore { dir: data_dir }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("tokens.json")
    }

    /// Whether the folder is there and private. Creates it when `create` is set; `false` when it is
    /// missing and `create` is not set.
    fn folder_ready(&self, create: bool) -> Result<bool, String> {
        match fs::metadata(&self.dir) {
            Ok(meta) => {
                // The agent's own folder can be made group-readable by another step (a plain
                // create_dir_all). It is narrowed to 0700, never shared.
                if meta.uid() == effective_uid() && meta.mode() & 0o077 != 0 {
                    fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))
                        .map_err(|e| format!("couldn't make the folder {} private: {e}", self.dir.display()))?;
                    let meta = fs::metadata(&self.dir).map_err(|e| format!("couldn't read the folder {}: {e}", self.dir.display()))?;
                    return check_private(&meta, &self.dir, true).map(|()| true);
                }
                check_private(&meta, &self.dir, true).map(|()| true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !create => Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&self.dir)
                    .map_err(|e| format!("couldn't create the folder {}: {e}", self.dir.display()))?;
                self.folder_ready(false)
            }
            Err(e) => Err(format!("couldn't read the folder {}: {e}", self.dir.display())),
        }
    }

    /// Every sign-in in the file, or `None` when there is no file yet.
    fn read_map(&self) -> Result<Option<Map<String, Value>>, String> {
        if !self.folder_ready(false)? {
            return Ok(None);
        }
        let file = self.file();
        let mut f = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(&file) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
                return Err(format!("the token file {} is a symbolic link. Remove it and sign in again.", file.display()));
            }
            Err(e) => return Err(format!("couldn't read the token file {}: {e}", file.display())),
        };
        let meta = f.metadata().map_err(|e| format!("couldn't read the token file {}: {e}", file.display()))?;
        if !meta.is_file() {
            return Err(format!("the token file {} is not a file. Remove it and sign in again.", file.display()));
        }
        check_private(&meta, &file, false)?;
        let mut text = String::new();
        f.read_to_string(&mut text).map_err(|e| format!("couldn't read the token file {}: {e}", file.display()))?;
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(map)) => Ok(Some(map)),
            _ => Err(format!("the token file {} doesn't read. Remove it and sign in again.", file.display())),
        }
    }

    /// Run `f` under the exclusive lock on `tokens.lock`, so no other process changes the file
    /// between its read and its write. With `create` unset and no folder yet, `f` runs without a lock:
    /// there is no file to change.
    fn locked<T>(&self, create: bool, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        if !self.folder_ready(create)? {
            return f();
        }
        let path = self.dir.join("tokens.lock");
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("couldn't open the lock file {}: {e}", path.display()))?;
        lock.lock().map_err(|e| format!("couldn't lock the token file: {e}"))?;
        f()
    }

    /// A new temporary file for the sign-in, mode 0600. Its name has the process id and a time
    /// stamp, so a file that a killed process left behind does not block this write.
    fn temp_file(&self) -> Result<(PathBuf, fs::File), String> {
        let pid = std::process::id();
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let mut attempt = 0u32;
        loop {
            let temp = self.dir.join(format!("tokens.json.tmp-{pid}-{stamp}-{attempt}"));
            match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp) {
                Ok(out) => return Ok((temp, out)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 4 => attempt += 1,
                Err(e) => return Err(format!("couldn't write the token file {}: {e}", temp.display())),
            }
        }
    }

    /// Replace the file with `map`: write a 0600 temporary file, then rename it over the file.
    fn save(&self, map: Map<String, Value>) -> Result<(), String> {
        self.folder_ready(true)?;
        let file = self.file();
        let (temp, mut out) = self.temp_file()?;
        let body = Value::Object(map).to_string();
        let written = out.write_all(body.as_bytes()).and_then(|()| out.sync_all()).and_then(|()| fs::rename(&temp, &file));
        if let Err(e) = written {
            drop(out);
            let _ = fs::remove_file(&temp);
            return Err(format!("couldn't save the sign-in in {}: {e}", file.display()));
        }
        Ok(())
    }
}

#[cfg(unix)]
impl TokenStore for FileTokenStore {
    fn get(&self, server: &str) -> Result<Option<StoredToken>, String> {
        match self.read_map()?.as_ref().and_then(|map| map.get(&credential_name(server))) {
            Some(v) => StoredToken::from_value(v).map(Some),
            None => Ok(None),
        }
    }

    fn put(&self, server: &str, token: &StoredToken) -> Result<(), String> {
        self.locked(true, || {
            let mut map = self.read_map()?.unwrap_or_default();
            map.insert(credential_name(server), token.to_value());
            self.save(map)
        })
    }

    fn delete(&self, server: &str) -> Result<(), String> {
        self.locked(false, || {
            let Some(mut map) = self.read_map()? else { return Ok(()) };
            if map.remove(&credential_name(server)).is_some() {
                self.save(map)?;
            }
            Ok(())
        })
    }
}

/// Refuse a folder or file that another user owns, or that another user can read. `folder` picks
/// the words and the `chmod` mode in the message.
/// The effective user id of this process.
#[cfg(unix)]
fn effective_uid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(unix)]
fn check_private(meta: &fs::Metadata, path: &Path, folder: bool) -> Result<(), String> {
    let me = effective_uid();
    let (what, fix) = if folder { ("folder", "Set PDM_AGENT_DATA_DIR to a folder of your own.") } else { ("token file", "Remove it and sign in again.") };
    if meta.uid() != me {
        return Err(format!("the {what} {} belongs to another user. {fix}", path.display()));
    }
    if meta.mode() & 0o077 != 0 {
        let mode = if folder { "700" } else { "600" };
        return Err(format!("the {what} {} can be read by other users. Run chmod {mode} {}", path.display(), path.display()));
    }
    Ok(())
}

/// The Windows Credential Manager: a generic credential named [`credential_name`], kept on this
/// computer (not roaming), user name the account's email.
#[cfg(windows)]
pub struct WindowsCredentialStore;

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
impl TokenStore for WindowsCredentialStore {
    fn get(&self, server: &str) -> Result<Option<StoredToken>, String> {
        use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
        use windows_sys::Win32::Security::Credentials::{CREDENTIALW, CRED_TYPE_GENERIC, CredFree, CredReadW};
        let name = wide(&credential_name(server));
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the call, and `found` is
        // a valid place for the API to write a pointer it allocates.
        let ok = unsafe { CredReadW(name.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) };
        if ok == 0 {
            // SAFETY: no other Windows call ran on this thread since CredReadW failed.
            let code = unsafe { GetLastError() };
            return if code == ERROR_NOT_FOUND { Ok(None) } else { Err(format!("the Windows credential store answered error {code}")) };
        }
        // SAFETY: CredReadW succeeded, so `found` points at a CREDENTIALW whose blob is
        // `CredentialBlobSize` bytes long; both are read before CredFree releases them.
        let bytes = unsafe {
            let c = &*found;
            let blob = if c.CredentialBlob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
            };
            CredFree(found.cast());
            blob
        };
        StoredToken::from_bytes(&bytes).map(Some)
    }

    fn put(&self, server: &str, token: &StoredToken) -> Result<(), String> {
        use windows_sys::Win32::Foundation::{FILETIME, GetLastError};
        use windows_sys::Win32::Security::Credentials::{CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CredWriteW};
        let mut name = wide(&credential_name(server));
        let mut user = wide(&token.user);
        let mut blob = token.to_bytes();
        let credential = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: name.as_mut_ptr(),
            Comment: std::ptr::null_mut(),
            LastWritten: FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 },
            CredentialBlobSize: u32::try_from(blob.len()).map_err(|_| "the sign-in is too large to keep")?,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: std::ptr::null_mut(),
            TargetAlias: std::ptr::null_mut(),
            UserName: user.as_mut_ptr(),
        };
        // SAFETY: every pointer in `credential` points into buffers that live until after the call.
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            // SAFETY: as above.
            let code = unsafe { GetLastError() };
            return Err(format!("the Windows credential store refused the sign-in (error {code})"));
        }
        Ok(())
    }

    fn delete(&self, server: &str) -> Result<(), String> {
        use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
        use windows_sys::Win32::Security::Credentials::{CRED_TYPE_GENERIC, CredDeleteW};
        let name = wide(&credential_name(server));
        // SAFETY: `name` is a NUL-terminated UTF-16 string that outlives the call.
        if unsafe { CredDeleteW(name.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            // SAFETY: no other Windows call ran on this thread since CredDeleteW failed.
            let code = unsafe { GetLastError() };
            if code != ERROR_NOT_FOUND {
                return Err(format!("the Windows credential store answered error {code}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn names_and_memory_store() {
        assert_eq!(credential_name("https://pdm.example/ "), "pdm-agent:https://pdm.example");
        assert_ne!(credential_name("http://127.0.0.1:18080"), credential_name("https://pdm.example"));
        let store = MemoryTokenStore::default();
        let t = StoredToken { token: "pdm_x".into(), user: "a@b".into(), expires_at: Some("2027-01-01T00:00:00Z".into()) };
        assert_eq!(store.get("https://pdm.example").unwrap(), None);
        store.put("https://pdm.example/", &t).unwrap();
        assert_eq!(store.get("https://pdm.example").unwrap(), Some(t.clone()));
        store.delete("https://pdm.example").unwrap();
        store.delete("https://pdm.example").unwrap();
        assert_eq!(store.get("https://pdm.example").unwrap(), None);
        assert_eq!(StoredToken::from_bytes(&t.to_bytes()).unwrap(), t);
        assert!(!format!("{t:?}").contains("pdm_x"), "Debug shows no token");
        assert!(StoredToken::from_bytes(b"not json").is_err());
    }

    #[cfg(unix)]
    fn mode_of(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().mode() & 0o777
    }

    #[cfg(unix)]
    fn set_mode(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_file_store_round_trips_two_servers() {
        let root = tempfile::tempdir().unwrap();
        let store = FileTokenStore::new(root.path().join("agent"));
        let a = StoredToken { token: "pdm_a".into(), user: "a@b".into(), expires_at: Some("2027-01-01T00:00:00Z".into()) };
        let b = StoredToken { token: "pdm_b".into(), user: "c@d".into(), expires_at: None };
        assert_eq!(store.get("https://one.example").unwrap(), None, "no folder, no sign-in");
        store.put("https://one.example/", &a).unwrap();
        store.put("http://127.0.0.1:18080", &b).unwrap();
        assert_eq!(store.get("https://one.example").unwrap(), Some(a.clone()));
        assert_eq!(store.get("http://127.0.0.1:18080/").unwrap(), Some(b.clone()));
        store.delete("https://one.example").unwrap();
        store.delete("https://one.example").unwrap();
        assert_eq!(store.get("https://one.example").unwrap(), None);
        assert_eq!(store.get("http://127.0.0.1:18080").unwrap(), Some(b));
        let text = std::fs::read_to_string(root.path().join("agent").join("tokens.json")).unwrap();
        assert!(text.contains("pdm-agent:http://127.0.0.1:18080") && !text.contains("pdm_a"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_and_folder_are_private_after_a_put() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("agent");
        let store = FileTokenStore::new(dir.clone());
        let t = StoredToken { token: "pdm_x".into(), user: "a@b".into(), expires_at: None };
        store.put("https://pdm.example", &t).unwrap();
        assert_eq!(mode_of(&dir), 0o700);
        assert_eq!(mode_of(&dir.join("tokens.json")), 0o600);
        assert!(std::fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().contains(".tmp-")), "no temporary file is left");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_others_can_read_is_refused_and_an_open_folder_is_made_private() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("agent");
        let store = FileTokenStore::new(dir.clone());
        let t = StoredToken { token: "pdm_x".into(), user: "a@b".into(), expires_at: None };
        store.put("https://pdm.example", &t).unwrap();
        let file = dir.join("tokens.json");
        set_mode(&file, 0o644);
        let e = store.get("https://pdm.example").unwrap_err();
        assert!(e.contains("chmod 600") && !e.contains("pdm_x"), "{e}");
        set_mode(&file, 0o600);
        // A folder of this user that others can read is narrowed to 0700, not refused.
        set_mode(&dir, 0o755);
        assert_eq!(store.get("https://pdm.example").unwrap(), Some(t.clone()));
        assert_eq!(mode_of(&dir), 0o700, "the folder is private again");
        set_mode(&dir, 0o750);
        store.put("https://pdm.example", &t).unwrap();
        assert_eq!(mode_of(&dir), 0o700);
        assert_eq!(store.get("https://pdm.example").unwrap(), Some(t));
    }

    #[cfg(unix)]
    #[test]
    fn a_leftover_temp_file_does_not_block_a_token_put() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("agent");
        let store = FileTokenStore::new(dir.clone());
        let t = StoredToken { token: "pdm_x".into(), user: "a@b".into(), expires_at: None };
        store.put("https://pdm.example", &t).unwrap();
        // The name an older build used, left by a process that was killed.
        std::fs::write(dir.join(format!("tokens.json.tmp-{}", std::process::id())), "leftover").unwrap();
        let u = StoredToken { token: "pdm_y".into(), user: "c@d".into(), expires_at: None };
        store.put("https://two.example", &u).unwrap();
        assert_eq!(store.get("https://pdm.example").unwrap(), Some(t));
        assert_eq!(store.get("https://two.example").unwrap(), Some(u));
    }

    #[cfg(unix)]
    #[test]
    fn a_symbolic_link_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("agent");
        std::fs::create_dir(&dir).unwrap();
        set_mode(&dir, 0o700);
        let target = root.path().join("elsewhere.json");
        std::fs::write(&target, "{}").unwrap();
        set_mode(&target, 0o600);
        std::os::unix::fs::symlink(&target, dir.join("tokens.json")).unwrap();
        let store = FileTokenStore::new(dir);
        let e = store.get("https://pdm.example").unwrap_err();
        assert!(e.contains("symbolic link"), "{e}");
    }
}
