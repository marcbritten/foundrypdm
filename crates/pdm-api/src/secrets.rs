//! The settings key. It seals the mail secrets (password and JMAP token) before they go into the
//! database.
//!
//! The key file holds 64 hex characters (32 bytes). A sealed value uses AES-256-GCM with a random
//! 12-byte nonce. Its stored form is `sealed:v1:` followed by base64url (no padding) of
//! `nonce || ciphertext || tag`. The associated data binds each value to one purpose and one org.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use uuid::Uuid;

/// The environment variable that names the key file.
pub const KEY_FILE_VAR: &str = "PDM_SETTINGS_KEY_FILE";

/// The prefix of every sealed value. It is permanent, so stored values keep it.
pub const SEALED_PREFIX: &str = "sealed:v1:";

const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
const BAD_KEY_TEXT: &str = "not 64 hex characters";

/// The state of the settings key. The server reads it once at start.
#[derive(Clone)]
pub enum SettingsKey {
    /// The variable is unset or empty.
    NotSet,
    /// The key file reads and parses. A ready key can always seal.
    Ready(Arc<LessSafeKey>),
    /// The variable is set, but the key file cannot be used. The reason names the fault, never the content.
    Broken(&'static str),
}

impl std::fmt::Debug for SettingsKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSet => f.write_str("SettingsKey::NotSet"),
            Self::Ready(_) => f.write_str("SettingsKey::Ready"),
            Self::Broken(reason) => write!(f, "SettingsKey::Broken({reason})"),
        }
    }
}

impl SettingsKey {
    /// The state as the API reports it: `ready`, `not_set` or `broken`.
    pub fn status_label(&self) -> &'static str {
        match self {
            Self::NotSet => "not_set",
            Self::Ready(_) => "ready",
            Self::Broken(_) => "broken",
        }
    }

    /// The reason the key is broken, or `None` when it is not broken.
    pub fn broken_reason(&self) -> Option<&'static str> {
        match self {
            Self::Broken(reason) => Some(reason),
            Self::NotSet | Self::Ready(_) => None,
        }
    }

    /// The key when it is ready, or `None` in every other state.
    pub fn ready(&self) -> Option<&LessSafeKey> {
        match self {
            Self::Ready(key) => Some(key.as_ref()),
            Self::NotSet | Self::Broken(_) => None,
        }
    }
}

/// The environment variable that makes a key required for a new mail secret.
pub const KEY_REQUIRED_VAR: &str = "PDM_SETTINGS_KEY_REQUIRED";

/// Reads whether a new mail secret needs a settings key (`PDM_SETTINGS_KEY_REQUIRED`). Off by default.
pub fn key_required_from_env() -> bool {
    key_required_from_env_value(std::env::var(KEY_REQUIRED_VAR).ok().as_deref())
}

/// Reads the value of `PDM_SETTINGS_KEY_REQUIRED`. `1` and `true` turn it on, in any case. Any
/// other value, and an unset variable, leave it off.
pub fn key_required_from_env_value(value: Option<&str>) -> bool {
    matches!(value.map(|v| v.trim().to_ascii_lowercase()).as_deref(), Some("1" | "true"))
}

/// Reads the key state from `PDM_SETTINGS_KEY_FILE`.
pub fn from_env() -> SettingsKey {
    from_env_value(std::env::var(KEY_FILE_VAR).ok().as_deref())
}

/// Reads the key state from the value of `PDM_SETTINGS_KEY_FILE`. `None` means the variable is unset.
/// A blank value counts as unset. The path is read as a file, and its content is never returned.
pub fn from_env_value(value: Option<&str>) -> SettingsKey {
    let path = match value.map(str::trim) {
        None | Some("") => return SettingsKey::NotSet,
        Some(path) => path,
    };
    let text = match read_key_text(path) {
        Ok(text) => text,
        Err(reason) => return SettingsKey::Broken(reason),
    };
    match parse_key_hex(&text).and_then(|bytes| make_key(&bytes)) {
        Ok(key) => SettingsKey::Ready(Arc::new(key)),
        Err(reason) => SettingsKey::Broken(reason),
    }
}

/// The most a key file may hold. A key is 64 characters, so 1 KiB leaves room for a line end and
/// for stray white space. A larger file is broken.
const MAX_KEY_FILE_BYTES: u64 = 1024;

