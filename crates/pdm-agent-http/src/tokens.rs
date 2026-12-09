//! Where the agent keeps its sign-in token: the Windows Credential Manager, one generic
//! credential per PDM server address (milestone M5). Never in a file or the configuration.
//!
//! The vault keeps the token from other Windows users; programs running as the same user can
//! still read it, as with any credential that user's programs need.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;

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
    fn to_bytes(&self) -> Vec<u8> {
        json!({ "token": self.token, "user": self.user, "expires_at": self.expires_at }).to_string().into_bytes()
    }

    fn from_bytes(bytes: &[u8]) -> Result<StoredToken, String> {
        let v: Value = serde_json::from_slice(bytes).map_err(|_| "the stored sign-in doesn't read".to_string())?;
        let field = |k: &str| v[k].as_str().map(str::to_string);
        Ok(StoredToken {
            token: field("token").ok_or("the stored sign-in has no token")?,
            user: field("user").unwrap_or_default(),
            expires_at: field("expires_at"),
        })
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
}