/// Reads the key file, at most one byte past `MAX_KEY_FILE_BYTES`, so a huge file is never read
/// whole. The reason it returns names the fault, never the content.
fn read_key_text(path: &str) -> Result<String, &'static str> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Err("file missing"),
        Err(_) => return Err("file unreadable"),
    };
    let mut bytes = Vec::new();
    file.take(MAX_KEY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "file unreadable")?;
    if bytes.len() as u64 > MAX_KEY_FILE_BYTES {
        return Err("key file too large");
    }
    String::from_utf8(bytes).map_err(|_| BAD_KEY_TEXT)
}

/// The mode of the key file when group or others can read it, else `None`. Unix only: the other
/// platforms always answer `None`. The caller logs the mode, never the file's content.
#[cfg(unix)]
pub fn loose_key_file_mode() -> Option<u32> {
    let path = std::env::var(KEY_FILE_VAR).ok()?;
    loose_mode_of(path.trim())
}

/// See the unix version. Other platforms have no file modes to check here.
#[cfg(not(unix))]
pub fn loose_key_file_mode() -> Option<u32> {
    None
}

/// The mode of the file at `path` when group or others can read it, else `None`.
#[cfg(unix)]
fn loose_mode_of(path: &str) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    if path.is_empty() {
        return None;
    }
    let mode = std::fs::metadata(path).ok()?.permissions().mode() & 0o777;
    (mode & 0o077 != 0).then_some(mode)
}

/// Parses the key file content. A byte order mark at the start is ignored, then leading and
/// trailing white space.
fn parse_key_hex(text: &str) -> Result<[u8; KEY_LEN], &'static str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let trimmed = text.trim();
    if trimmed.len() != 2 * KEY_LEN {
        return Err(BAD_KEY_TEXT);
    }
    let bytes = hex::decode(trimmed).map_err(|_| BAD_KEY_TEXT)?;
    <[u8; KEY_LEN]>::try_from(bytes.as_slice()).map_err(|_| BAD_KEY_TEXT)
}

fn make_key(bytes: &[u8; KEY_LEN]) -> Result<LessSafeKey, &'static str> {
    let unbound = UnboundKey::new(&AES_256_GCM, bytes).map_err(|_| "key setup failed")?;
    Ok(LessSafeKey::new(unbound))
}

/// What a sealed value protects. Each purpose has its own label in the associated data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// The SMTP password of an org.
    MailPassword,
    /// The JMAP token of an org.
    MailJmapToken,
    /// The client secret of the mail OAuth client.
    MailOAuthClientSecret,
    /// The refresh token of the connected mailbox.
    MailOAuthRefreshToken,
    /// The access token of the connected mailbox.
    MailOAuthAccessToken,
    /// The result of a mail connect flow, held until the admin's browser collects it.
    MailOAuthFlowResult,
    /// The signing secret of a release message endpoint.
    ReleaseEndpointSecret,
}

impl Purpose {
    /// The label in the associated data. It is permanent.
    pub fn label(self) -> &'static str {
        match self {
            Self::MailPassword => "mail.password",
            Self::MailJmapToken => "mail.jmap_token",
            Self::MailOAuthClientSecret => "mail.oauth_client_secret",
            Self::MailOAuthRefreshToken => "mail.oauth_refresh_token",
            Self::MailOAuthAccessToken => "mail.oauth_access_token",
            Self::MailOAuthFlowResult => "mail.oauth_flow_result",
            Self::ReleaseEndpointSecret => "release_messages.endpoint_secret",
        }
    }
}

/// The associated data for one value: `pdm-settings:v1:<purpose>:<org_id>`.
fn associated_data(purpose: Purpose, org_id: Uuid) -> String {
    format!("pdm-settings:v1:{}:{}", purpose.label(), org_id)
}

/// Returns `true` when a stored value has the sealed form. It does not check that the value opens.
pub fn is_sealed(stored: &str) -> bool {
    stored.starts_with(SEALED_PREFIX)
}

/// A value could not be sealed. The random source or the cipher failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealError;

impl std::fmt::Display for SealError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the value could not be sealed")
    }
}

/// Seals `plain` for one purpose and org. Each call uses a new random nonce.
pub fn seal(
    key: &LessSafeKey,
    purpose: Purpose,
    org_id: Uuid,
    plain: &str,
) -> Result<String, SealError> {
    let mut nonce_bytes = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce_bytes)
        .map_err(|_| SealError)?;
    let aad = associated_data(purpose, org_id);
    let mut in_out = plain.as_bytes().to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce_bytes),
        Aad::from(aad.as_bytes()),
        &mut in_out,
    )
    .map_err(|_| SealError)?;
    let mut blob = Vec::with_capacity(NONCE_LEN + in_out.len());
    blob.extend_from_slice(&nonce_bytes);
    blob.extend_from_slice(&in_out);
    Ok(format!("{SEALED_PREFIX}{}", URL_SAFE_NO_PAD.encode(blob)))
}

/// Why a stored value does not open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// The value does not have the sealed form.
    Malformed,
    /// The value does not open. The key, the org or the purpose differs, or the value changed.
    Rejected,
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed => f.write_str("the sealed value is malformed"),
            Self::Rejected => f.write_str("the sealed value does not open with this key"),
        }
    }
}

/// Opens a stored value for one purpose and org. The error never holds the value.
pub fn open(
    key: &LessSafeKey,
    purpose: Purpose,
    org_id: Uuid,
    stored: &str,
) -> Result<String, OpenError> {
    let encoded = stored
        .strip_prefix(SEALED_PREFIX)
        .ok_or(OpenError::Malformed)?;
    let mut blob = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| OpenError::Malformed)?;
    if blob.len() < NONCE_LEN + TAG_LEN {
        return Err(OpenError::Malformed);
    }
    let (nonce_part, cipher_part) = blob.split_at_mut(NONCE_LEN);
    let nonce_bytes =
        <[u8; NONCE_LEN]>::try_from(&*nonce_part).map_err(|_| OpenError::Malformed)?;
    let aad = associated_data(purpose, org_id);
    let plain = key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(aad.as_bytes()),
            cipher_part,
        )
        .map_err(|_| OpenError::Rejected)?;
    String::from_utf8(plain.to_vec()).map_err(|_| OpenError::Malformed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    const KEY_HEX: &str = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
    const OTHER_KEY_HEX: &str = "ffeeddccbbaa99887766554433221100ffeeddccbbaa99887766554433221100";
    const SECRET: &str = "smtp-secret-7731";

    fn org_a() -> Uuid {
        Uuid::from_u128(7)
    }

    fn org_b() -> Uuid {
        Uuid::from_u128(8)
    }

    fn key_of(hex_text: &str) -> LessSafeKey {
        let bytes = parse_key_hex(hex_text).unwrap();
        make_key(&bytes).unwrap()
    }

    /// A key file under the temp directory, removed when the value is dropped.
    struct TempKeyFile(std::path::PathBuf);

    impl TempKeyFile {
        fn create(contents: &str) -> Self {
            let path = std::env::temp_dir().join(format!("pdm-settings-key-test-{}.key", Uuid::new_v4()));
            std::fs::write(&path, contents).unwrap();
            Self(path)
        }

        fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }

    impl Drop for TempKeyFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn secrets_round_trip() {
        let key = key_of(KEY_HEX);
        let stored = seal(&key, Purpose::MailPassword, org_a(), SECRET).unwrap();
        assert!(is_sealed(&stored));
        let opened = open(&key, Purpose::MailPassword, org_a(), &stored).unwrap();
        assert_eq!(opened, SECRET);
    }

    #[test]
    fn secrets_stored_form_hides_plain_text() {
        let key = key_of(KEY_HEX);
        let stored = seal(&key, Purpose::MailJmapToken, org_a(), SECRET).unwrap();
        assert!(stored.starts_with("sealed:v1:"));
        assert!(!stored.contains(SECRET));
        assert!(!stored.contains('='));
    }

    #[test]
    fn secrets_wrong_key_fails() {
        let stored = seal(&key_of(KEY_HEX), Purpose::MailPassword, org_a(), SECRET).unwrap();
        let other = key_of(OTHER_KEY_HEX);
        assert_eq!(
            open(&other, Purpose::MailPassword, org_a(), &stored),
            Err(OpenError::Rejected)
        );
    }

    #[test]
    fn secrets_wrong_org_fails() {
        let key = key_of(KEY_HEX);
        let stored = seal(&key, Purpose::MailPassword, org_a(), SECRET).unwrap();
        assert_eq!(
            open(&key, Purpose::MailPassword, org_b(), &stored),
            Err(OpenError::Rejected)
        );
    }

    #[test]
    fn secrets_wrong_purpose_fails() {
        let key = key_of(KEY_HEX);
        let stored = seal(&key, Purpose::MailPassword, org_a(), SECRET).unwrap();
        assert_eq!(
            open(&key, Purpose::MailJmapToken, org_a(), &stored),
            Err(OpenError::Rejected)
        );
    }

    #[test]
    fn secrets_changed_byte_fails() {
        let key = key_of(KEY_HEX);
        let stored = seal(&key, Purpose::MailPassword, org_a(), SECRET).unwrap();
        let encoded = stored.strip_prefix(SEALED_PREFIX).unwrap();
        let mut blob = URL_SAFE_NO_PAD.decode(encoded).unwrap();
        let last = blob.len() - 1;
        blob[last] ^= 0x01;
        let changed = format!("{SEALED_PREFIX}{}", URL_SAFE_NO_PAD.encode(&blob));
        assert_eq!(
            open(&key, Purpose::MailPassword, org_a(), &changed),
            Err(OpenError::Rejected)
        );
        let mut nonce_blob = URL_SAFE_NO_PAD.decode(encoded).unwrap();
        nonce_blob[0] ^= 0x01;
        let nonce_changed = format!("{SEALED_PREFIX}{}", URL_SAFE_NO_PAD.encode(&nonce_blob));
        assert_eq!(
            open(&key, Purpose::MailPassword, org_a(), &nonce_changed),
            Err(OpenError::Rejected)
        );
    }

    #[test]
    fn secrets_value_without_prefix_is_malformed() {
        let key = key_of(KEY_HEX);
        assert_eq!(
            open(&key, Purpose::MailPassword, org_a(), SECRET),
            Err(OpenError::Malformed)
        );
        assert_eq!(
            open(&key, Purpose::MailPassword, org_a(), "sealed:v1:AAAA"),
            Err(OpenError::Malformed)
        );
    }

    #[test]
    fn secrets_two_seals_of_same_text_differ() {
        let key = key_of(KEY_HEX);
        let first = seal(&key, Purpose::MailPassword, org_a(), SECRET).unwrap();
        let second = seal(&key, Purpose::MailPassword, org_a(), SECRET).unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn secrets_key_file_with_a_byte_order_mark_is_ready() {
        let file = TempKeyFile::create(&format!("\u{feff}{KEY_HEX}\r\n"));
        let key = from_env_value(Some(file.path()));
        assert_eq!(key.status_label(), "ready", "{key:?}");
    }

    #[test]
    fn secrets_key_file_over_1_kib_is_too_large_and_broken() {
        let file = TempKeyFile::create(&format!("{KEY_HEX}{}", " ".repeat(2000)));
        let key = from_env_value(Some(file.path()));
        assert_eq!(key.broken_reason(), Some("key file too large"));
    }

    #[test]
    fn secrets_key_file_of_exactly_1_kib_is_read_not_refused_for_size() {
        let file = TempKeyFile::create(&format!("{KEY_HEX}{}", " ".repeat(1024 - KEY_HEX.len())));
        let key = from_env_value(Some(file.path()));
        assert_eq!(key.status_label(), "ready", "{key:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_key_file_readable_by_others_is_reported_by_its_mode_only() {
        use std::os::unix::fs::PermissionsExt;
        let file = TempKeyFile::create(KEY_HEX);
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(loose_mode_of(file.path()), Some(0o644));
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(loose_mode_of(file.path()), None, "owner only is fine");
        assert_eq!(loose_mode_of(""), None);
    }

    #[test]
    fn secrets_key_file_good_hex_with_trailing_newline_is_ready() {
        let file = TempKeyFile::create(&format!("{KEY_HEX}\n"));
        let key = from_env_value(Some(file.path()));
        assert_eq!(key.status_label(), "ready");
        assert!(key.ready().is_some());
    }

    #[test]
    fn secrets_key_file_upper_case_and_spaces_are_ready() {
        let upper = KEY_HEX.to_uppercase();
        let file = TempKeyFile::create(&format!("  {upper} \r\n"));
        assert_eq!(from_env_value(Some(file.path())).status_label(), "ready");
    }

    #[test]
    fn secrets_key_file_63_characters_is_broken() {
        let file = TempKeyFile::create(&KEY_HEX[..63]);
        let key = from_env_value(Some(file.path()));
        assert_eq!(key.broken_reason(), Some("not 64 hex characters"));
    }

    #[test]
    fn secrets_key_file_65_characters_is_broken() {
        let file = TempKeyFile::create(&format!("{KEY_HEX}0"));
        let key = from_env_value(Some(file.path()));
        assert_eq!(key.broken_reason(), Some("not 64 hex characters"));
    }

    #[test]
    fn secrets_key_file_non_hex_is_broken() {
        let file = TempKeyFile::create(&format!("g{}", &KEY_HEX[1..]));
        let key = from_env_value(Some(file.path()));
        assert_eq!(key.broken_reason(), Some("not 64 hex characters"));
        assert_eq!(key.status_label(), "broken");
    }

    #[test]
    fn secrets_key_file_missing_is_broken() {
        let path = std::env::temp_dir().join(format!("pdm-settings-key-missing-{}.key", Uuid::new_v4()));
        let path_text = path.to_str().unwrap();
        let key = from_env_value(Some(path_text));
        assert_eq!(key.broken_reason(), Some("file missing"));
    }

    #[test]
    fn secrets_empty_variable_is_not_set() {
        assert_eq!(from_env_value(None).status_label(), "not_set");
        assert_eq!(from_env_value(Some("")).status_label(), "not_set");
        assert_eq!(from_env_value(Some("   ")).status_label(), "not_set");
    }

    #[test]
    fn secrets_debug_output_hides_key_bytes() {
        let file = TempKeyFile::create(KEY_HEX);
        let key = from_env_value(Some(file.path()));
        let shown = format!("{key:?}");
        assert_eq!(shown, "SettingsKey::Ready");
        assert!(!shown.contains("0011"));
        assert!(!shown.contains(KEY_HEX));
    }

    #[test]
    fn secrets_broken_reason_names_fault_not_content() {
        let file = TempKeyFile::create("not a key at all");
        let shown = format!("{:?}", from_env_value(Some(file.path())));
        assert_eq!(shown, "SettingsKey::Broken(not 64 hex characters)");
        assert!(!shown.contains("not a key at all"));
    }

    #[test]
    fn secrets_purpose_labels_are_permanent() {
        assert_eq!(Purpose::MailPassword.label(), "mail.password");
        assert_eq!(Purpose::MailJmapToken.label(), "mail.jmap_token");
        assert_eq!(
            associated_data(Purpose::MailPassword, org_a()),
            "pdm-settings:v1:mail.password:00000000-0000-0000-0000-000000000007"
        );
    }

    #[test]
    fn secrets_mail_oauth_labels_are_permanent_and_separate() {
        assert_eq!(Purpose::MailOAuthClientSecret.label(), "mail.oauth_client_secret");
        assert_eq!(Purpose::MailOAuthRefreshToken.label(), "mail.oauth_refresh_token");
        assert_eq!(Purpose::MailOAuthAccessToken.label(), "mail.oauth_access_token");
        assert_eq!(Purpose::MailOAuthFlowResult.label(), "mail.oauth_flow_result");
        assert_eq!(Purpose::ReleaseEndpointSecret.label(), "release_messages.endpoint_secret");
        let key = key_of(KEY_HEX);
        let stored = seal(&key, Purpose::MailOAuthRefreshToken, org_a(), SECRET).unwrap();
        assert_eq!(open(&key, Purpose::MailOAuthRefreshToken, org_a(), &stored).unwrap(), SECRET);
        assert_eq!(
            open(&key, Purpose::MailOAuthAccessToken, org_a(), &stored),
            Err(OpenError::Rejected)
        );
        assert_eq!(
            open(&key, Purpose::MailOAuthFlowResult, org_a(), &stored),
            Err(OpenError::Rejected)
        );
    }

    #[test]
    fn key_required_is_on_only_for_one_or_true() {
        assert!(!key_required_from_env_value(None));
        assert!(!key_required_from_env_value(Some("")));
        assert!(!key_required_from_env_value(Some("0")));
        assert!(!key_required_from_env_value(Some("yes")));
        assert!(key_required_from_env_value(Some("1")));
        assert!(key_required_from_env_value(Some(" True ")));
        assert!(key_required_from_env_value(Some("TRUE")));
    }
}
