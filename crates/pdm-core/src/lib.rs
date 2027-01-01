//! PDM core: domain entities, errors, and pure business logic.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use thiserror::Error;
use uuid::Uuid;

pub use bom_types::{
    BomEntry, BomTypeCounts, BomType, BomView, UnknownBomType, bom_leads_on, bom_walk,
};
pub use release_properties::{
    DesignKind, KindEvidence, KindFound, KindRule, RequireMode, RequiredProperties,
    RequiredPropertiesCheck,
};

pub mod bom_types;
pub mod branding;
pub mod gcode;
pub mod reading_font;
pub mod release_properties;
pub mod revision;
pub mod units;

// ── Error ────────────────────────────────────────────────────────────────

#[derive(Error, Debug)]
pub enum PdmError {
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    /// A conflict with a machine-readable `reason` (see [`PdmError::reason`]) beside the message.
    #[error("conflict: {message}")]
    ConflictBecause { reason: &'static str, message: String },
    /// A 404 with a machine-readable `reason` (see [`PdmError::reason`]) beside the message.
    #[error("not found: {message}")]
    NotFoundBecause { reason: &'static str, message: String },
    /// A 400 with a machine-readable `reason` (see [`PdmError::reason`]) beside the message.
    #[error("bad request: {message}")]
    BadRequestBecause { reason: &'static str, message: String },
    #[error("authentication failed")]
    AuthFailed,
    /// A web sign-in that was idle too long or reached its lifetime.
    #[error("your session expired — sign in again")]
    SessionExpired,
    #[error("bad credentials")]
    BadCredentials,
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("integrity mismatch: expected {expected}, got {actual}")]
    IntegrityMismatch { expected: String, actual: String },
    #[error("validation error: {0}")]
    Validation(String),
    /// The org ended the task before it finished. Not a failure: no retry.
    #[error("task ended")]
    Cancelled,
    #[error("{0}")]
    RateLimited(String),
    #[error("database error: {0}")]
    Db(#[source] sqlx::Error),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("internal error: {0}")]
    Internal(String),
    /// Too many failed sign-ins: try again after `retry_after_secs`.
    #[error("{message}")]
    TooManyRequests { retry_after_secs: i64, message: String },
    /// A password link that can't be used. One answer covers every case (unknown, used, expired,
    /// replaced, or an account that is off), so a guesser learns nothing from it.
    #[error("This link can't be used. It has expired, was already used, or was replaced. Ask an administrator for a new one.")]
    LinkUnusable,
}

impl PdmError {
    /// A 409 whose kind a client can act on without reading the message. Reasons in use:
    /// `settings_key_not_set`, `settings_key_broken`, `settings_secret_unreadable`.
    pub fn conflict_because(reason: &'static str, message: impl Into<String>) -> Self {
        Self::ConflictBecause { reason, message: message.into() }
    }

    /// A 404 whose kind a client can act on without reading the message. Reason in use: `expired`
    /// (a device sign-in request that is unknown, expired or already used).
    pub fn not_found_because(reason: &'static str, message: impl Into<String>) -> Self {
        Self::NotFoundBecause { reason, message: message.into() }
    }

    /// The machine-readable reason, for the errors that carry one. The API sends it as
    /// `error.reason`.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Self::ConflictBecause { reason, .. }
            | Self::NotFoundBecause { reason, .. }
            | Self::BadRequestBecause { reason, .. } => Some(reason),
            _ => None,
        }
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::NotFound(_) | Self::NotFoundBecause { .. } => 404,
            Self::Conflict(_) => 409,
            Self::ConflictBecause { .. } => 409,
            Self::AuthFailed => 401,
            Self::SessionExpired => 401,
            Self::BadCredentials => 401,
            Self::Forbidden(_) => 403,
            Self::BadRequest(_) | Self::BadRequestBecause { .. } => 400,
            Self::IntegrityMismatch { .. } => 422,
            Self::Validation(_) => 422,
            Self::Cancelled => 409,
            Self::RateLimited(_) => 429,
            Self::Db(_) => 500,
            Self::Storage(_) => 502,
            Self::Internal(_) => 500,
            Self::TooManyRequests { .. } => 429,
            Self::LinkUnusable => 400,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) | Self::NotFoundBecause { .. } => "not_found",
            Self::Conflict(_) | Self::ConflictBecause { .. } => "conflict",
            Self::AuthFailed => "auth_failed",
            Self::SessionExpired => "session_expired",
            Self::BadCredentials => "bad_credentials",
            Self::Forbidden(_) => "forbidden",
            Self::BadRequest(_) | Self::BadRequestBecause { .. } => "bad_request",
            Self::IntegrityMismatch { .. } => "integrity_mismatch",
            Self::Validation(_) => "validation",
            Self::Cancelled => "cancelled",
            Self::RateLimited(_) => "rate_limited",
            Self::Db(_) => "db_error",
            Self::Storage(_) => "storage_error",
            Self::Internal(_) => "internal",
            Self::TooManyRequests { .. } => "too_many_requests",
            Self::LinkUnusable => "link_unusable",
        }
    }
}

impl From<std::io::Error> for PdmError {
    /// An io error becomes an internal error. Code with file context (the vault, the CLI) maps
    /// its own messages around it.
    fn from(e: std::io::Error) -> Self {
        PdmError::Internal(format!("io error: {e}"))
    }
}

// ── Names ────────────────────────────────────────────────────────────────

/// Why `name` can't be a project, folder or file name, or `None` when it can.
///
/// One rule set for every client. A name is 1 to 255 bytes, has no control character and none
/// of `<>:"/\|?*`, does not end in a dot or a space, is not `.` or `..`, and is not a reserved
/// Windows device name (`CON`, `COM1`, `LPT9` and so on), also with an extension. The text is a
/// short reason that follows "<what> name ".
pub fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("is empty");
    }
    if name.len() > 255 {
        return Some("is longer than 255 bytes");
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return Some("has a character that is not allowed: < > : \" / \\ | ? * or a control character");
    }
    if name == "." || name == ".." {
        return Some("is . or ..");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Some("ends in a dot or a space");
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    if reserved {
        return Some("is a reserved device name such as CON");
    }
    None
}

/// Check a name before a write. `what` names the kind of name ("Project", "Folder", "File").
/// A bad name answers 400 with reason `bad_name` and a message such as "Folder name ends in a
/// dot or a space."
pub fn check_name(what: &str, name: &str) -> Result<(), PdmError> {
    match name_problem(name) {
        None => Ok(()),
        Some(problem) => Err(PdmError::BadRequestBecause {
            reason: "bad_name",
            message: format!("{what} name {problem}."),
        }),
    }
}

/// A project path, `Project/folder/.../file`, split into its parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectPathParts {
    pub project: String,
    pub folders: Vec<String>,
    pub file: String,
}

/// Split and check a project path. Parts are separated by `/` only. The path needs at least a
/// project and a file name, and each part must pass [`name_problem`]. A bad part answers 400 with
/// reason `bad_name`. A path with too few parts answers 400 with no reason.
pub fn split_project_path(path: &str) -> Result<ProjectPathParts, PdmError> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2 {
        return Err(PdmError::BadRequest(format!(
            "path {path:?} needs a project and a file name: Project/folder/file"
        )));
    }
    for part in &parts {
        if let Some(problem) = name_problem(part) {
            return Err(PdmError::BadRequestBecause {
                reason: "bad_name",
                message: format!("path part {part:?} {problem}."),
            });
        }
    }
    let last = parts.len() - 1;
    Ok(ProjectPathParts {
        project: parts[0].to_string(),
        folders: parts[1..last].iter().map(|s| s.to_string()).collect(),
        file: parts[last].to_string(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod path_tests {
    use super::*;

    fn bad_name_message(path: &str) -> String {
        match split_project_path(path) {
            Err(PdmError::BadRequestBecause { reason: "bad_name", message }) => message,
            other => panic!("{path:?}: {other:?}"),
        }
    }

    #[test]
    fn a_path_needs_a_project_and_a_file_name() {
        let parts = split_project_path("Paths/Bracket.sc").unwrap();
        assert_eq!(parts.project, "Paths");
        assert!(parts.folders.is_empty());
        assert_eq!(parts.file, "Bracket.sc");
        assert!(matches!(split_project_path("Paths"), Err(PdmError::BadRequest(_))));
        assert!(matches!(split_project_path(""), Err(PdmError::BadRequest(_))));
    }

    #[test]
    fn folders_sit_between_the_project_and_the_file() {
        let parts = split_project_path("P/Sub/Deep/Bracket.sc").unwrap();
        assert_eq!(parts.folders, vec!["Sub".to_string(), "Deep".to_string()]);
        assert_eq!(parts.file, "Bracket.sc");
    }

    #[test]
    fn only_the_slash_separates_parts() {
        assert!(split_project_path("P\\Sub\\Bracket.sc").is_err());
        assert_eq!(bad_name_message("P\\Sub/Bracket.sc"), "path part \"P\\\\Sub\" has a character that is not allowed: < > : \" / \\ | ? * or a control character.");
    }

    #[test]
    fn a_bad_part_gives_its_problem() {
        assert_eq!(
            bad_name_message("P/CON/Bracket.sc"),
            "path part \"CON\" is a reserved device name such as CON."
        );
        assert_eq!(bad_name_message("P/Trail./x.sc"), "path part \"Trail.\" ends in a dot or a space.");
    }

    #[test]
    fn empty_parts_are_refused() {
        assert_eq!(bad_name_message("P//Bracket.sc"), "path part \"\" is empty.");
        assert_eq!(bad_name_message("P/Sub/"), "path part \"\" is empty.");
        assert_eq!(bad_name_message("/Bracket.sc"), "path part \"\" is empty.");
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    #[test]
    fn an_empty_name_is_refused() {
        assert_eq!(name_problem(""), Some("is empty"));
    }

    #[test]
    fn a_name_is_at_most_255_bytes() {
        assert!(name_problem(&"a".repeat(255)).is_none());
        assert_eq!(name_problem(&"a".repeat(256)), Some("is longer than 255 bytes"));
        // 128 two-byte letters are 256 bytes, though only 128 characters.
        assert_eq!(name_problem(&"é".repeat(128)), Some("is longer than 255 bytes"));
    }

    #[test]
    fn separators_and_windows_characters_are_refused() {
        for bad in ["a<b", "a>b", "a:b", "a\"b", "a/b", "a\\b", "a|b", "a?b", "a*b", "a\tb", "a\u{7f}b"] {
            assert_eq!(
                name_problem(bad),
                Some("has a character that is not allowed: < > : \" / \\ | ? * or a control character"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_dot_or_a_space_at_the_end_is_refused() {
        assert_eq!(name_problem("Trail."), Some("ends in a dot or a space"));
        assert_eq!(name_problem("Trail "), Some("ends in a dot or a space"));
    }

    #[test]
    fn a_dot_name_is_refused() {
        assert_eq!(name_problem("."), Some("is . or .."));
        assert_eq!(name_problem(".."), Some("is . or .."));
    }

    #[test]
    fn a_reserved_device_name_is_refused_with_or_without_case_or_extension() {
        for bad in ["CON", "con", "PRN", "aux", "NUL", "COM1", "com9", "LPT1", "Lpt5", "con.txt", "Lpt1.sc", "NUL.tar.gz"] {
            assert_eq!(name_problem(bad), Some("is a reserved device name such as CON"), "{bad}");
        }
    }

    #[test]
    fn names_that_only_look_like_device_names_are_allowed() {
        for good in ["COM0", "COM10", "LPT", "CONTROL", "console", "Nuts", "auxiliary.sc", "com1x"] {
            assert!(name_problem(good).is_none(), "{good}");
        }
    }

    #[test]
    fn good_names_pass() {
        for good in ["Bracket", "Bracket Plate 2", "v1.2.sc", "Ünïcode Teil", "件", "a.b.c", ".hidden", "Parts"] {
            assert!(name_problem(good).is_none(), "{good}");
        }
    }

    #[test]
    fn check_name_gives_a_bad_name_reason_and_a_plain_message() {
        let err = check_name("Folder", "Trail.").err();
        assert_eq!(err.as_ref().and_then(PdmError::reason), Some("bad_name"));
        assert_eq!(
            err.map(|e| e.to_string()),
            Some("bad request: Folder name ends in a dot or a space.".to_string())
        );
        assert!(check_name("Folder", "Parts").is_ok());
    }
}

// ── Passwords ────────────────────────────────────────────────────────────

/// The least password length when no setting says otherwise.
pub const PASSWORD_MIN_DEFAULT: usize = 4;
/// The greatest least length a setting may give.
pub const PASSWORD_MIN_LIMIT: usize = 1024;
/// The longest password taken (NIST and OWASP: allow at least 64).
pub const PASSWORD_MAX_CHARS: usize = 1024;

/// A short list of very common passwords, of 8 characters or more. It is not a breach list.
const COMMON_PASSWORDS: &[&str] = &[
    "password", "password1", "password12", "password123", "passw0rd", "12345678", "123456789", "1234567890",
    "11111111", "00000000", "87654321", "qwerty12", "qwerty123", "qwertyuiop", "1q2w3e4r", "1qaz2wsx",
    "zaq12wsx", "asdfghjk", "abc12345", "abcd1234", "iloveyou", "sunshine", "princess", "football",
    "baseball", "welcome1", "welcome123", "admin123", "letmein1", "changeme", "trustno1", "superman",
    "starwars", "computer", "michelle", "jennifer", "whatever", "internet",
];

/// The rules a new password must pass. The defaults keep the server's older rule: at least 4
/// characters, with no other check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasswordRules {
    /// The least number of characters (`PDM_PASSWORD_MIN_LENGTH`).
    pub min_chars: usize,
    /// Also refuse the common passwords, the account's email and the part of it before "@"
    /// (`PDM_PASSWORD_REFUSE_COMMON`).
    pub refuse_common: bool,
}

impl Default for PasswordRules {
    fn default() -> Self {
        PasswordRules {
            min_chars: PASSWORD_MIN_DEFAULT,
            refuse_common: false,
        }
    }
}

/// The password settings, read once when the server or the CLI starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasswordSettings {
    pub rules: PasswordRules,
    /// A new password ends the account's other portal (web) sessions (`PDM_PASSWORD_ENDS_SESSIONS`).
    /// API tokens and device tokens stay.
    pub ends_sessions: bool,
}

impl PasswordSettings {
    /// Read the settings from the environment. The second value names a setting that was not
    /// usable, so that the caller can log it.
    pub fn from_env() -> (PasswordSettings, Option<String>) {
        Self::from_vars(|k| std::env::var(k).ok())
    }

    /// The settings from a lookup of the variables. A missing value keeps the default. A value
    /// that is not a whole number from 4 to 1024 keeps the default and gives a warning. A flag is
    /// on only for `1` or `true`.
    pub fn from_vars(get: impl Fn(&str) -> Option<String>) -> (PasswordSettings, Option<String>) {
        let flag = |key: &str| get(key).is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true"));
        let (min_chars, warning) = match get("PDM_PASSWORD_MIN_LENGTH") {
            None => (PASSWORD_MIN_DEFAULT, None),
            Some(raw) => match raw.trim().parse::<usize>() {
                Ok(n) if (PASSWORD_MIN_DEFAULT..=PASSWORD_MIN_LIMIT).contains(&n) => (n, None),
                _ => (
                    PASSWORD_MIN_DEFAULT,
                    Some(format!(
                        "PDM_PASSWORD_MIN_LENGTH must be a whole number from {PASSWORD_MIN_DEFAULT} to \
                         {PASSWORD_MIN_LIMIT}; using {PASSWORD_MIN_DEFAULT}"
                    )),
                ),
            },
        };
        let settings = PasswordSettings {
            rules: PasswordRules {
                min_chars,
                refuse_common: flag("PDM_PASSWORD_REFUSE_COMMON"),
            },
            ends_sessions: flag("PDM_PASSWORD_ENDS_SESSIONS"),
        };
        (settings, warning)
    }
}

/// Why a new password is not taken, or `None` when it passes. The length counts characters, not
/// bytes. The longest password is refused under any rules. With `refuse_common`, the account's
/// email (or the part before "@") and the common passwords are refused too, without regard to case.
pub fn password_problem(password: &str, rules: &PasswordRules, email: &str) -> Option<String> {
    let n = password.chars().count();
    if n < rules.min_chars {
        return Some(format!("the password must be at least {} characters", rules.min_chars));
    }
    if n > PASSWORD_MAX_CHARS {
        return Some(format!("the password can't be longer than {PASSWORD_MAX_CHARS} characters"));
    }
    if !rules.refuse_common {
        return None;
    }
    let lower = password.to_lowercase();
    let email = email.trim().to_lowercase();
    let name = email.split('@').next().unwrap_or("");
    if !email.is_empty() && (lower == email || (!name.is_empty() && lower == name)) {
        return Some("the password can't be the account's email address or the part before \"@\"".into());
    }
    if COMMON_PASSWORDS.contains(&lower.as_str()) {
        return Some("that is one of the most common passwords. Choose another one".into());
    }
    None
}

// ── Entities ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Organization {
    pub id: Uuid,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct User {
    pub id: Uuid,
    pub org_id: Uuid,
    pub email: String,
    pub display_name: String,
    /// 'viewer' | 'operator' | 'editor' | 'admin' (Phase-1 simplification of the roles model).
    pub role: String,
    pub active: bool,
    /// Host admin: may change what the whole server shares (CAD CLI and web editor
    /// builds, the Dutchman release channel, the preview GPU policy) and grant or
    /// revoke host admin. Org admins manage only their own organization.
    #[serde(default)]
    pub is_host_admin: bool,
    /// Argon2id PHC hash of the user's password, if any.
    /// Never serialized in JSON responses.
    #[serde(skip_serializing, default)]
    pub password_hash: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ApiToken {
    pub id: Uuid,
    pub org_id: Uuid,
    pub user_id: Option<Uuid>,
    pub name: String,
    pub scopes: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Project {
    pub id: Uuid,
    pub org_id: Uuid,
    pub name: String,
    pub description: String,
    pub created_at: DateTime<Utc>,
    /// Soft-delete marker: `Some(_)` when the project is archived, `None` when live.
    pub archived_at: Option<DateTime<Utc>>,
    /// Cover image as a JPEG `data:` URL fitted to the project card.
    /// Left out of JSON: list responses would otherwise carry every cover.
    /// [`has_image`] says one is stored; `GET /projects/{id}/cover` serves the bytes.
    #[serde(skip_serializing, default)]
    pub image_data: Option<String>,
    /// Whether a cover image is stored. Set without reading the image bytes.
    #[serde(default)]
    pub has_image: bool,
    /// The main assembly of the project: the root item the bill of materials is
    /// built off. Its rendered thumbnail is also used as the project cover image.
    pub main_assembly_id: Option<Uuid>,
    /// Up to four live items whose head version has a thumbnail, newest first.
    /// Empty when a main assembly or an uploaded cover is set, because those win.
    /// Ids only, so a project list does not carry thumbnail bytes.
    #[serde(default)]
    pub cover_item_ids: Vec<Uuid>,
}

/// One external ID of a project: the ID that an outside system (`system`) uses for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct ProjectExternalId {
    pub project_id: Uuid,
    pub system: String,
    pub external_id: String,
}

/// One external ID of an item: the ID that an outside system (`system`) uses for it (issue #156
/// part 3). A mapping record never uses a name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct ItemExternalId {
    pub item_id: Uuid,
    pub system: String,
    pub external_id: String,
}

/// The sync status of one release in one outside system (issue #156 part 3). `status` is
/// `pending`, `synced` (with `erp_reference`) or `failed` (with `reason`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, FromRow)]
pub struct ReleaseSyncStatus {
    pub revision_id: Uuid,
    pub system: String,
    pub status: String,
    pub erp_reference: Option<String>,
    pub reason: Option<String>,
    pub updated_by: Option<Uuid>,
    pub updated_at: DateTime<Utc>,
}

/// The most external IDs one project can hold (at most one per outside system).
pub const MAX_EXTERNAL_IDS_PER_PROJECT: usize = 20;

/// The most external IDs one item can hold (at most one per outside system).
pub const MAX_EXTERNAL_IDS_PER_ITEM: usize = 20;

/// The longest system name, in characters.
const MAX_EXTERNAL_SYSTEM_LEN: usize = 40;

/// The longest external ID, in characters.
const MAX_EXTERNAL_ID_LEN: usize = 200;

/// The system name as stored (trimmed, lowercase), or why it is refused.
pub fn normalize_external_system(raw: &str) -> Result<String, PdmError> {
    let system = raw.trim().to_ascii_lowercase();
    if system.is_empty() {
        return Err(PdmError::Validation("a system name is required".into()));
    }
    if system.chars().count() > MAX_EXTERNAL_SYSTEM_LEN {
        return Err(PdmError::Validation(
            "a system name is at most 40 characters".into(),
        ));
    }
    let allowed =
        |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-');
    let starts_well = system
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    if !starts_well || !system.chars().all(allowed) {
        return Err(PdmError::Validation(
            "a system name uses only lowercase letters, digits, dots, hyphens and underscores, \
             and starts with a letter or a digit"
                .into(),
        ));
    }
    Ok(system)
}

/// The external ID as stored (trimmed, case kept), or why it is refused.
pub fn normalize_external_id(raw: &str) -> Result<String, PdmError> {
    let id = raw.trim();
    if id.is_empty() {
        return Err(PdmError::Validation("an external ID is required".into()));
    }
    if id.chars().count() > MAX_EXTERNAL_ID_LEN {
        return Err(PdmError::Validation(
            "an external ID is at most 200 characters".into(),
        ));
    }
    if id.chars().any(char::is_control) {
        return Err(PdmError::Validation(
            "an external ID cannot contain control characters".into(),
        ));
    }
    Ok(id.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Folder {
    pub id: Uuid,
    pub org_id: Uuid,
    pub project_id: Uuid,
    pub parent_id: Option<Uuid>,
    pub name: String,
}

/// A project member: an outside account that may view and download the project.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProjectMember {
    pub user_id: Uuid,
    pub email: String,
    pub display_name: String,
    /// "staff" or "outside". Members are outside accounts.
    pub kind: String,
    pub active: bool,
    pub granted_by: Option<Uuid>,
    pub granted_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Item {
    pub id: Uuid,
    pub org_id: Uuid,
    pub project_id: Uuid,
    pub folder_id: Option<Uuid>,
    pub part_number: String,
    pub description: String,
    pub classification: String,
    pub doc_id: Option<Uuid>,
    pub lifecycle_state: String,
    pub owner_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Soft-delete marker: `Some(_)` when the item is archived, `None` when live.
    pub archived_at: Option<DateTime<Utc>>,
}

/// An [`Item`] enriched with denormalized summary fields, as returned by the
/// listing endpoints (`GET /projects/{id}/items`, `GET /search`) and
/// `GET /items/{id}`. All extra fields are nullable.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ItemSummary {
    pub id: Uuid,
    pub org_id: Uuid,
    pub project_id: Uuid,
    pub folder_id: Option<Uuid>,
    pub part_number: String,
    pub description: String,
    pub classification: String,
    pub doc_id: Option<Uuid>,
    pub lifecycle_state: String,
    pub owner_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Soft-delete marker: `Some(_)` when the item is archived, `None` when live.
    pub archived_at: Option<DateTime<Utc>>,
    /// Display name (falling back to email) of the user in `owner_id`.
    pub owner_name: Option<String>,
    /// `committed_at` of the head (max seq) file version.
    pub modified_at: Option<DateTime<Utc>>,
    /// Display name (falling back to email) of the head version's author.
    pub modified_by: Option<String>,
    /// Label of the production revision released last for the item, if any. Preliminary releases
    /// are left out.
    pub latest_revision: Option<String>,
    /// Display name (falling back to email) of the user holding a live lock.
    pub locked_by: Option<String>,
    /// Seq of the head (max seq) file version, if any.
    pub head_version_seq: Option<i32>,
    /// Major version of the head file version (bumped only on "save as new version").
    pub head_version: Option<i32>,
    /// Per-save revision of the head file version within its major version.
    pub head_revision: Option<i32>,
    /// Filename recorded on the item's file, if a file exists.
    pub filename: Option<String>,
    /// MIME type recorded at check-in, if a file exists.
    pub mime_type: Option<String>,
    /// True when the item has a `sheet_metal_specs` row (it is a sheet-metal part).
    pub sheet_metal: Option<bool>,
    /// Material of the item's sheet-metal spec, if any.
    pub sheet_metal_material: Option<String>,
    /// Thickness in mm of the item's sheet-metal spec, if any.
    pub sheet_metal_thickness_mm: Option<f64>,
    /// True when the item's sheet-metal spec has a generated flat-pattern DXF.
    pub sheet_metal_flat_pattern: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct FileRecord {
    pub id: Uuid,
    pub item_id: Uuid,
    pub filename: String,
    pub mime_type: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Blob {
    pub id: Uuid,
    pub org_id: Uuid,
    pub sha256: String,
    pub size_bytes: i64,
    pub storage_key: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct FileVersion {
    pub id: Uuid,
    pub file_id: Uuid,
    /// Global monotonic per-save counter (head = max seq; used for stale-base checks).
    pub seq: i32,
    /// Major version, bumped only when the user checks in "as a new version".
    pub version: i32,
    /// Per-save revision within the major version (V2 - R5 = fifth save in version 2).
    pub revision: i32,
    pub blob_id: Uuid,
    pub author_id: Uuid,
    pub committed_at: DateTime<Utc>,
    pub commit_message: String,
    pub base_version_id: Option<Uuid>,
    pub native_format: String,
    pub measurements: Option<serde_json::Value>,
    /// SHA-256 hex of the rendered thumbnail PNG, set after `preview.render` succeeds.
    pub thumbnail_sha256: Option<String>,
    /// Byte size of the rendered thumbnail PNG.
    pub thumbnail_size_bytes: Option<i64>,
    /// Clear reason no thumbnail was produced (the CLI could not open or convert the
    /// file), or `None` while the preview is pending / deliberately skipped.
    #[serde(default)]
    pub thumbnail_error: Option<String>,
    /// SHA-256 hex of the exported 3D model (OBJ mesh), set after `preview.model`
    /// succeeds. Kept apart from `thumbnail_sha256`: model and thumbnail are
    /// separate deliverables with separate lifecycles.
    #[serde(default)]
    #[sqlx(default)]
    pub model_sha256: Option<String>,
    /// Byte size of the exported 3D model.
    #[serde(default)]
    #[sqlx(default)]
    pub model_size_bytes: Option<i64>,
    /// Format of the exported model (`obj` today; `gltf` when the CLI gains a writer).
    #[serde(default)]
    #[sqlx(default)]
    pub model_format: Option<String>,
    /// Clear reason no model was produced (the CLI could not open or export the
    /// file), or `None` while the export is pending / deliberately skipped.
    #[serde(default)]
    #[sqlx(default)]
    pub model_error: Option<String>,
}

/// A version with its blob's SHA-256 and byte size joined in, for listing and the portal.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct VersionDetail {
    pub id: Uuid,
    pub file_id: Uuid,
    pub seq: i32,
    pub version: i32,
    pub revision: i32,
    pub blob_id: Uuid,
    pub author_id: Uuid,
    pub committed_at: DateTime<Utc>,
    pub commit_message: String,
    pub base_version_id: Option<Uuid>,
    pub native_format: String,
    /// The `design.analyze` measurements (the JSON of the CLI's `eval`), when the worker stored
    /// them. Absent while there are none. `GET /items/paths` leaves them out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[sqlx(default)]
    pub measurements: Option<serde_json::Value>,
    pub sha256: String,
    pub size_bytes: i64,
    /// SHA-256 hex of the rendered thumbnail PNG, if one has been produced.
    pub thumbnail_sha256: Option<String>,
    /// Clear reason no thumbnail was produced (the CLI could not open or convert the
    /// file), if one has been recorded.
    #[serde(default)]
    pub thumbnail_error: Option<String>,
    /// SHA-256 hex of the exported 3D model (OBJ mesh), if the `preview.model`
    /// job stored one. The portal's 3D viewer loads it from
    /// `GET /versions/{id}/model`.
    #[serde(default)]
    #[sqlx(default)]
    pub model_sha256: Option<String>,
    /// Size of the exported model in bytes.
    #[serde(default)]
    #[sqlx(default)]
    pub model_size_bytes: Option<i64>,
    /// Format of the exported model (`obj` today).
    #[serde(default)]
    #[sqlx(default)]
    pub model_format: Option<String>,
    /// Clear reason no model was produced, if one has been recorded.
    #[serde(default)]
    #[sqlx(default)]
    pub model_error: Option<String>,
    /// SHA-256 hex of the converted STEP, if the `cad.convert` job stored one
    /// (Inventor, FreeCAD, Rhino, STEP and IGES files reopen from it).
    #[serde(default)]
    pub derived_step_sha256: Option<String>,
    /// Size of that converted STEP in bytes.
    #[serde(default)]
    pub derived_step_size_bytes: Option<i64>,
    #[serde(default)]
    pub derived_solidcraft_sha256: Option<String>,
    #[serde(default)]
    pub derived_solidcraft_size_bytes: Option<i64>,
    #[serde(default)]
    pub derived_solidcraft_error: Option<String>,
    #[serde(default)]
    pub derived_solidcraft_job_id: Option<Uuid>,
    /// MIME type of the item's file as recorded at check-in.
    pub mime_type: String,
    /// Version-specific filename (older clients can still use the item's file name).
    #[serde(default)]
    pub filename: String,
    /// Display name (falling back to email) of the version's author.
    pub author_name: String,
    /// The workstation that checked the version in. Null for older versions and for a check-in
    /// that named none.
    #[serde(default)]
    pub workstation: Option<String>,
    /// How many items this version uses (distinct items, from its references).
    #[serde(default)]
    pub reference_items: i64,
    /// How many files this version uses that the PDM does not hold (its unresolved references).
    #[serde(default)]
    pub unresolved_references: i64,
    /// Whether the client that made the version reported its references (`references_reported`):
    /// `false` for a portal upload or a design whose links did not read, `None` for a version made
    /// before the server recorded it.
    #[serde(default)]
    #[sqlx(default)]
    pub references_reported: Option<bool>,
}

/// The most versions one check-in may list as used.
pub const MAX_VERSION_REFERENCES: usize = 5000;

/// The most times one version may use another version.
pub const MAX_REFERENCE_OCCURRENCES: i32 = 1_000_000;

/// The kinds a reference may have. A reference with no kind is a `model`.
pub const VERSION_REFERENCE_KINDS: [&str; 3] = ["model", "assembly", "drawing"];

/// One version that a check-in uses: the version, how many times, and the kind of use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionReference {
    pub version_id: Uuid,
    pub occurrences: i32,
    pub kind: String,
    /// The uses of each BOM type other than `normal`. The rest of the occurrences are `normal`.
    pub bom_types: BomTypeCounts,
}

/// Checks the references of one check-in before anything is written. A version is given once. At
/// most [`MAX_VERSION_REFERENCES`] are allowed. Each count is from 1 to
/// [`MAX_REFERENCE_OCCURRENCES`], and each kind is one of [`VERSION_REFERENCE_KINDS`].
pub fn validate_version_references(references: &[VersionReference]) -> Result<(), PdmError> {
    if references.len() > MAX_VERSION_REFERENCES {
        return Err(PdmError::Validation(format!(
            "a version can use at most {MAX_VERSION_REFERENCES} versions"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for r in references {
        if !(1..=MAX_REFERENCE_OCCURRENCES).contains(&r.occurrences) {
            return Err(PdmError::Validation(format!(
                "reference to version {}: occurrences must be from 1 to {MAX_REFERENCE_OCCURRENCES}",
                r.version_id
            )));
        }
        if !VERSION_REFERENCE_KINDS.contains(&r.kind.as_str()) {
            return Err(PdmError::Validation(format!(
                "reference to version {}: kind must be model, assembly or drawing",
                r.version_id
            )));
        }
        if !seen.insert(r.version_id) {
            return Err(PdmError::Validation(format!(
                "version {} is referenced twice; give it once with its occurrences",
                r.version_id
            )));
        }
    }
    Ok(())
}

/// One file that a check-in uses but the PDM does not hold (`unresolved_references`). `name` is
/// the reference as the file holds it, `occurrences` and `kind` as for [`VersionReference`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UnresolvedReference {
    pub name: String,
    #[serde(default = "default_occurrences")]
    pub occurrences: i32,
    #[serde(default = "default_reference_kind")]
    pub kind: String,
    /// The uses of each BOM type other than `normal`. The rest of the occurrences are `normal`.
    #[serde(default)]
    pub bom_types: BomTypeCounts,
}

fn default_occurrences() -> i32 {
    1
}

fn default_reference_kind() -> String {
    "model".to_string()
}

/// The most characters in one unresolved reference name.
pub const MAX_UNRESOLVED_REFERENCE_NAME: usize = 1024;

/// Checks the unresolved references of one check-in before anything is written. Each name is 1 to
/// [`MAX_UNRESOLVED_REFERENCE_NAME`] characters, with no control character, and a name is given
/// once. Each count and kind follow the rules of [`validate_version_references`].
pub fn validate_unresolved_references(references: &[UnresolvedReference]) -> Result<(), PdmError> {
    let mut seen = std::collections::HashSet::new();
    for r in references {
        let len = r.name.chars().count();
        if !(1..=MAX_UNRESOLVED_REFERENCE_NAME).contains(&len) {
            return Err(PdmError::Validation(format!(
                "an unresolved reference name must be from 1 to {MAX_UNRESOLVED_REFERENCE_NAME} characters"
            )));
        }
        if r.name.chars().any(char::is_control) {
            return Err(PdmError::Validation(
                "an unresolved reference name has a control character".into(),
            ));
        }
        if !(1..=MAX_REFERENCE_OCCURRENCES).contains(&r.occurrences) {
            return Err(PdmError::Validation(format!(
                "unresolved reference {}: occurrences must be from 1 to {MAX_REFERENCE_OCCURRENCES}",
                r.name
            )));
        }
        if !VERSION_REFERENCE_KINDS.contains(&r.kind.as_str()) {
            return Err(PdmError::Validation(format!(
                "unresolved reference {}: kind must be model, assembly or drawing",
                r.name
            )));
        }
        if !seen.insert(r.name.as_str()) {
            return Err(PdmError::Validation(format!(
                "unresolved reference {} is given twice; give it once with its occurrences",
                r.name
            )));
        }
    }
    Ok(())
}

/// Checks that the references and the unresolved references of one check-in are at most
/// [`MAX_VERSION_REFERENCES`] together.
pub fn check_reference_total(references: usize, unresolved: usize) -> Result<(), PdmError> {
    if references + unresolved > MAX_VERSION_REFERENCES {
        return Err(PdmError::Validation(format!(
            "a version can use at most {MAX_VERSION_REFERENCES} references and unresolved references together"
        )));
    }
    Ok(())
}

/// File extensions `solidcraft-cli convert` reads (lower case): the B-rep CAD formats the PDM's
/// `cad.convert` job restates as STEP on check-in.
pub const CAD_CONVERT_EXTS: [&str; 8] =
    ["ipt", "iam", "fcstd", "3dm", "step", "stp", "igs", "iges"];

/// Does this file name (any case) end in one of [`CAD_CONVERT_EXTS`]?
pub fn is_cad_convert_path(name: &str) -> bool {
    std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| CAD_CONVERT_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

// ── Preview planning ─────────────────────────────────────────────────────

/// File extensions the headless CLI opens directly (lower case): native designs,
/// STEP/IGES, FreeCAD/Rhino/Inventor (read through cadmpeg) and meshes.
/// `snapshot` (and `eval`) take these as-is.
pub const PREVIEW_DIRECT_EXTS: [&str; 17] = [
    "sc",
    "solvecraft",
    "solidcraft",
    "json",
    "step",
    "stp",
    "igs",
    "iges",
    "fcstd",
    "3dm",
    "ipt",
    "iam",
    "3mf",
    "stl",
    "obj",
    "glb",
    "gltf",
];

/// B-rep CAD extensions the CLI *may* restate as STEP through `convert` (lower case):
/// the commercial formats SolidCraft reads natively or is gaining (SolidWorks, CATIA,
/// NX, Pro/E, ACIS, …). A file with one of these gets a best-effort preview: the CLI
/// tries it directly, falls back to converting it to STEP, and if neither works the
/// version records why instead of showing an empty preview.
pub const PREVIEW_CONVERT_EXTS: [&str; 15] = [
    "sldprt", "sldasm", "slddrw", "cgr", "prt", "x_t", "f3d", "sat", "sab", "smt", "smb", "idw",
    "ipj", "jt", "wrl",
];

/// What the `preview.render` job should do with a checked-in file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewPlan {
    /// The CLI opens the file directly: `snapshot` (and `eval`) it as-is.
    Direct,
    /// The CLI may read the file as B-rep CAD: restate it as STEP through `convert`
    /// first, then `snapshot` the STEP.
    Convert,
    /// Not a CAD file the CLI reads (documents, drawings, images, no extension, …):
    /// leave a clean "no preview" state.
    Skip,
}

/// Choose a [`PreviewPlan`] from a file name (extension, any case).
pub fn preview_plan(filename: &str) -> PreviewPlan {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if ext.is_empty() {
        return PreviewPlan::Skip;
    }
    if PREVIEW_DIRECT_EXTS.contains(&ext.as_str()) {
        return PreviewPlan::Direct;
    }
    if PREVIEW_CONVERT_EXTS.contains(&ext.as_str()) {
        return PreviewPlan::Convert;
    }
    PreviewPlan::Skip
}

/// Feature-timeline types the SolidCraft engine reports for sheet-metal
/// features (`solidcraft-cli eval` `timeline[].type`). A design whose
/// timeline carries any of these was built with sheet-metal tools, so the
/// PDM can flag its item as a sheet-metal part on its own.
pub const SHEET_METAL_FEATURE_TYPES: &[&str] = &[
    "BaseFlangeFeature",
    "ContourFlangeFeature",
    "EdgeFlangeFeature",
    "PathFlangeFeature",
    "HemFeature",
    "PerforateFeature",
    "FoldFeature",
    "UnfoldFeature",
    "RefoldFeature",
    "ConvertToSheetMetalFeature",
    "CoilFeature",
];

/// True when `solvecraft-cli eval` measurements JSON contains a sheet-metal
/// feature in the design's timeline. Imported B-rep files (STEP and the like)
/// carry only a `BaseFeature` timeline and are never flagged by this.
pub fn measurements_have_sheet_metal_features(measurements: &serde_json::Value) -> bool {
    measurements
        .get("timeline")
        .and_then(|t| t.as_array())
        .is_some_and(|timeline| {
            timeline.iter().any(|f| {
                f.get("type")
                    .and_then(|t| t.as_str())
                    .is_some_and(|t| SHEET_METAL_FEATURE_TYPES.contains(&t))
            })
        })
}

/// File extensions Dutchman (the dutchman-cad/dutchman release) decodes into a
/// SolidCraft `.sc` design, keeping editable feature history where it maps
/// (lower case): Fusion, Inventor, SolidWorks, FreeCAD, CATIA, Rhino,
/// Creo View, ACIS, STEP and Onshape bundles.
pub const DUTCHMAN_EXTS: [&str; 17] = [
    "f3d",
    "f3z",
    "ipt",
    "iam",
    "sldprt",
    "sldasm",
    "fcstd",
    "catpart",
    "pvz",
    "3dm",
    "sat",
    "sab",
    "smt",
    "smb",
    "step",
    "stp",
    "onshape-bundle",
];

/// Dutchman settings: which release channel to convert with (server-wide, set by a host
/// admin) and which conversion options to pass to the CLI (per organization).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DutchmanSettings {
    /// Release channel: `latest` (newest stable), `nightly`, or a pinned tag
    /// such as `v0.2.9` / `onshape-preview-2`.
    pub channel: String,
    /// `fast` | `standard` | `full`.
    pub preset: String,
    /// `smart` | `last-shown` | `first-placed`.
    pub part_positions: String,
    /// Verify a rebuilt feature history in the SolidCraft CLI.
    pub verify: bool,
    /// Wall-clock limit for one conversion in seconds; `0` = the worker default.
    pub timeout_secs: u64,
    /// `dutchman onshape fetch --max-calls`; `0` = the default of 200.
    pub onshape_max_calls: u32,
}

impl Default for DutchmanSettings {
    fn default() -> Self {
        Self {
            channel: "latest".into(),
            preset: "standard".into(),
            part_positions: "smart".into(),
            verify: true,
            timeout_secs: 0,
            onshape_max_calls: 0,
        }
    }
}

/// The org's saved defaults for the laser-nest create panel. Every field is
/// optional so a partial set pre-fills only what was saved.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NestDefaults {
    /// Unit of measure for the sheet/part dimensional fields ("in" | "mm").
    #[serde(default)]
    pub units: Option<String>,
    #[serde(default)]
    pub length: Option<f64>,
    #[serde(default)]
    pub width: Option<f64>,
    #[serde(default)]
    pub margin: Option<f64>,
    #[serde(default)]
    pub spacing_x: Option<f64>,
    #[serde(default)]
    pub spacing_y: Option<f64>,
    #[serde(default)]
    pub grain_direction: Option<String>,
    #[serde(default)]
    pub nesting_corner: Option<String>,
    #[serde(default)]
    pub guillotine: Option<bool>,
    #[serde(default)]
    pub add_part_labels: Option<bool>,
    #[serde(default)]
    pub part_unit: Option<String>,
    #[serde(default)]
    pub nest_in_cutouts: Option<bool>,
    /// Keep router layers (OUTLINE, THROUGH, DEPTH_<mm>) for this org's flat patterns and nests.
    #[serde(default)]
    pub router_layers: Option<bool>,
    /// Shop values for the sheet's mounting (hold-down) holes, saved as `mountHoles`: a JSON
    /// table with camelCase keys (`holeDiameter`, `screwHeadDiameter`, `outsideToolDiameter`,
    /// `safetyMargin`, `edgeMargin`, `targetSpacing`, `minHoles`, `maxHoles`, mm / counts).
    /// When set and the nest keeps router layers, each sheet's DXF gets a `MOUNT` layer of holes
    /// placed clear of every part's outside cut. Absent: no mounting holes are placed.
    /// Double-`Option` so a save can say "clear the saved values" (`Some(None)`) apart from
    /// "leave them alone" (`None`).
    #[serde(default)]
    pub mount_holes: Option<Option<serde_json::Value>>,
}

/// Parses a boolean environment flag the way PDM reads switches: `1`, `true`,
/// `yes` or `on` (exact, after trimming) are on; anything else is off.
pub fn env_flag_set(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
}

/// Whether router layers apply to a flat pattern or a nest: on when the
/// process sets `PDM_ROUTER_LAYERS`, or when the job's org turned them on in
/// its nest defaults. One implementation for every reader — the worker that
/// generates and the API that checks recorded outputs against today's setting
/// — so the two can never drift apart on the parsing. The worker and the API
/// must see the same environment: the server runs the worker in-process by
/// default; a dedicated worker container has to get the same
/// `PDM_ROUTER_LAYERS` as the API.
pub fn router_layers_enabled(env_router_layers: bool, org: Option<&NestDefaults>) -> bool {
    env_router_layers || org.and_then(|d| d.router_layers) == Some(true)
}

impl DutchmanSettings {
    /// Reject values the CLI would refuse or the update logic cannot reason about.
    pub fn validate(&self) -> Result<(), PdmError> {
        let ok_channel = self.channel == "latest"
            || self.channel == "nightly"
            || (4..=40).contains(&self.channel.len())
                && self.channel.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-')
                })
                && self
                    .channel
                    .bytes()
                    .any(|b| b.is_ascii_digit() || b == b'n');
        if !ok_channel {
            return Err(PdmError::BadRequest(
                "dutchman channel must be 'latest', 'nightly' or a release tag (v0.2.9, onshape-preview-2)".into(),
            ));
        }
        match self.preset.as_str() {
            "fast" | "standard" | "full" => {}
            _ => {
                return Err(PdmError::BadRequest(
                    "dutchman preset must be fast, standard or full".into(),
                ));
            }
        }
        match self.part_positions.as_str() {
            "smart" | "last-shown" | "first-placed" => {}
            _ => {
                return Err(PdmError::BadRequest(
                    "dutchman part_positions must be smart, last-shown or first-placed".into(),
                ));
            }
        }
        if self.timeout_secs > 0 && !(60..=7200).contains(&self.timeout_secs) {
            return Err(PdmError::BadRequest(
                "dutchman timeout_secs must be 0 or between 60 and 7200".into(),
            ));
        }
        if self.onshape_max_calls != 0 && !(10..=10000).contains(&self.onshape_max_calls) {
            return Err(PdmError::BadRequest(
                "dutchman onshape_max_calls must be 0 or between 10 and 10000".into(),
            ));
        }
        Ok(())
    }

    /// `--max-calls` for `dutchman onshape fetch` (0 stores the default of 200).
    pub fn onshape_call_budget(&self) -> u32 {
        if self.onshape_max_calls == 0 {
            200
        } else {
            self.onshape_max_calls
        }
    }
}

/// Mesh extensions the SolidCraft CLI restates into a design (lower case); meshes
/// carry no history, so Dutchman does not handle them.
pub const MESH_EXTS: [&str; 5] = ["stl", "obj", "3mf", "glb", "gltf"];

/// Which converter turns a checked-in file into a native `.sc` artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScConverter {
    /// Dutchman: decodes native CAD into a SolidCraft design with feature history.
    Dutchman,
    /// The SolidCraft CLI: restates meshes and IGES into a design (geometry only).
    SolidcraftCli,
}

/// Pick the converter from a file name (extension, any case): Dutchman for the
/// native formats it decodes, the SolidCraft CLI for the rest it admits.
pub fn sc_converter(filename: &str) -> Option<ScConverter> {
    let ext = std::path::Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if DUTCHMAN_EXTS.contains(&ext.as_str()) {
        return Some(ScConverter::Dutchman);
    }
    if CAD_CONVERT_EXTS.contains(&ext.as_str()) || MESH_EXTS.contains(&ext.as_str()) {
        return Some(ScConverter::SolidcraftCli);
    }
    None
}

/// Formats admitted for conversion into a native `.sc` artifact. Scripts and
/// existing native designs are deliberately not offered as CAD conversions.
pub fn can_convert_to_solidcraft(filename: &str) -> bool {
    sc_converter(filename).is_some()
}

/// A safe downloadable name, retaining the source version in the derived file.
pub fn solidcraft_artifact_filename(filename: &str, seq: i32) -> String {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or("design");
    let stem = std::path::Path::new(base)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("design");
    let safe: String = stem
        .chars()
        .take(120)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' ' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.trim_matches([' ', '.']);
    format!(
        "{}-v{seq}.sc",
        if safe.is_empty() { "design" } else { safe }
    )
}

pub fn version_filename(filename: &str, native_format: &str) -> String {
    if !native_format.is_empty()
        && native_format.len() <= 16
        && native_format.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        std::path::Path::new(filename)
            .with_extension(native_format.to_ascii_lowercase())
            .to_string_lossy()
            .into_owned()
    } else {
        filename.to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct FileRevision {
    pub id: Uuid,
    pub item_id: Uuid,
    pub label: String,
    pub version_id: Uuid,
    pub released_by: Option<Uuid>,
    pub released_at: DateTime<Utc>,
    pub release_note: String,
    pub scheme: String,
    /// The item's part number, description and properties at the release. None for a release made
    /// before snapshots.
    pub snapshot: Option<serde_json::Value>,
    /// "production" or "preliminary" (see `revision::ReleaseKind`). Releases made before preliminary
    /// releases are production releases.
    pub kind: String,
    /// The approval request this release came from, when an approval made it. `None` for a direct
    /// release that needed no approval.
    pub approval_request_id: Option<Uuid>,
    /// When the release recorded its BOM. None for a release made before BOMs.
    #[serde(default)]
    #[sqlx(default)]
    pub bom_recorded_at: Option<DateTime<Utc>>,
    /// "release" at the release, or "made_later". None when no BOM was recorded.
    #[serde(default)]
    #[sqlx(default)]
    pub bom_source: Option<String>,
}

/// One line of a BOM. It is a release line, or a line of the BOM of a version now. A resolved
/// line is a version the PDM holds. A name line is a file the PDM does not hold. The computed
/// fields are set when the line is read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct BomLine {
    /// The child item. None on a name line.
    pub child_item_id: Option<Uuid>,
    /// The pinned child version. None on a name line.
    pub child_version_id: Option<Uuid>,
    /// The `seq` of the pinned child version. None on a name line.
    pub version: Option<i32>,
    /// The name as the referencing file holds it. Set on a name line only.
    pub name: Option<String>,
    /// "model", "assembly" or "drawing".
    pub kind: String,
    /// How many times the child is used.
    pub occurrences: i32,
    /// The child's part number. Empty on a name line.
    pub part_number: String,
    /// The child's description. Empty on a name line.
    pub description: String,
    /// The child's release that the line shows. None when the child has no release.
    pub release_id: Option<Uuid>,
    /// The label of that release.
    pub release_label: Option<String>,
    /// "production" or "preliminary" for that release.
    pub release_kind: Option<String>,
    /// The label of the newest production release of the child, when it is newer than the pin.
    pub newer_release_label: Option<String>,
    /// The `seq` of the version of that newer release.
    pub newer_release_version: Option<i32>,
    /// True when the child version has its own references or name lines.
    pub has_children: bool,
    /// Whether the client that made the child version reported its references. None on a name line.
    pub references_reported: Option<bool>,
    /// True when the child item is obsolete.
    pub obsolete: bool,
    /// The flat quantity of the line. Set on a flat view only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[sqlx(default)]
    pub quantity: Option<i64>,
    /// The smallest level of the line. Set on a flat view only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[sqlx(default)]
    pub level: Option<i32>,
    /// The BOM type of the use. Every query that reads lines selects it.
    pub bom_type: BomType,
    /// True when the line is a row of the BOM. False for a reference, and for a phantom with no
    /// row. Not serialized. Every query that reads lines selects it.
    #[serde(skip)]
    pub counted: bool,
    /// Whether the child version has bodies of its own. None when the client did not say, or on a
    /// name line. Not serialized.
    #[serde(skip)]
    pub own_bodies: Option<bool>,
}

/// One warning of a BOM. `code` is `unresolved_reference`, `child_obsolete`, `child_unreleased`
/// or `child_preliminary`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BomWarning {
    pub code: String,
    pub child_item_id: Option<Uuid>,
    pub part_number: String,
    pub version: Option<i32>,
    pub name: Option<String>,
}

/// The totals of a BOM. `parts` counts the resolved model and assembly lines. `drawings` counts
/// the resolved drawing lines. `unresolved` counts the name lines of any kind. `warnings` counts
/// the warnings of [`bom_warnings`]. `not_counted` counts the lines that are not rows. All of
/// these count the counted rows only, except `not_counted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BomCounts {
    pub parts: usize,
    pub drawings: usize,
    pub unresolved: usize,
    pub warnings: usize,
    pub not_counted: usize,
}

/// The warnings of a BOM, in line order. Only lines of kind `model` or `assembly` give warnings.
/// A reference line gives no warning. A name line gives `unresolved_reference` and nothing else,
/// except that a reference name gives nothing. A resolved line gives `child_obsolete` when its
/// child is obsolete, then `child_unreleased` or `child_preliminary`. With `skip_purchased`, a
/// purchased line that is resolved gives neither `child_unreleased` nor `child_preliminary`. A
/// phantom that is not counted, and whose version has no known `own_bodies`, gives
/// `phantom_bodies_unknown`. No warning refuses a release.
pub fn bom_warnings(lines: &[BomLine], skip_purchased: bool) -> Vec<BomWarning> {
    let mut out = Vec::new();
    for line in lines {
        if line.kind != "model" && line.kind != "assembly" {
            continue;
        }
        if line.bom_type == BomType::Reference {
            continue;
        }
        if let Some(name) = &line.name {
            out.push(BomWarning {
                code: "unresolved_reference".to_string(),
                child_item_id: None,
                part_number: String::new(),
                version: None,
                name: Some(name.clone()),
            });
            continue;
        }
        let mut codes = Vec::new();
        if line.obsolete {
            codes.push("child_obsolete");
        }
        let skip = skip_purchased && line.bom_type == BomType::Purchased;
        if !skip {
            if line.release_id.is_none() {
                codes.push("child_unreleased");
            } else if line.release_kind.as_deref() == Some("preliminary") {
                codes.push("child_preliminary");
            }
        }
        if !line.counted && line.bom_type == BomType::Phantom && line.own_bodies.is_none() {
            codes.push("phantom_bodies_unknown");
        }
        for code in codes {
            out.push(BomWarning {
                code: code.to_string(),
                child_item_id: line.child_item_id,
                part_number: line.part_number.clone(),
                version: line.version,
                name: None,
            });
        }
    }
    out
}

/// The totals of a BOM, with the warning count of [`bom_warnings`]. Only counted rows add to the
/// part, drawing and name totals. `not_counted` counts the other lines.
pub fn bom_counts(lines: &[BomLine], skip_purchased: bool) -> BomCounts {
    let mut counts = BomCounts {
        warnings: bom_warnings(lines, skip_purchased).len(),
        ..BomCounts::default()
    };
    for line in lines {
        if !line.counted {
            counts.not_counted += 1;
            continue;
        }
        match (line.name.is_some(), line.kind.as_str()) {
            (true, _) => counts.unresolved += 1,
            (false, "drawing") => counts.drawings += 1,
            (false, _) => counts.parts += 1,
        }
    }
    counts
}

/// One side of a BOM comparison: what the level 1 lines of one release say about one child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BomCompareSide {
    /// "model", "assembly" or "drawing".
    pub kind: String,
    /// The sum of the occurrences of the child's lines.
    pub quantity: i64,
    /// The sum of the occurrences of the child's lines for each BOM type, by its word.
    pub bom_types: std::collections::BTreeMap<String, i64>,
    /// The `seq` of each version of the child in the BOM, in order. Empty on a name line.
    pub versions: Vec<i32>,
    /// The label of the child's release that the line shows.
    pub release_label: Option<String>,
    /// "production" or "preliminary" for that release.
    pub release_kind: Option<String>,
}

/// One entry of a BOM comparison. `status` is "added", "removed", "changed" or "same". `changes`
/// lists the fields that differ, in this order: "kind", "quantity", "version", "release",
/// "bom_type".
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BomCompareEntry {
    pub child_item_id: Option<Uuid>,
    pub name: Option<String>,
    /// The child's part number. The side b value when the entry is in b, else the side a value.
    pub part_number: String,
    /// The child's description, with the same rule as `part_number`.
    pub description: String,
    pub status: String,
    pub changes: Vec<String>,
    pub a: Option<BomCompareSide>,
    pub b: Option<BomCompareSide>,
}

/// The key that matches the lines of two BOMs: the child item and whether the line is a drawing,
/// or the name of a line without an item.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum BomCompareKey {
    /// A resolved line: the child item, and whether the line is a `drawing` line. A drawing never
    /// counts as a quantity, so a part line and a drawing line of one item are two entries.
    Item(Uuid, bool),
    Name(String),
}

/// The lines of one side that share a key. The part number and the description come from the line
/// of the highest version. So do the kind and the release.
struct BomCompareGroup {
    part_number: String,
    description: String,
    side: BomCompareSide,
}

/// Groups the lines of one BOM by key. The quantity sums the occurrences. The versions are sorted
/// and listed once. A line with a higher version than the one kept takes its place.
fn bom_compare_groups(
    lines: &[BomLine],
) -> std::collections::BTreeMap<BomCompareKey, BomCompareGroup> {
    let mut groups: std::collections::BTreeMap<BomCompareKey, BomCompareGroup> =
        std::collections::BTreeMap::new();
    for line in lines.iter().filter(|line| line.counted) {
        let key = match line.child_item_id {
            Some(id) => BomCompareKey::Item(id, line.kind == "drawing"),
            None => BomCompareKey::Name(line.name.clone().unwrap_or_default()),
        };
        let group = groups.entry(key).or_insert_with(|| BomCompareGroup {
            part_number: line.part_number.clone(),
            description: line.description.clone(),
            side: BomCompareSide {
                kind: line.kind.clone(),
                quantity: 0,
                bom_types: std::collections::BTreeMap::new(),
                versions: Vec::new(),
                release_label: line.release_label.clone(),
                release_kind: line.release_kind.clone(),
            },
        });
        group.side.quantity += i64::from(line.occurrences);
        *group.side.bom_types.entry(line.bom_type.as_str().to_string()).or_insert(0) +=
            i64::from(line.occurrences);
        if let Some(seq) = line.version {
            let is_newest = group.side.versions.iter().all(|v| *v < seq);
            if is_newest {
                group.part_number = line.part_number.clone();
                group.description = line.description.clone();
                group.side.kind = line.kind.clone();
                group.side.release_label = line.release_label.clone();
                group.side.release_kind = line.release_kind.clone();
            }
            if !group.side.versions.contains(&seq) {
                group.side.versions.push(seq);
            }
        }
    }
    for group in groups.values_mut() {
        group.side.versions.sort_unstable();
    }
    groups
}

/// The fields that differ between two sides of one child, in the order of `BomCompareEntry`.
fn bom_compare_changes(a: &BomCompareSide, b: &BomCompareSide) -> Vec<String> {
    let mut changes = Vec::new();
    if a.kind != b.kind {
        changes.push("kind".to_string());
    }
    if a.quantity != b.quantity {
        changes.push("quantity".to_string());
    }
    if a.versions != b.versions {
        changes.push("version".to_string());
    }
    if a.release_label != b.release_label || a.release_kind != b.release_kind {
        changes.push("release".to_string());
    }
    let set_differs = a.bom_types.keys().ne(b.bom_types.keys());
    let split_differs = a.quantity == b.quantity && a.bom_types != b.bom_types;
    if set_differs || split_differs {
        changes.push("bom_type".to_string());
    }
    changes
}

/// The order of a comparison entry: changed, added, removed, then same.
fn bom_compare_rank(status: &str) -> u8 {
    match status {
        "changed" => 0,
        "added" => 1,
        "removed" => 2,
        _ => 3,
    }
}

/// The text that orders the entries of one status: the part number, or the name of a name line.
fn bom_compare_sort_text(entry: &BomCompareEntry) -> &str {
    if entry.part_number.is_empty() {
        entry.name.as_deref().unwrap_or("")
    } else {
        &entry.part_number
    }
}

/// Compares the level 1 lines of two releases of one item. Lines match by the child item, or by
/// the name of a name line, so a version change is one changed entry. A child in both with no
/// change is "same". A child only in `b` is "added", and only in `a` is "removed". The entries
/// come in the order changed, added, removed, then same. Each group sorts by part number, or by
/// name for a name line.
pub fn bom_compare(a: &[BomLine], b: &[BomLine]) -> Vec<BomCompareEntry> {
    let groups_a = bom_compare_groups(a);
    let groups_b = bom_compare_groups(b);
    let mut keys: Vec<&BomCompareKey> = groups_a.keys().chain(groups_b.keys()).collect();
    keys.sort();
    keys.dedup();
    let mut entries = Vec::new();
    for key in keys {
        let ga = groups_a.get(key);
        let gb = groups_b.get(key);
        let (status, changes) = match (ga, gb) {
            (Some(x), Some(y)) => {
                let changes = bom_compare_changes(&x.side, &y.side);
                let status = if changes.is_empty() { "same" } else { "changed" };
                (status, changes)
            }
            (None, Some(_)) => ("added", Vec::new()),
            (Some(_), None) => ("removed", Vec::new()),
            (None, None) => continue,
        };
        let shown = gb.or(ga);
        let (child_item_id, name) = match key {
            BomCompareKey::Item(id, _) => (Some(*id), None),
            BomCompareKey::Name(text) => (None, Some(text.clone())),
        };
        entries.push(BomCompareEntry {
            child_item_id,
            name,
            part_number: shown.map(|g| g.part_number.clone()).unwrap_or_default(),
            description: shown.map(|g| g.description.clone()).unwrap_or_default(),
            status: status.to_string(),
            changes,
            a: ga.map(|g| g.side.clone()),
            b: gb.map(|g| g.side.clone()),
        });
    }
    entries.sort_by(|x, y| {
        (bom_compare_rank(&x.status), bom_compare_sort_text(x))
            .cmp(&(bom_compare_rank(&y.status), bom_compare_sort_text(y)))
    });
    entries
}

/// The most levels that a BOM walk follows. A reference at level 33 is refused.
pub const MAX_BOM_LEVELS: usize = 32;
/// The most entries in a flat BOM. A longer list is refused.
pub const MAX_FLAT_BOM_LINES: usize = 20_000;

/// One reference of a version, read for a BOM walk. A resolved reference sets `child_item_id` and
/// `child_version_id`. A name that the PDM does not hold sets `name` only.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BomEdge {
    /// The version that holds the reference.
    pub from: Uuid,
    /// The child item. None on a name.
    pub child_item_id: Option<Uuid>,
    /// The pinned child version. None on a name.
    pub child_version_id: Option<Uuid>,
    /// The name of a file that the PDM does not hold. None on a resolved reference.
    pub name: Option<String>,
    /// "model", "assembly" or "drawing".
    pub kind: String,
    /// How many times the child is used.
    pub occurrences: i32,
    /// The BOM type of this part of the uses. A use with two types gives two edges.
    pub bom_type: BomType,
    /// Whether the child version has bodies of its own. None when the client did not say, or on a
    /// name.
    pub own_bodies: Option<bool>,
}

/// Why a flat BOM walk is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BomWalkError {
    TooDeep,
    Overflow,
    TooLarge,
}

impl BomWalkError {
    /// The `reason` of the 400 answer.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::TooDeep => "bom_too_deep",
            Self::Overflow => "bom_overflow",
            Self::TooLarge => "bom_too_large",
        }
    }

    /// The message of the 400 answer, in plain words.
    pub fn message(&self) -> String {
        match self {
            Self::TooDeep => format!(
                "The BOM has more than {MAX_BOM_LEVELS} levels. Read the BOM one level at a time."
            ),
            Self::Overflow => "A flat quantity in the BOM is too large to count.".to_string(),
            Self::TooLarge => format!(
                "The flat BOM has more than {MAX_FLAT_BOM_LINES} lines. Read the BOM one level at a time."
            ),
        }
    }
}

/// One CSV cell, as RFC 4180 says. A value with a comma, a quote, a CR or a LF is quoted, and
/// each quote in it is doubled. A value that starts with `=`, `+`, `-`, `@`, a tab or a CR gets a
/// leading `'`, so that a spreadsheet does not run it as a formula.
pub fn csv_cell(value: &str) -> String {
    let guarded = match value.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r') => format!("'{value}"),
        _ => value.to_string(),
    };
    if guarded.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// One CSV row: the cells, joined by commas and ended by CRLF. The cells must already be made by
/// [`csv_cell`].
pub fn csv_row(cells: &[String]) -> String {
    let mut row = cells.join(",");
    row.push_str("\r\n");
    row
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct FileLock {
    pub id: Uuid,
    pub item_id: Uuid,
    pub user_id: Uuid,
    pub workstation: String,
    /// The optional session id of the holder ("" when the request named none).
    pub session: String,
    pub base_version_id: Option<Uuid>,
    pub acquired_at: DateTime<Utc>,
    pub lease_expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct AuditEvent {
    pub id: i64,
    pub org_id: Uuid,
    pub actor_id: Option<Uuid>,
    pub agent_id: String,
    pub action: String,
    pub object_type: String,
    pub object_id: Option<Uuid>,
    pub detail: Option<serde_json::Value>,
    pub at: DateTime<Utc>,
}

/// A comment on an item (web workspace discussion).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ItemComment {
    pub id: Uuid,
    pub item_id: Uuid,
    pub user_id: Uuid,
    /// Display name (falling back to email) of the commenting user.
    pub author_name: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

// ── Manufacturing registry (Machines & Tools) ────────────────────────────

/// A machine in the manufacturing registry (Machines & Tools).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Machine {
    pub id: Uuid,
    pub org_id: Uuid,
    pub name: String,
    pub kind: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub controller: Option<String>,
    pub capabilities: Option<serde_json::Value>,
    pub work_envelope: Option<serde_json::Value>,
    pub axes: Vec<String>,
    pub materials: Vec<String>,
    pub maintenance_status: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// A post-processor (G-code / dialect generator) targeting a machine kind.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PostProcessor {
    pub id: Uuid,
    pub org_id: Uuid,
    pub name: String,
    pub version: Option<String>,
    pub dialect: Option<String>,
    pub machine_kind: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// A reusable tool in the tool library.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Tool {
    pub id: Uuid,
    pub org_id: Uuid,
    pub name: String,
    pub kind: String,
    /// General: free-text description.
    pub description: Option<String>,
    /// General: tool vendor.
    pub vendor: Option<String>,
    /// General: vendor part number.
    pub part_number: Option<String>,
    /// General: link (vendor page, datasheet, ...).
    pub link: Option<String>,
    /// Cutter: measurement system for the geometry values.
    pub units: String,
    /// Cutter: rotation direction.
    pub rotation: String,
    /// Cutter: number of flutes / cutting edges.
    pub flutes: Option<i32>,
    /// Cutter: the tool's own material (carbide, HSS, ...).
    pub tool_material: Option<String>,
    /// Post processor: the tool number assigned on the machine.
    pub tool_number: Option<i32>,
    /// Cutter: geometry specific to the tool kind.
    pub dimensions: Option<serde_json::Value>,
    pub cutting_params: Option<serde_json::Value>,
    pub material_compatibility: Vec<String>,
    pub inventory: i32,
    pub tool_life: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

/// A cutting-data set (speeds + feedrates) for a tool, scoped to a material and
/// a required finish. All values are in the tool's units.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ToolCuttingData {
    pub id: Uuid,
    pub tool_id: Uuid,
    pub label: Option<String>,
    pub material: Option<String>,
    pub finish: Option<String>,
    pub spindle_speed: Option<f64>,
    pub surface_speed: Option<f64>,
    pub ramp_spindle_speed: Option<f64>,
    pub cutting_feedrate: Option<f64>,
    pub feed_per_tooth: Option<f64>,
    pub lead_in_feedrate: Option<f64>,
    pub lead_out_feedrate: Option<f64>,
    pub transition_feedrate: Option<f64>,
    pub ramp_feedrate: Option<f64>,
    pub ramp_angle: Option<f64>,
    pub plunge_feedrate: Option<f64>,
    pub plunge_feed_per_rev: Option<f64>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A document attached to a tool (datasheet, drawing, vendor page file, ...).
/// The bytes live in a content-addressed blob.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ToolDocument {
    pub id: Uuid,
    pub tool_id: Uuid,
    pub filename: String,
    pub blob_id: Uuid,
    pub size_bytes: i64,
    pub content_type: Option<String>,
    pub created_at: DateTime<Utc>,
}

// ── Manufacturing execution chain (Part → Setup → CAM → NC → Job → Inspection) ──

/// A manufacturing setup: the link between a part revision and its stock/workholding/WCS.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct MfgSetup {
    pub id: Uuid,
    pub org_id: Uuid,
    pub item_id: Uuid,
    pub file_version_id: Option<Uuid>,
    pub name: String,
    pub stock: Option<serde_json::Value>,
    pub workholding: Option<String>,
    pub wcs: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// A CAM project (toolpaths + tool selection) built from a setup.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct CamProject {
    pub id: Uuid,
    pub org_id: Uuid,
    pub mfg_setup_id: Uuid,
    pub name: String,
    pub source: Option<String>,
    pub tool_ids: Vec<Uuid>,
    pub toolpaths: Option<serde_json::Value>,
    pub feeds_speeds: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
    /// The CAM client that made the project's programs, and its version.
    pub generator: Option<String>,
    pub generator_version: Option<String>,
}

/// An NC program (G-code). Pins the exact source CAD revision, setup, machine and
/// post-processor version used to produce it (data integrity).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct NcProgram {
    pub id: Uuid,
    pub org_id: Uuid,
    pub item_id: Uuid,
    pub file_version_id: Option<Uuid>,
    pub mfg_setup_id: Option<Uuid>,
    pub cam_project_id: Option<Uuid>,
    pub machine_id: Option<Uuid>,
    pub post_processor_id: Option<Uuid>,
    pub post_processor_version: Option<String>,
    pub gcode_sha256: Option<String>,
    /// The file name for the G-code download. NULL when none was given.
    pub file_name: Option<String>,
    pub simulation_result: Option<serde_json::Value>,
    pub released: bool,
    pub released_at: Option<DateTime<Utc>>,
    /// TRUE when the source design changed after this NC program was created.
    pub outdated: bool,
    pub created_at: DateTime<Utc>,
    /// The CAM client that wrote the program. NULL when none was given.
    pub generator: Option<String>,
    /// The version of the generator. NULL when none was given.
    pub generator_version: Option<String>,
    /// Messages the generator raised for this program. Empty when none.
    pub warnings: Vec<String>,
    /// The checks the generator ran on this program: one object with `name`, `passed` and
    /// `detail` for each. Empty when none.
    pub checks: serde_json::Value,
    /// How many checks did not pass. A release needs an acknowledge when this is more than 0.
    pub failed_checks: i32,
    /// The user who recorded the program. NULL when none or the user was removed.
    pub created_by: Option<Uuid>,
    #[serde(default)]
    pub router_sheet: Option<serde_json::Value>,
}

/// A production job: machining a released NC program on a machine.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ProductionJob {
    pub id: Uuid,
    pub org_id: Uuid,
    pub nc_program_id: Uuid,
    pub item_id: Option<Uuid>,
    pub machine_id: Option<Uuid>,
    pub status: String,
    pub operator: Option<String>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// An inspection result against a production job.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct InspectionRecord {
    pub id: Uuid,
    pub org_id: Uuid,
    pub production_job_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub passed: Option<bool>,
    pub notes: Option<String>,
    pub measured: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

/// A 3D print job (STL/3MF on a printer).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PrintJob {
    pub id: Uuid,
    pub org_id: Uuid,
    pub item_id: Uuid,
    pub file_version_id: Option<Uuid>,
    pub printer_id: Option<Uuid>,
    pub material: Option<String>,
    pub slicer_profile: Option<String>,
    pub orientation: Option<String>,
    pub supports: bool,
    pub layer_height_mm: Option<f64>,
    pub estimated_minutes: Option<i32>,
    pub machine_file_sha: Option<String>,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

/// Sheet-metal manufacturing spec for a part.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SheetMetalSpec {
    pub id: Uuid,
    pub org_id: Uuid,
    pub item_id: Uuid,
    pub file_version_id: Option<Uuid>,
    pub material: Option<String>,
    pub thickness_mm: Option<f64>,
    pub bend_radius_mm: Option<f64>,
    pub k_factor: Option<f64>,
    pub bend_table: Option<serde_json::Value>,
    pub flat_pattern_sha: Option<String>,
    pub cutting_operation: Option<String>,
    pub forming_operation: Option<String>,
    pub created_at: DateTime<Utc>,
}

// ── Laser nesting (Sparrow integration) ──────────────────────────────────

/// One layer of a nest part's flat pattern and the role the part line gives it
/// on the nest. A part line's `layer_roles` is a plan over the file's layers:
/// every layer named there has exactly one role; layers it does not name fall
/// back to the name-based detection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NestLayerRole {
    /// The layer name exactly as it appears in the DXF (case is kept).
    pub layer: String,
    /// "cut" | "blind" | "mark" | "ignore" ([`Self::ROLE_*`]).
    pub role: String,
    /// The blind depth in mm, present for `role == "blind"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth_mm: Option<f64>,
}

impl NestLayerRole {
    pub const ROLE_CUT: &'static str = "cut";
    pub const ROLE_BLIND: &'static str = "blind";
    pub const ROLE_MARK: &'static str = "mark";
    pub const ROLE_IGNORE: &'static str = "ignore";

    /// Well-formed: a known role, and a blind role with a positive finite depth.
    pub fn is_valid(&self) -> bool {
        match self.role.as_str() {
            Self::ROLE_CUT | Self::ROLE_MARK | Self::ROLE_IGNORE => true,
            Self::ROLE_BLIND => self
                .depth_mm
                .is_some_and(|d| d.is_finite() && d > 0.0),
            _ => false,
        }
    }
}

/// An immutable, revision-bound flat-pattern DXF: the exact CAD version,
/// generator and units a DXF was produced from.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct FlatPatternArtifact {
    pub id: Uuid,
    pub org_id: Uuid,
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub sha256: String,
    pub size_bytes: i64,
    /// 'generated' | 'uploaded' | 'version'
    pub source_kind: String,
    pub generator: String,
    /// 'mm' | 'inch' | 'unknown'
    pub unit: String,
    pub notes: String,
    pub created_at: DateTime<Utc>,
}

/// One generated file in an item's outputs folder (issue #86): the exact
/// source version and the inputs the generator saw, with the tool that made
/// it. Rows are append-only — regenerating adds a row for the current head
/// version, so an output whose source version was released keeps its own row
/// and stays pinned to that release. Staleness and tamper state are computed
/// when outputs are read, never stored here.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ItemOutput {
    pub id: Uuid,
    pub org_id: Uuid,
    pub item_id: Uuid,
    /// 'flat_pattern_dxf' | 'step' | 'pdf' ([`Self::KIND_*`]).
    pub kind: String,
    pub sha256: String,
    pub size_bytes: i64,
    /// The exact file version the output was generated from.
    pub source_version_id: Uuid,
    /// 'generated' (the server made it) | 'uploaded' (a person attached it).
    pub origin: String,
    pub generator: String,
    /// The inputs the generator saw, snapshotted at generation time.
    pub inputs: serde_json::Value,
    /// The release this PDF belongs to, null for an output that is not a release PDF.
    pub revision_id: Option<Uuid>,
    /// The drawing's id inside its file, for a release PDF.
    pub drawing: Option<String>,
    pub created_at: DateTime<Utc>,
}

impl ItemOutput {
    pub const KIND_FLAT_PATTERN_DXF: &'static str = "flat_pattern_dxf";
    pub const KIND_STEP: &'static str = "step";
    pub const KIND_PDF: &'static str = "pdf";
    /// The `inputs` key that holds the texts about a changed body, a subset of the texts under
    /// [`pdm_solidcraft_rebuilt::REBUILT_KEY`]. A text about a sketch only is not in this list.
    pub const INPUT_REBUILT_BODIES: &'static str = "rebuilt_bodies";

    /// The kind's human-readable name.
    pub fn kind_label(kind: &str) -> &'static str {
        match kind {
            Self::KIND_FLAT_PATTERN_DXF => "Flat pattern (DXF)",
            Self::KIND_STEP => "STEP model",
            Self::KIND_PDF => "PDF drawing",
            _ => "Output",
        }
    }

    /// The file name a download of this output gets: the part number (with
    /// the characters a file name cannot hold replaced) plus the kind's
    /// usual suffix.
    pub fn download_name(part_number: &str, kind: &str) -> String {
        let clean: String = part_number
            .chars()
            .map(|c| {
                if matches!(c, '/' | '\\' | ':') {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let suffix = match kind {
            Self::KIND_FLAT_PATTERN_DXF => "-flat.dxf",
            Self::KIND_STEP => ".step",
            Self::KIND_PDF => ".pdf",
            _ => ".bin",
        };
        format!("{clean}{suffix}")
    }

    /// The file name of a release PDF: the part number, the release label and
    /// the drawing name, each cleaned as [`Self::download_name`] cleans the part
    /// number. A quote or a control character becomes `_` too, because the name
    /// goes in a quoted `Content-Disposition` header. An empty drawing name
    /// leaves out its part and its dash.
    pub fn release_download_name(part_number: &str, label: &str, drawing_name: &str) -> String {
        let clean = |text: &str| -> String {
            text.chars()
                .map(|c| {
                    if matches!(c, '/' | '\\' | ':' | '"') || c.is_control() {
                        '_'
                    } else {
                        c
                    }
                })
                .collect()
        };
        let mut name = format!("{}-{}", clean(part_number), clean(label));
        if !drawing_name.is_empty() {
            name.push('-');
            name.push_str(&clean(drawing_name));
        }
        format!("{name}.pdf")
    }
}

/// The texts that SolidCraft wrote when it rebuilt a design with another body shape, read from
/// the `inputs` of a flat-pattern output. The first list holds all of SolidCraft's texts, in
/// order. The second holds only the texts about a changed body. A key that is absent, or not an
/// array, gives an empty list. Items that are not strings are left out.
pub fn rebuilt_texts(inputs: &serde_json::Value) -> (Vec<String>, Vec<String>) {
    let read = |key: &str| -> Vec<String> {
        inputs
            .get(key)
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    };
    (
        read(pdm_solidcraft_rebuilt::REBUILT_KEY),
        read(ItemOutput::INPUT_REBUILT_BODIES),
    )
}

#[cfg(test)]
mod rebuilt_texts_tests {
    use super::{ItemOutput, rebuilt_texts};
    use serde_json::json;

    #[test]
    fn both_keys_give_their_texts_in_order() {
        let inputs = json!({
            "rebuilt_differently": ["Panel came out differently", "Sketch moved"],
            "rebuilt_bodies": ["Panel came out differently"],
        });
        let (all, bodies) = rebuilt_texts(&inputs);
        assert_eq!(all, vec!["Panel came out differently", "Sketch moved"]);
        assert_eq!(bodies, vec!["Panel came out differently"]);
    }

    #[test]
    fn no_keys_give_empty_lists() {
        let (all, bodies) = rebuilt_texts(&json!({ "drawing": { "name": "a" } }));
        assert!(all.is_empty());
        assert!(bodies.is_empty());
        let (all, bodies) = rebuilt_texts(&json!({}));
        assert!(all.is_empty() && bodies.is_empty());
    }

    #[test]
    fn a_key_that_is_not_an_array_gives_an_empty_list() {
        let inputs = json!({
            "rebuilt_differently": "one text",
            "rebuilt_bodies": { "0": "x" },
        });
        let (all, bodies) = rebuilt_texts(&inputs);
        assert!(all.is_empty());
        assert!(bodies.is_empty());
    }

    #[test]
    fn items_that_are_not_strings_are_left_out() {
        let inputs = json!({
            "rebuilt_differently": ["kept", 3, null, { "x": 1 }, "also kept"],
            "rebuilt_bodies": [null, "kept"],
        });
        let (all, bodies) = rebuilt_texts(&inputs);
        assert_eq!(all, vec!["kept", "also kept"]);
        assert_eq!(bodies, vec!["kept"]);
    }

    #[test]
    fn the_bodies_key_name_is_fixed() {
        assert_eq!(ItemOutput::INPUT_REBUILT_BODIES, "rebuilt_bodies");
    }
}

/// The state of a release's PDFs, from the newest `drawing.pdf` job of the release (its status,
/// `None` when no job was ever queued) and the number of release PDFs it has.
/// `pending` while the job is queued or running, `failed` when it died or failed, `ready` when
/// the release has PDFs and no job is open, and `none` when it has no PDFs and no job is open.
/// A cancelled job counts as ended, so it gives `ready` or `none` like a done job.
pub fn release_drawings_state(job_status: Option<&str>, count: i64) -> &'static str {
    match job_status {
        Some("queued") | Some("running") => "pending",
        Some("dead") | Some("failed") => "failed",
        None | Some("done") | Some("cancelled") => {
            if count > 0 {
                "ready"
            } else {
                "none"
            }
        }
        Some(_) => "pending",
    }
}

#[cfg(test)]
mod release_drawings_state_tests {
    use super::release_drawings_state;

    #[test]
    fn a_queued_or_running_job_is_pending() {
        assert_eq!(release_drawings_state(Some("queued"), 0), "pending");
        assert_eq!(release_drawings_state(Some("running"), 3), "pending");
    }

    #[test]
    fn a_dead_or_failed_job_is_failed() {
        assert_eq!(release_drawings_state(Some("dead"), 0), "failed");
        assert_eq!(release_drawings_state(Some("failed"), 2), "failed");
    }

    #[test]
    fn a_done_job_or_no_job_is_ready_with_pdfs_and_none_without() {
        assert_eq!(release_drawings_state(Some("done"), 1), "ready");
        assert_eq!(release_drawings_state(Some("done"), 0), "none");
        assert_eq!(release_drawings_state(None, 2), "ready");
        assert_eq!(release_drawings_state(None, 0), "none");
    }

    #[test]
    fn a_cancelled_job_is_ended_with_pdfs_and_without() {
        assert_eq!(release_drawings_state(Some("cancelled"), 1), "ready");
        assert_eq!(release_drawings_state(Some("cancelled"), 0), "none");
    }

    #[test]
    fn any_other_status_is_pending() {
        assert_eq!(release_drawings_state(Some("stuck_unknown_status"), 0), "pending");
        assert_eq!(release_drawings_state(Some(""), 5), "pending");
    }
}

#[cfg(test)]
mod release_download_name_tests {
    use super::ItemOutput;

    #[test]
    fn a_release_pdf_name_has_the_part_label_and_drawing() {
        assert_eq!(
            ItemOutput::release_download_name("PD-100", "A", "Bracket"),
            "PD-100-A-Bracket.pdf"
        );
    }

    #[test]
    fn an_empty_drawing_name_leaves_out_its_part_and_dash() {
        assert_eq!(ItemOutput::release_download_name("PD-100", "A", ""), "PD-100-A.pdf");
    }

    #[test]
    fn slashes_backslashes_and_colons_in_names_become_underscores() {
        assert_eq!(
            ItemOutput::release_download_name("PD/1\\2:3", "P1", "Side:A/B"),
            "PD_1_2_3-P1-Side_A_B.pdf"
        );
    }

    #[test]
    fn a_quote_or_a_newline_in_the_drawing_name_becomes_an_underscore() {
        assert_eq!(
            ItemOutput::release_download_name("PD-100", "A", "Say \"hi\"\r\nNow"),
            "PD-100-A-Say _hi___Now.pdf"
        );
    }
}

/// One sheet-size definition within a nesting run. The worker works through
/// definitions in order, filling each up to its quantity.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SheetDef {
    pub width_mm: f64,
    pub length_mm: f64,
    /// How many physical sheets of this size to use; `None` = as many as needed.
    pub quantity: Option<i32>,
}

/// A laser nesting run (settings snapshot + status).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LaserNest {
    pub id: Uuid,
    pub org_id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    /// 'queued' | 'running' | 'completed' | 'failed' | 'cancelled'
    pub status: String,
    pub machine_id: Option<Uuid>,
    pub material: Option<String>,
    pub thickness_mm: Option<f64>,
    pub stock_width_mm: f64,
    pub stock_height_mm: f64,
    pub edge_margin_mm: f64,
    pub part_gap_mm: f64,
    /// Horizontal (x-axis) spacing between parts, mm.
    pub spacing_x_mm: f64,
    /// Vertical (y-axis) spacing between parts, mm.
    pub spacing_y_mm: f64,
    /// Sheet grain direction: "along_length" | "along_width" | "any".
    pub grain_direction: String,
    /// Which corner the fill starts from.
    pub nesting_corner: String,
    /// Nesting origin offset from the stock lower-left corner, mm.
    pub origin_x_mm: f64,
    pub origin_y_mm: f64,
    /// Reference gap between sheets (mm), for the manifest/package.
    pub sheet_sheet_distance_mm: f64,
    /// Request a guillotine-cuttable layout.
    pub guillotine: bool,
    /// Draw part labels on the sheet DXF + preview.
    pub add_part_labels: bool,
    pub fill_direction: String,
    pub auto_sheet_origins: bool,
    pub fill_all_sheets: bool,
    pub optimized_pairs: bool,
    /// Pull remaining copies into the cut-outs of already-placed parts.
    pub nest_in_cutouts: bool,
    /// Sheet-size definitions in order; empty = single legacy stock size.
    pub sheet_defs: sqlx::types::Json<Vec<SheetDef>>,
    pub chord_tol_mm: f64,
    pub join_tol_mm: f64,
    /// Default source unit for parts whose DXF declares no `$INSUNITS`
    /// ("mm" | "in" | "inch").
    pub default_part_unit: String,
    pub allowed_rotations: sqlx::types::Json<Vec<f64>>,
    pub time_budget_sec: i32,
    pub attempt_limit_sec: i32,
    pub max_sheets: i32,
    pub seed: Option<i64>,
    pub solver_version: Option<String>,
    pub engine_build: Option<String>,
    pub job_id: Option<Uuid>,
    pub error: Option<String>,
    pub manifest_sha: Option<String>,
    pub stale: bool,
    pub stale_reason: Option<String>,
    pub parent_nest_id: Option<Uuid>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// One part in a nest (exact source snapshot + quantity).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LaserNestPart {
    pub id: Uuid,
    pub nest_id: Uuid,
    pub org_id: Uuid,
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub artifact_id: Option<Uuid>,
    pub dxf_sha: String,
    pub dxf_size: i64,
    pub part_number: String,
    pub revision_label: Option<String>,
    pub quantity: i32,
    pub layer_cut: String,
    pub layers_mark: sqlx::types::Json<Vec<String>>,
    /// The part line's layer-role plan; `None` for runs created without one
    /// (auto detection or the legacy `layer_cut` / `layers_mark`).
    pub layer_roles: Option<sqlx::types::Json<Vec<NestLayerRole>>>,
    pub unit: String,
    /// This line uses a mirror of the original geometry.
    pub mirror: bool,
    /// The solver may flip copies of this line.
    pub allow_mirror: bool,
    /// Part grain preference: "along_length" | "along_width" | "any".
    pub part_grain: String,
    /// Stable line order (the part_index used by placements).
    pub ordinal: i32,
    /// Rotation increment in degrees (90 => 0/90/180/270, 45 => 8, 180 => 0/180).
    pub step_angle: f64,
    /// Nesting priority (lower number placed first).
    pub priority: i32,
    /// Part label drawn when the nest has add_part_labels on.
    pub label: String,
    /// Nest by the part's bounding box instead of its outline.
    pub use_bounding_box: bool,
    /// Request common-edge alignment.
    pub common_edge: bool,
    pub min_qty: i32,
    /// Filler copies on top of `quantity`, placed only where the sheets have space left.
    pub filler_qty: i32,
    /// A filler part: not demand. `quantity` is the most copies placed in leftover space.
    pub filler: bool,
}

/// A nest part whose flat pattern SolidCraft made from a design that it rebuilt with another
/// body shape than the one saved in it. The texts are SolidCraft's.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RebuiltNestPart {
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub part_number: String,
    pub rebuilt_differently: Vec<String>,
    pub rebuilt_bodies: Vec<String>,
}

/// A produced sheet and its output blobs.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LaserNestSheet {
    pub id: Uuid,
    pub nest_id: Uuid,
    pub org_id: Uuid,
    pub sheet_index: i32,
    pub dxf_sha: Option<String>,
    pub dxf_size: Option<i64>,
    pub preview_sha: Option<String>,
    pub strip_width_mm: Option<f64>,
    pub utilization: Option<f64>,
    pub solver_input_sha: Option<String>,
    pub solver_output_sha: Option<String>,
    pub placed_count: i32,
}

/// One placed copy and its rigid transform (stock coordinates).
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LaserNestPlacement {
    pub id: Uuid,
    pub sheet_id: Uuid,
    pub nest_id: Uuid,
    pub org_id: Uuid,
    pub part_index: i32,
    pub copy_index: i32,
    pub item_id: Uuid,
    pub file_version_id: Uuid,
    pub reflected: bool,
    pub rotation_deg: f64,
    pub tx: f64,
    pub ty: f64,
    /// The part/copy/hole this seats in, when placed inside a cut-out.
    pub host_part_index: Option<i32>,
    pub host_copy_index: Option<i32>,
    pub host_hole_index: Option<i32>,
}

/// A nest with its parts, sheets and placements (the detail endpoint).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LaserNestDetail {
    pub nest: LaserNest,
    pub parts: Vec<LaserNestPart>,
    pub sheets: Vec<LaserNestSheet>,
    pub placements: Vec<LaserNestPlacement>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Job {
    pub id: Uuid,
    pub org_id: Uuid,
    pub kind: String,
    pub payload: serde_json::Value,
    pub status: String,
    pub attempts: i32,
    pub max_attempts: i32,
    pub last_error: String,
    pub created_at: DateTime<Utc>,
    /// 0–100 while the worker knows how far the task is. Null when it does not
    /// (a queued task, or a running task with no stage yet).
    pub progress: Option<i16>,
    /// Short stage shown beside the progress bar ("Solving layout").
    pub progress_note: String,
    /// Set while a running job's end request waits for the worker to kill its
    /// work; cleared when the job settles to `cancelled`.
    pub cancel_requested: bool,
    /// Who runs the job: `server` (the worker) or `agent` (a desktop agent).
    #[serde(default)]
    #[sqlx(default)]
    pub runner: String,
    /// The agent pool that may claim an agent job. Empty for server jobs.
    #[serde(default)]
    #[sqlx(default)]
    pub pool: String,
    /// When a running agent job's lease ends, unless the agent renews it.
    #[serde(default)]
    #[sqlx(default)]
    pub lease_until: Option<DateTime<Utc>>,
    /// The user who queued an agent job.
    #[serde(default)]
    #[sqlx(default)]
    pub requested_by: Option<Uuid>,
    /// The user whose agent claimed an agent job.
    #[serde(default)]
    #[sqlx(default)]
    pub claimed_by: Option<Uuid>,
    /// What the agent reported on success, as a JSON object.
    #[serde(default)]
    #[sqlx(default)]
    pub result: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Property {
    pub id: Uuid,
    pub item_id: Uuid,
    pub prop_key: String,
    pub value_type: String,
    pub value: serde_json::Value,
    pub computed: bool,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Material {
    pub id: Uuid,
    pub org_id: Uuid,
    pub name: String,
    pub density: Option<f64>,
}

/// A sheet-metal standard: one row of the organization's reusable library of
/// material x thickness -> bend properties (90-degree air bend). Per-item
/// `SheetMetalSpec`s reference these by material name and thickness.
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct SheetMaterialStandard {
    pub id: Uuid,
    pub org_id: Uuid,
    pub material_group: String,
    pub material: String,
    pub thickness_mm: f64,
    pub thickness_gauge: Option<String>,
    pub density_g_cm3: Option<f64>,
    pub min_bend_radius_mm: Option<f64>,
    pub k_factor: Option<f64>,
    pub bend_deduction_mm: Option<f64>,
    pub bend_allowance_mm: Option<f64>,
    pub notes: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct PartNumberPrefix {
    pub id: Uuid,
    pub org_id: Uuid,
    pub category: String,
    pub prefix: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

// ── Lifecycle state machine entities ─────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LifecycleDefinition {
    pub id: Uuid,
    pub org_id: Uuid,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LifecycleState {
    pub id: Uuid,
    pub definition_id: Uuid,
    pub name: String,
    pub is_released: bool,
    pub is_terminal: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct LifecycleTransition {
    pub id: Uuid,
    pub definition_id: Uuid,
    pub from_state: Option<Uuid>,
    pub to_state: Uuid,
}

// ── Approval entities ────────────────────────────────────────────────────

/// An approval request routes one item to one or more assignees. `assignees`
/// is decoded from the `assignees` JSONB column by the repository layer, so
/// this struct is hand-mapped rather than derived from a raw row.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: Uuid,
    pub org_id: Uuid,
    pub item_id: Option<Uuid>,
    pub requested_by: Option<Uuid>,
    pub status: String,
    pub assignees: Vec<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ApprovalDecision {
    pub id: Uuid,
    pub request_id: Uuid,
    pub user_id: Option<Uuid>,
    pub decision: String,
    pub comment: String,
    pub decided_at: DateTime<Utc>,
}

/// Summary of an approval request with the denormalized fields the inbox UI
/// needs (part number, requester name, decoded assignees).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequestSummary {
    pub id: Uuid,
    pub item_id: Option<Uuid>,
    pub item_part_number: Option<String>,
    pub requested_by: Option<Uuid>,
    pub requested_by_name: Option<String>,
    pub assignees: Vec<Uuid>,
    pub status: String,
    pub created_at: DateTime<Utc>,
    /// The values that approving the request releases. None for a request made before
    /// snapshots.
    pub release_snapshot: Option<serde_json::Value>,
    /// The documents that approving the request pins, captured when the request was made
    /// (issue #83): one entry per document of the part at the head version the request saw.
    /// None for a request made before part documents, or with no release.
    pub release_documents: Option<serde_json::Value>,
    /// The kind of release that approving the request makes: "production" or "preliminary".
    pub release_kind: String,
}

// ── Event outbox ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct IntegrationOutbox {
    pub id: Uuid,
    pub org_id: Uuid,
    pub kind: String,
    pub payload: serde_json::Value,
    pub status: String,
    pub attempts: i32,
    pub sent_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

// ── Part numbering ───────────────────────────────────────────────────────

/// Generate a part number like "DT-000001" from a prefix and sequence.
pub fn generate_part_number(prefix: &str, seq: i64) -> String {
    format!("{prefix}-{seq:06}")
}

/// Resolve the part-number prefix for a category: the configured prefix if one
/// exists, otherwise the category itself (so an unconfigured category still
/// yields a stable prefix).
pub fn prefix_for_category(prefixes: &[PartNumberPrefix], category: &str) -> String {
    prefixes
        .iter()
        .find(|p| p.category.eq_ignore_ascii_case(category))
        .map(|p| p.prefix.clone())
        .unwrap_or_else(|| category.to_string())
}

// ── Versioning rules ─────────────────────────────────────────────────────

/// Validate that a check-in's base version is consistent with the current head.
///
/// - `None, None` → first version ever, OK.
/// - `Some(b), Some(h)` → must be equal, otherwise stale.
/// - `None, Some(_)`  → client claims no base but head exists → stale.
/// - `Some(_), None`  → client has a base but no head yet (shouldn't happen) → OK.
pub fn validate_checkin(base_seq: Option<i32>, head_seq: Option<i32>) -> Result<(), PdmError> {
    match (base_seq, head_seq) {
        (None, None) => Ok(()),
        (Some(b), Some(h)) => {
            if b == h {
                Ok(())
            } else {
                Err(PdmError::conflict_because(
                    "stale_base",
                    format!("stale base version {b}, current head is {h}"),
                ))
            }
        }
        (None, Some(h)) => Err(PdmError::conflict_because(
            "stale_base",
            format!("no base version supplied but head is {h}"),
        )),
        (Some(_), None) => Ok(()),
    }
}

/// The longest workstation or session id a lease keeps, in characters.
pub const LEASE_TEXT_MAX: usize = 200;

/// A workstation or session id as a lease keeps it: trimmed, at most [`LEASE_TEXT_MAX`]
/// characters, and no control characters. A missing id is the empty string.
pub fn lease_text(value: Option<&str>, what: &str) -> Result<String, PdmError> {
    let text = value.unwrap_or("").trim();
    if text.chars().count() > LEASE_TEXT_MAX {
        return Err(PdmError::Validation(format!(
            "{what} is longer than {LEASE_TEXT_MAX} characters"
        )));
    }
    if text.chars().any(char::is_control) {
        return Err(PdmError::Validation(format!("{what} has a control character")));
    }
    Ok(text.to_string())
}

/// Whether a live lease belongs to this holder. The holder is the user, the workstation and the
/// session. The same user on another workstation or session is another holder.
pub fn lease_holder_matches(lock: &FileLock, user_id: Uuid, workstation: &str, session: &str) -> bool {
    lock.user_id == user_id && lock.workstation == workstation && lock.session == session
}

/// Whether a check-in may use a live lease. A request that names a workstation must come from the
/// holder. A request with no workstation (an old client) checks the user only.
pub fn checkin_allowed(
    lock: &FileLock,
    user_id: Uuid,
    workstation: Option<&str>,
    session: &str,
) -> bool {
    match workstation {
        Some(ws) => lease_holder_matches(lock, user_id, ws, session),
        None => lock.user_id == user_id,
    }
}

/// What undoing a check-out does, given the live lease on the item (if any).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoCheckout {
    /// No live lease: nothing to release, and that is not an error.
    NothingHeld,
    /// The holder releases its own lease.
    Release,
    /// The same user releases a lease from another workstation or session, or an admin releases
    /// anyone's lease. Only with `force`.
    ReleaseForced,
    /// Someone else holds the lease, and the request does not force.
    Refuse,
}

/// The rule for undoing a check-out. A request with a workstation releases from its own holder.
/// A request with no workstation releases when the lease is the caller's, as before. With `force`,
/// the same user may release from another workstation (a lost PC), and an admin may release anyone's
/// lease.
pub fn undo_checkout_decision(
    lock: Option<&FileLock>,
    user_id: Uuid,
    workstation: Option<&str>,
    session: &str,
    force: bool,
    is_admin: bool,
) -> UndoCheckout {
    let Some(lock) = lock else {
        return UndoCheckout::NothingHeld;
    };
    let holder = match workstation {
        Some(ws) => lease_holder_matches(lock, user_id, ws, session),
        None => lock.user_id == user_id,
    };
    if holder {
        UndoCheckout::Release
    } else if force && (lock.user_id == user_id || is_admin) {
        UndoCheckout::ReleaseForced
    } else {
        UndoCheckout::Refuse
    }
}

/// Default lock lease duration.
pub fn default_lease() -> chrono::Duration {
    chrono::Duration::hours(24)
}

/// Check whether a lock has expired.
pub fn lock_expired(lock: &FileLock, now: &DateTime<Utc>) -> bool {
    &lock.lease_expires_at < now
}

// ── Lifecycle states ─────────────────────────────────────────────────────

pub const LIFECYCLE_STATES: &[&str] = &["wip", "in_review", "approved", "released", "obsolete"];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_detail_measurements_only_when_stored() -> Result<(), serde_json::Error> {
        let mut detail: VersionDetail = serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "file_id": "00000000-0000-0000-0000-000000000002",
            "seq": 1,
            "version": 1,
            "revision": 1,
            "blob_id": "00000000-0000-0000-0000-000000000003",
            "author_id": "00000000-0000-0000-0000-000000000004",
            "committed_at": "2026-12-09T10:00:00Z",
            "commit_message": "",
            "base_version_id": null,
            "native_format": "step",
            "sha256": "00",
            "size_bytes": 2,
            "mime_type": "application/step",
            "author_name": "Test"
        }))?;
        assert!(detail.measurements.is_none());
        let value = serde_json::to_value(&detail)?;
        assert!(value.get("measurements").is_none());

        detail.measurements = Some(serde_json::json!({"body_count": 1}));
        let value = serde_json::to_value(&detail)?;
        assert_eq!(value["measurements"]["body_count"], 1);
        Ok(())
    }

    #[test]
    fn part_number_format() {
        assert_eq!(generate_part_number("BE", 1), "BE-000001");
        assert_eq!(generate_part_number("ASM", 42), "ASM-000042");
        assert_eq!(generate_part_number("MFG", 1000000), "MFG-1000000");
    }

    #[test]
    fn prefix_resolves_to_configured_or_falls_back_to_category() {
        fn mk(cat: &str, pre: &str) -> PartNumberPrefix {
            PartNumberPrefix {
                id: Uuid::new_v4(),
                org_id: Uuid::new_v4(),
                category: cat.into(),
                prefix: pre.into(),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        }
        let prefixes = vec![mk("Drain Tray", "DT"), mk("Glycol Unit", "GL")];
        assert_eq!(prefix_for_category(&prefixes, "Drain Tray"), "DT");
        assert_eq!(prefix_for_category(&prefixes, "glycol unit"), "GL"); // case-insensitive
        assert_eq!(
            prefix_for_category(&prefixes, "Shaft Accessory"),
            "Shaft Accessory"
        ); // unconfigured → itself
    }

    #[test]
    fn sheet_metal_detection_reads_the_timeline() {
        let sheet = serde_json::json!({
            "body_count": 1,
            "timeline": [
                {"type": "Sketch"},
                {"type": "BaseFlangeFeature"},
                {"type": "EdgeFlangeFeature"}
            ]
        });
        assert!(measurements_have_sheet_metal_features(&sheet));
        let solid = serde_json::json!({
            "body_count": 1,
            "timeline": [
                {"type": "Sketch"},
                {"type": "ExtrudeFeature"},
                {"type": "FilletFeature"}
            ]
        });
        assert!(!measurements_have_sheet_metal_features(&solid));
        let imported = serde_json::json!({ "timeline": [{"type": "BaseFeature"}] });
        assert!(!measurements_have_sheet_metal_features(&imported));
        let skipped =
            serde_json::json!({ "skipped": true, "reason": "solvecraft-cli not configured" });
        assert!(!measurements_have_sheet_metal_features(&skipped));
    }

    #[test]
    fn preview_plan_classifies_by_extension() {
        for name in [
            "native.SC",
            "part.solvecraft",
            "Part.SOLIDCRAFT",
            "script.json",
            "gear.step",
            "gear.stp",
            "surface.igs",
            "surface.IGES",
            "part.FCStd",
            "model.3dm",
            "bolt.ipt",
            "assy.IAM",
            "thing.3mf",
            "mesh.stl",
            "mesh.OBJ",
            "scene.glb",
            "scene.gltf",
        ] {
            assert_eq!(preview_plan(name), PreviewPlan::Direct, "{name}");
        }
        for name in [
            "part.sldprt",
            "assembly.SLDASM",
            "drawing.slddrw",
            "catia.cgr",
            "nx.prt",
            "parasolid.x_t",
            "f3dpart.f3d",
            "acis.sat",
            "inventor.idw",
            "view.ipj",
            "tess.jt",
        ] {
            assert_eq!(preview_plan(name), PreviewPlan::Convert, "{name}");
        }
        for name in [
            "sheet.pdf",
            "flat.dxf",
            "photo.png",
            "notes.txt",
            "noext",
            "",
            "a/b",
        ] {
            assert_eq!(preview_plan(name), PreviewPlan::Skip, "{name}");
        }
    }

    #[test]
    fn solidcraft_conversion_admission_and_names() {
        assert!(can_convert_to_solidcraft("plate.STEP"));
        assert!(can_convert_to_solidcraft("part.ipt"));
        assert!(can_convert_to_solidcraft("mesh.3mf"));
        // Dutchman's native formats: Fusion, SolidWorks, CATIA, Creo View, ACIS.
        for name in [
            "printer.f3d",
            "archive.F3Z",
            "bracket.sldprt",
            "machine.SLDASM",
            "housings.CATPart",
            "view.pvz",
            "acis.sat",
            "acis.sab",
            "acis.smt",
            "acis.smb",
        ] {
            assert!(can_convert_to_solidcraft(name), "{name}");
        }
        for name in [
            "already.sc",
            "script.json",
            "drawing.pdf",
            "image.png",
            "bad.step.exe",
        ] {
            assert!(!can_convert_to_solidcraft(name), "{name}");
        }
        assert_eq!(solidcraft_artifact_filename("plate.step", 3), "plate-v3.sc");
        assert_eq!(
            solidcraft_artifact_filename("C:\\parts\\plate.step", 1),
            "plate-v1.sc"
        );
        assert_eq!(version_filename("plate.step", "sc"), "plate.sc");
        assert_eq!(version_filename("plate.sc", "step"), "plate.step");
        let name = solidcraft_artifact_filename("../evil\r\n\".step", 2);
        assert!(!name.contains(['\r', '\n', '"', '/', '\\']));
    }

    #[test]
    fn converter_selection_prefers_dutchman() {
        for name in [
            "printer.f3d",
            "part.ipt",
            "assy.IAM",
            "block.FCStd",
            "model.3DM",
            "plate.STEP",
            "plate.stp",
            "bracket.sldprt",
            "casing.CATPart",
            "scan.pvz",
            "solid.sat",
            "intake.onshape-bundle",
        ] {
            assert_eq!(sc_converter(name), Some(ScConverter::Dutchman), "{name}");
        }
        // Geometry-only formats stay on the SolidCraft CLI.
        for name in [
            "mesh.stl",
            "mesh.OBJ",
            "thing.3mf",
            "scene.glb",
            "scene.gltf",
            "wire.igs",
            "wire.IGES",
        ] {
            assert_eq!(
                sc_converter(name),
                Some(ScConverter::SolidcraftCli),
                "{name}"
            );
        }
        for name in ["already.sc", "script.json", "drawing.pdf", "noext"] {
            assert_eq!(sc_converter(name), None, "{name}");
        }
    }

    #[test]
    fn dutchman_settings_defaults_and_validation() {
        let s = DutchmanSettings::default();
        assert!(s.validate().is_ok());
        assert_eq!(s.channel, "latest");
        assert_eq!(s.onshape_call_budget(), 200);

        let s = DutchmanSettings {
            channel: "onshape-preview-2".into(),
            preset: "full".into(),
            part_positions: "last-shown".into(),
            verify: false,
            timeout_secs: 900,
            onshape_max_calls: 500,
        };
        assert!(s.validate().is_ok());
        assert_eq!(s.onshape_call_budget(), 500);

        let long = "x".repeat(60);
        for channel in ["", "Latest", "v 0.2.9", "tags/nightly", long.as_str()] {
            let s = DutchmanSettings {
                channel: channel.into(),
                ..Default::default()
            };
            assert!(s.validate().is_err(), "{channel}");
        }
        let s = DutchmanSettings {
            preset: "turbo".into(),
            ..Default::default()
        };
        assert!(s.validate().is_err());
        let s = DutchmanSettings {
            timeout_secs: 30,
            ..Default::default()
        };
        assert!(s.validate().is_err());
        let s = DutchmanSettings {
            onshape_max_calls: 3,
            ..Default::default()
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn cad_convert_extensions() {
        for name in [
            "part.ipt",
            "assy.IAM",
            "block.FCStd",
            "block.3DM",
            "part.step",
            "part.stp",
            "part.igs",
            "part.IGES",
        ] {
            assert!(is_cad_convert_path(name), "{name}");
        }
        for name in [
            "part.stl",
            "part.3mf",
            "part.sldprt",
            "part.f3d",
            "part.dxf",
            "sheet.pdf",
            "nodot",
        ] {
            assert!(!is_cad_convert_path(name), "{name}");
        }
    }

    #[test]
    fn checkin_first_version() {
        assert!(validate_checkin(None, None).is_ok());
    }

    #[test]
    fn checkin_matching_base() {
        assert!(validate_checkin(Some(1), Some(1)).is_ok());
        assert!(validate_checkin(Some(5), Some(5)).is_ok());
    }

    #[test]
    fn checkin_stale_base() {
        assert!(matches!(
            validate_checkin(Some(1), Some(2)),
            Err(PdmError::ConflictBecause { reason: "stale_base", ref message }) if message.contains("stale")
        ));
    }

    #[test]
    fn checkin_no_base_with_head() {
        assert!(matches!(
            validate_checkin(None, Some(3)),
            Err(PdmError::ConflictBecause { reason: "stale_base", .. })
        ));
    }

    #[test]
    fn lock_expiry() {
        let now = Utc::now();
        let active = FileLock {
            id: Uuid::new_v4(),
            item_id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            workstation: String::new(),
            session: String::new(),
            base_version_id: None,
            acquired_at: now,
            lease_expires_at: now + chrono::Duration::hours(1),
        };
        assert!(!lock_expired(&active, &now));

        let expired = FileLock {
            lease_expires_at: now - chrono::Duration::seconds(1),
            ..active.clone()
        };
        assert!(lock_expired(&expired, &now));
    }

    fn lease_for(user: Uuid, workstation: &str, session: &str) -> FileLock {
        let now = Utc::now();
        FileLock {
            id: Uuid::new_v4(),
            item_id: Uuid::new_v4(),
            user_id: user,
            workstation: workstation.into(),
            session: session.into(),
            base_version_id: None,
            acquired_at: now,
            lease_expires_at: now + chrono::Duration::hours(1),
        }
    }

    #[test]
    fn lease_holder_is_user_workstation_and_session() {
        let ana = Uuid::new_v4();
        let bob = Uuid::new_v4();
        let lock = lease_for(ana, "WS-A", "s1");
        assert!(lease_holder_matches(&lock, ana, "WS-A", "s1"));
        assert!(!lease_holder_matches(&lock, ana, "WS-B", "s1"), "other workstation");
        assert!(!lease_holder_matches(&lock, ana, "WS-A", "s2"), "other session");
        assert!(!lease_holder_matches(&lock, bob, "WS-A", "s1"), "other user");
        // Check-in: a named workstation must match, a missing one checks the user only.
        assert!(checkin_allowed(&lock, ana, Some("WS-A"), "s1"));
        assert!(!checkin_allowed(&lock, ana, Some("WS-B"), "s1"));
        assert!(checkin_allowed(&lock, ana, None, ""));
        assert!(!checkin_allowed(&lock, bob, None, ""));
    }

    #[test]
    fn undo_decision_follows_the_holder_force_and_admin() {
        let ana = Uuid::new_v4();
        let bob = Uuid::new_v4();
        let lock = lease_for(ana, "WS-A", "s1");
        let undo = |user, ws: Option<&str>, session: &str, force, admin| {
            undo_checkout_decision(Some(&lock), user, ws, session, force, admin)
        };
        assert_eq!(undo(ana, Some("WS-A"), "s1", false, false), UndoCheckout::Release, "same holder");
        assert_eq!(undo(ana, Some("WS-B"), "", false, false), UndoCheckout::Refuse, "same user, other workstation");
        assert_eq!(undo(ana, Some("WS-A"), "s2", false, false), UndoCheckout::Refuse, "other session");
        assert_eq!(undo(bob, Some("WS-A"), "s1", false, false), UndoCheckout::Refuse, "other user");
        assert_eq!(undo(ana, Some("WS-B"), "", true, false), UndoCheckout::ReleaseForced, "same user with force");
        assert_eq!(undo(bob, Some("WS-B"), "", true, true), UndoCheckout::ReleaseForced, "admin with force");
        assert_eq!(undo(bob, Some("WS-B"), "", false, true), UndoCheckout::Refuse, "admin without force");
        assert_eq!(undo(ana, None, "", false, false), UndoCheckout::Release, "no workstation, same user");
        assert_eq!(undo(bob, None, "", false, false), UndoCheckout::Refuse, "no workstation, other user");
        assert_eq!(
            undo_checkout_decision(None, ana, Some("WS-A"), "", true, true),
            UndoCheckout::NothingHeld,
            "no live lease"
        );
    }

    #[test]
    fn lease_text_trims_and_refuses_long_or_control_text() {
        assert_eq!(lease_text(None, "workstation").ok().as_deref(), Some(""));
        assert_eq!(lease_text(Some("  PC-1 "), "workstation").ok().as_deref(), Some("PC-1"));
        assert!(lease_text(Some(&"x".repeat(201)), "workstation").is_err());
        assert!(lease_text(Some(&"x".repeat(200)), "workstation").is_ok());
        assert!(lease_text(Some("PC\u{7}1"), "workstation").is_err());
    }

    #[test]
    fn error_status_codes() {
        assert_eq!(PdmError::NotFound("x".into()).status_code(), 404);
        assert_eq!(PdmError::Conflict("x".into()).status_code(), 409);
        assert_eq!(PdmError::AuthFailed.status_code(), 401);
        assert_eq!(PdmError::SessionExpired.status_code(), 401);
        assert_eq!(PdmError::SessionExpired.code(), "session_expired");
        assert_eq!(PdmError::BadCredentials.status_code(), 401);
        assert_eq!(PdmError::Forbidden("x".into()).status_code(), 403);
        assert_eq!(PdmError::BadRequest("x".into()).status_code(), 400);
        assert_eq!(
            PdmError::IntegrityMismatch {
                expected: "a".into(),
                actual: "b".into()
            }
            .status_code(),
            422
        );
        assert_eq!(PdmError::Validation("x".into()).status_code(), 422);
        assert_eq!(PdmError::Db(sqlx::Error::RowNotFound).status_code(), 500);
        assert_eq!(PdmError::Storage("x".into()).status_code(), 502);
        assert_eq!(PdmError::Internal("x".into()).status_code(), 500);
    }

    /// The message of a refused value, or an empty string when it was accepted.
    fn refusal(result: Result<String, PdmError>) -> String {
        match result {
            Err(PdmError::Validation(msg)) => msg,
            Err(other) => format!("unexpected error: {other}"),
            Ok(_) => String::new(),
        }
    }

    /// The value of an accepted input, or `None` when it was refused.
    fn accepted(result: Result<String, PdmError>) -> Option<String> {
        result.ok()
    }

    #[test]
    fn external_system_is_trimmed_lowercased_and_checked() {
        assert_eq!(
            accepted(normalize_external_system(" CRM ")),
            Some("crm".into())
        );
        assert_eq!(
            accepted(normalize_external_system("erp.v2")),
            Some("erp.v2".into())
        );
        assert_eq!(
            accepted(normalize_external_system("3d-cloud_1")),
            Some("3d-cloud_1".into())
        );
        assert_eq!(
            accepted(normalize_external_system(&"a".repeat(40))),
            Some("a".repeat(40))
        );
        assert_eq!(
            refusal(normalize_external_system("   ")),
            "a system name is required"
        );
        assert_eq!(
            refusal(normalize_external_system(&"a".repeat(41))),
            "a system name is at most 40 characters"
        );
        for bad in ["bad system!", ".crm", "-crm", "_crm", "crm/x", "crm\u{e9}"] {
            assert_eq!(
                refusal(normalize_external_system(bad)),
                "a system name uses only lowercase letters, digits, dots, hyphens and \
                 underscores, and starts with a letter or a digit",
                "{bad}"
            );
        }
    }

    #[test]
    fn external_id_is_trimmed_case_kept_and_checked() {
        assert_eq!(
            accepted(normalize_external_id("  J-55 ")),
            Some("J-55".into())
        );
        assert_eq!(accepted(normalize_external_id("AbC")), Some("AbC".into()));
        assert_eq!(
            accepted(normalize_external_id(&"é".repeat(200))),
            Some("é".repeat(200))
        );
        assert_eq!(
            refusal(normalize_external_id(" \t ")),
            "an external ID is required"
        );
        assert_eq!(
            refusal(normalize_external_id(&"x".repeat(201))),
            "an external ID is at most 200 characters"
        );
        assert_eq!(
            refusal(normalize_external_id("12\n34")),
            "an external ID cannot contain control characters"
        );
    }

    #[test]
    fn external_id_limit_is_twenty() {
        assert_eq!(MAX_EXTERNAL_IDS_PER_PROJECT, 20);
    }
}

#[cfg(test)]
mod password_rule_tests {
    use super::*;

    fn rules(min_chars: usize, refuse_common: bool) -> PasswordRules {
        PasswordRules {
            min_chars,
            refuse_common,
        }
    }

    /// The refusal text, or "accepted" when the password passes.
    fn refusal(password: &str, rules: &PasswordRules, email: &str) -> String {
        password_problem(password, rules, email).unwrap_or_else(|| "accepted".to_string())
    }

    #[test]
    fn the_default_length_is_four_characters() {
        let r = PasswordRules::default();
        assert_eq!(r.min_chars, 4);
        assert!(!r.refuse_common);
        let short = refusal("abc", &r, "a@x.test");
        assert!(short.contains("at least 4"), "{short}");
        assert_eq!(password_problem("abcd", &r, "a@x.test"), None);
    }

    #[test]
    fn the_length_counts_characters_not_bytes() {
        let r = PasswordRules::default();
        assert_eq!(password_problem("ÄÖÜä", &r, "a@x.test"), None, "4 characters, 8 bytes");
        let three = refusal("ÄÖÜ", &r, "a@x.test");
        assert!(three.contains("at least 4"), "{three}");
    }

    #[test]
    fn a_longer_minimum_refuses_shorter_passwords() {
        let r = rules(8, false);
        assert_eq!(password_problem("correct horse", &r, "a@x.test"), None);
        let seven = refusal("ÄÖÜäöüß", &r, "a@x.test");
        assert!(seven.contains("at least 8"), "{seven}");
        assert_eq!(password_problem("ÄÖÜäöüßé", &r, "a@x.test"), None, "8 characters");
    }

    #[test]
    fn a_password_over_1024_characters_is_refused_under_any_rules() {
        let long = "x".repeat(1025);
        for r in [rules(4, false), rules(4, true)] {
            let msg = refusal(&long, &r, "a@x.test");
            assert!(msg.contains("longer"), "{msg}");
        }
        assert_eq!(password_problem(&"x".repeat(1024), &rules(4, false), "a@x.test"), None);
    }

    #[test]
    fn common_passwords_are_refused_only_when_refusing_common() {
        let on = rules(4, true);
        let off = rules(4, false);
        assert!(refusal("Password123", &on, "a@x.test").contains("most common"));
        assert_eq!(password_problem("Password123", &off, "a@x.test"), None);
    }

    #[test]
    fn the_email_and_its_name_part_are_refused_only_when_refusing_common() {
        let on = rules(4, true);
        let off = rules(4, false);
        let full = refusal("Floor@Scratch.test", &on, "floor@scratch.test");
        assert!(full.contains("email"), "{full}");
        let name = refusal("floorman", &on, "floorman@x.test");
        assert!(name.contains("email"), "{name}");
        assert_eq!(password_problem("floorman", &off, "floorman@x.test"), None);
        assert_eq!(password_problem("Floor@Scratch.test", &off, "floor@scratch.test"), None);
    }

    #[test]
    fn env_values_are_read_with_defaults_and_warnings() {
        let read = |vars: &[(&str, &str)]| {
            PasswordSettings::from_vars(|k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string()))
        };
        let (none, warn) = read(&[]);
        assert_eq!(none.rules, PasswordRules::default());
        assert!(!none.ends_sessions);
        assert_eq!(warn, None, "a missing value gives no warning");

        let (good, warn) = read(&[("PDM_PASSWORD_MIN_LENGTH", " 12 ")]);
        assert_eq!(good.rules.min_chars, 12);
        assert_eq!(warn, None);

        let (top, warn) = read(&[("PDM_PASSWORD_MIN_LENGTH", "1024")]);
        assert_eq!(top.rules.min_chars, 1024);
        assert_eq!(warn, None);

        for bad in ["abc", "", "3", "1025", "-8", "8.5"] {
            let (s, warn) = read(&[("PDM_PASSWORD_MIN_LENGTH", bad)]);
            assert_eq!(s.rules.min_chars, 4, "{bad}");
            assert!(warn.is_some(), "{bad} gives a warning");
        }

        let (flags, warn) = read(&[
            ("PDM_PASSWORD_REFUSE_COMMON", "true"),
            ("PDM_PASSWORD_ENDS_SESSIONS", "1"),
        ]);
        assert!(flags.rules.refuse_common);
        assert!(flags.ends_sessions);
        assert_eq!(warn, None);
        let (off, _) = read(&[("PDM_PASSWORD_REFUSE_COMMON", "yes"), ("PDM_PASSWORD_ENDS_SESSIONS", "0")]);
        assert!(!off.rules.refuse_common, "only 1 or true turns a flag on");
        assert!(!off.ends_sessions);
        let (upper, _) = read(&[("PDM_PASSWORD_REFUSE_COMMON", " TRUE "), ("PDM_PASSWORD_ENDS_SESSIONS", "True")]);
        assert!(upper.rules.refuse_common, "true in any case turns a flag on");
        assert!(upper.ends_sessions);
    }
}

#[cfg(test)]
mod version_reference_tests {
    use super::*;

    fn reference(version_id: Uuid, occurrences: i32, kind: &str) -> VersionReference {
        VersionReference {
            version_id,
            occurrences,
            kind: kind.to_string(),
            bom_types: BomTypeCounts::default(),
        }
    }

    #[test]
    fn a_list_of_distinct_versions_with_counts_and_kinds_passes() {
        let refs = vec![
            reference(Uuid::new_v4(), 2, "model"),
            reference(Uuid::new_v4(), 1, "drawing"),
            reference(Uuid::new_v4(), MAX_REFERENCE_OCCURRENCES, "assembly"),
        ];
        assert!(validate_version_references(&refs).is_ok());
        assert!(validate_version_references(&[]).is_ok());
    }

    #[test]
    fn a_repeated_version_is_refused() {
        let id = Uuid::new_v4();
        let refs = vec![reference(id, 1, "model"), reference(id, 2, "model")];
        assert!(matches!(validate_version_references(&refs), Err(PdmError::Validation(_))));
    }

    #[test]
    fn a_count_outside_one_to_a_million_is_refused() {
        let id = Uuid::new_v4();
        for n in [0, -1, MAX_REFERENCE_OCCURRENCES + 1] {
            let refs = vec![reference(id, n, "model")];
            assert!(matches!(validate_version_references(&refs), Err(PdmError::Validation(_))), "{n}");
        }
    }

    #[test]
    fn an_unknown_kind_is_refused() {
        let refs = vec![reference(Uuid::new_v4(), 1, "sketch")];
        assert!(matches!(validate_version_references(&refs), Err(PdmError::Validation(_))));
    }

    #[test]
    fn more_than_five_thousand_references_are_refused() {
        let refs: Vec<VersionReference> =
            (0..=MAX_VERSION_REFERENCES).map(|_| reference(Uuid::new_v4(), 1, "model")).collect();
        assert!(matches!(validate_version_references(&refs), Err(PdmError::Validation(_))));
        assert!(validate_version_references(&refs[..MAX_VERSION_REFERENCES]).is_ok());
    }
}

#[cfg(test)]
mod unresolved_reference_tests {
    use super::*;

    fn unresolved(name: &str, occurrences: i32, kind: &str) -> UnresolvedReference {
        UnresolvedReference {
            name: name.to_string(),
            occurrences,
            kind: kind.to_string(),
            bom_types: BomTypeCounts::default(),
        }
    }

    #[test]
    fn a_list_of_distinct_names_with_counts_and_kinds_passes() {
        let refs = vec![
            unresolved("bracket.step", 2, "model"),
            unresolved("sub/plate.dxf", 1, "drawing"),
            unresolved("é".repeat(MAX_UNRESOLVED_REFERENCE_NAME).as_str(), 1, "assembly"),
        ];
        assert!(validate_unresolved_references(&refs).is_ok());
        assert!(validate_unresolved_references(&[]).is_ok());
    }

    #[test]
    fn an_empty_name_is_refused() {
        let refs = vec![unresolved("", 1, "model")];
        assert!(matches!(validate_unresolved_references(&refs), Err(PdmError::Validation(_))));
    }

    #[test]
    fn a_name_of_more_than_1024_characters_is_refused() {
        let long = "a".repeat(MAX_UNRESOLVED_REFERENCE_NAME + 1);
        let refs = vec![unresolved(&long, 1, "model")];
        assert!(matches!(validate_unresolved_references(&refs), Err(PdmError::Validation(_))));
    }

    #[test]
    fn a_control_character_in_a_name_is_refused() {
        for name in ["a\tb", "a\nb", "a\u{0}b"] {
            let refs = vec![unresolved(name, 1, "model")];
            assert!(matches!(validate_unresolved_references(&refs), Err(PdmError::Validation(_))), "{name:?}");
        }
    }

    #[test]
    fn a_repeated_name_is_refused() {
        let refs = vec![unresolved("plate.step", 1, "model"), unresolved("plate.step", 2, "model")];
        assert!(matches!(validate_unresolved_references(&refs), Err(PdmError::Validation(_))));
    }

    #[test]
    fn a_count_outside_one_to_a_million_is_refused() {
        for n in [0, -1, MAX_REFERENCE_OCCURRENCES + 1] {
            let refs = vec![unresolved("plate.step", n, "model")];
            assert!(matches!(validate_unresolved_references(&refs), Err(PdmError::Validation(_))), "{n}");
        }
    }

    #[test]
    fn an_unknown_kind_is_refused() {
        let refs = vec![unresolved("plate.step", 1, "sketch")];
        assert!(matches!(validate_unresolved_references(&refs), Err(PdmError::Validation(_))));
    }

    #[test]
    fn the_references_and_the_unresolved_ones_share_the_five_thousand_limit() {
        assert!(check_reference_total(MAX_VERSION_REFERENCES, 0).is_ok());
        assert!(check_reference_total(4000, 1000).is_ok());
        assert!(matches!(check_reference_total(4000, 1001), Err(PdmError::Validation(_))));
        assert!(matches!(check_reference_total(0, MAX_VERSION_REFERENCES + 1), Err(PdmError::Validation(_))));
    }

    #[test]
    fn missing_count_and_kind_take_the_defaults() {
        let parsed = serde_json::from_str::<UnresolvedReference>(r#"{"name":"plate.step"}"#);
        assert!(parsed.is_ok_and(|r| r == unresolved("plate.step", 1, "model")), "the defaults apply");
    }
}

#[cfg(test)]
mod bom_tests {
    use super::*;

    fn resolved(part_number: &str, kind: &str) -> BomLine {
        BomLine {
            child_item_id: Some(Uuid::new_v4()),
            child_version_id: Some(Uuid::new_v4()),
            version: Some(1),
            name: None,
            kind: kind.to_string(),
            occurrences: 1,
            part_number: part_number.to_string(),
            description: String::new(),
            release_id: Some(Uuid::new_v4()),
            release_label: Some("A".to_string()),
            release_kind: Some("production".to_string()),
            newer_release_label: None,
            newer_release_version: None,
            has_children: false,
            references_reported: Some(true),
            obsolete: false,
            quantity: None,
            level: None,
            bom_type: BomType::Normal,
            counted: true,
            own_bodies: None,
        }
    }

    fn name_line(name: &str, kind: &str) -> BomLine {
        BomLine {
            child_item_id: None,
            child_version_id: None,
            version: None,
            name: Some(name.to_string()),
            kind: kind.to_string(),
            occurrences: 1,
            part_number: String::new(),
            description: String::new(),
            release_id: None,
            release_label: None,
            release_kind: None,
            newer_release_label: None,
            newer_release_version: None,
            has_children: false,
            references_reported: None,
            obsolete: false,
            quantity: None,
            level: None,
            bom_type: BomType::Normal,
            counted: true,
            own_bodies: None,
        }
    }

    fn codes(lines: &[BomLine]) -> Vec<String> {
        bom_warnings(lines, false).into_iter().map(|w| w.code).collect()
    }

    #[test]
    fn a_released_current_child_gives_no_warning() {
        assert!(codes(&[resolved("A", "model")]).is_empty());
    }

    #[test]
    fn a_drawing_line_gives_no_warning() {
        let mut drawing = resolved("B", "drawing");
        drawing.release_id = None;
        drawing.release_kind = None;
        drawing.obsolete = true;
        assert!(codes(&[drawing]).is_empty());
    }

    #[test]
    fn a_name_line_gives_unresolved_reference() {
        let warnings = bom_warnings(&[name_line("far.sc", "model")], false);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "unresolved_reference");
        assert_eq!(warnings[0].name.as_deref(), Some("far.sc"));
        assert!(warnings[0].child_item_id.is_none());
    }

    #[test]
    fn a_child_without_release_gives_child_unreleased() {
        let mut child = resolved("C", "model");
        child.release_id = None;
        child.release_label = None;
        child.release_kind = None;
        assert_eq!(codes(&[child]), vec!["child_unreleased"]);
    }

    #[test]
    fn a_preliminary_child_gives_child_preliminary() {
        let mut child = resolved("C", "assembly");
        child.release_kind = Some("preliminary".to_string());
        assert_eq!(codes(&[child]), vec!["child_preliminary"]);
    }

    #[test]
    fn an_obsolete_child_without_release_gives_two_warnings_in_order() {
        let mut child = resolved("D", "model");
        child.obsolete = true;
        child.release_id = None;
        child.release_kind = None;
        assert_eq!(codes(&[child]), vec!["child_obsolete", "child_unreleased"]);
    }

    #[test]
    fn an_obsolete_preliminary_child_gives_obsolete_then_preliminary() {
        let mut child = resolved("D", "model");
        child.obsolete = true;
        child.release_kind = Some("preliminary".to_string());
        assert_eq!(codes(&[child]), vec!["child_obsolete", "child_preliminary"]);
    }

    #[test]
    fn warnings_follow_the_line_order() {
        let mut unreleased = resolved("B", "model");
        unreleased.release_id = None;
        unreleased.release_kind = None;
        let lines = [unreleased, name_line("far.sc", "model")];
        assert_eq!(codes(&lines), vec!["child_unreleased", "unresolved_reference"]);
    }

    #[test]
    fn counts_split_parts_drawings_and_names() {
        let mut preliminary = resolved("C", "model");
        preliminary.release_kind = Some("preliminary".to_string());
        let lines = [
            resolved("A", "model"),
            preliminary,
            resolved("B", "drawing"),
            name_line("far.sc", "model"),
        ];
        assert_eq!(bom_counts(&lines, false), BomCounts { parts: 2, drawings: 1, unresolved: 1, warnings: 2, not_counted: 0 });
    }

    #[test]
    fn a_name_drawing_counts_as_unresolved_without_a_warning() {
        let counts = bom_counts(&[name_line("sheet.dxf", "drawing")], false);
        assert_eq!(counts.unresolved, 1);
        assert_eq!(counts.warnings, 0);
        assert_eq!(counts.parts, 0);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod bom_flat_tests {
    use super::*;

    /// One entry of a flat BOM. It is one child version, or one name that the PDM does not hold.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FlatEntry {
        child_item_id: Option<Uuid>,
        child_version_id: Option<Uuid>,
        name: Option<String>,
        /// The sum over all paths from the root of the product of the occurrences on the path.
        quantity: i64,
        /// The smallest level where the entry is found. Level 1 holds the children of the root.
        level: usize,
    }

    /// Walks a BOM level by level and gives its flat list of counted entries, without the types. It is
    /// [`bom_walk`] in the flat view. `levels[0]` holds the edges from `root`, and `levels[n]` holds the
    /// edges from the versions that level `n` reaches. A `drawing` edge is not counted. The entries are
    /// sorted by level, then by item id, version id and name.
    fn bom_flatten(root: Uuid, levels: &[Vec<BomEdge>]) -> Result<Vec<FlatEntry>, BomWalkError> {
        Ok(bom_walk(root, levels, BomView::Flat)?
            .into_iter()
            .map(|e| FlatEntry {
                child_item_id: e.child_item_id,
                child_version_id: e.child_version_id,
                name: e.name,
                quantity: e.quantity,
                level: e.level,
            })
            .collect())
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    /// A resolved edge from `from` to the child with item `item` and version `version`.
    fn edge(from: Uuid, item: Uuid, version: Uuid, kind: &str, occurrences: i32) -> BomEdge {
        BomEdge {
            from,
            child_item_id: Some(item),
            child_version_id: Some(version),
            name: None,
            kind: kind.to_string(),
            occurrences,
            bom_type: BomType::Normal,
            own_bodies: None,
        }
    }

    /// A model edge from `from` to a child whose item and version share the number `n`.
    fn model(from: Uuid, n: u128, occurrences: i32) -> BomEdge {
        edge(from, id(n), id(n), "model", occurrences)
    }

    /// A name edge from `from` to a file that the PDM does not hold.
    fn name_edge(from: Uuid, name: &str, kind: &str, occurrences: i32) -> BomEdge {
        BomEdge {
            from,
            child_item_id: None,
            child_version_id: None,
            name: Some(name.to_string()),
            kind: kind.to_string(),
            occurrences,
            bom_type: BomType::Normal,
            own_bodies: None,
        }
    }

    fn find(entries: &[FlatEntry], n: u128) -> &FlatEntry {
        entries
            .iter()
            .find(|e| e.child_version_id == Some(id(n)))
            .expect("the entry")
    }

    #[test]
    fn two_levels_multiply_and_add_the_direct_use() {
        let root = id(1);
        // Root uses A 3 times and C once. A uses C 2 times, so C is 3 x 2 + 1 = 7.
        let levels = vec![
            vec![model(root, 10, 3), model(root, 30, 1)],
            vec![model(id(10), 30, 2)],
        ];
        let flat = bom_flatten(root, &levels).expect("a flat list");
        assert_eq!(flat.len(), 2);
        assert_eq!(find(&flat, 10).quantity, 3);
        assert_eq!(find(&flat, 10).level, 1);
        assert_eq!(find(&flat, 30).quantity, 7);
        assert_eq!(find(&flat, 30).level, 1);
    }

    #[test]
    fn one_item_at_two_versions_gives_two_entries() {
        let root = id(1);
        let levels = vec![vec![
            edge(root, id(50), id(51), "model", 1),
            edge(root, id(50), id(52), "model", 1),
        ]];
        let flat = bom_flatten(root, &levels).expect("a flat list");
        assert_eq!(flat.len(), 2);
        assert_eq!(flat[0].child_item_id, Some(id(50)));
        assert_eq!(flat[1].child_item_id, Some(id(50)));
        assert_ne!(flat[0].child_version_id, flat[1].child_version_id);
    }

    #[test]
    fn a_drawing_edge_is_not_walked_and_not_counted() {
        let root = id(1);
        // Drawing 20 has an edge to 21. That edge is not walked, because 20 is a drawing.
        let levels = vec![
            vec![model(root, 10, 1), edge(root, id(20), id(20), "drawing", 1)],
            vec![model(id(10), 11, 1), model(id(20), 21, 1)],
        ];
        let flat = bom_flatten(root, &levels).expect("a flat list");
        let versions: Vec<Option<Uuid>> = flat.iter().map(|e| e.child_version_id).collect();
        assert_eq!(versions.len(), 2);
        assert!(versions.contains(&Some(id(10))));
        assert!(versions.contains(&Some(id(11))));
        assert!(!versions.contains(&Some(id(20))));
        assert!(!versions.contains(&Some(id(21))));
    }

    #[test]
    fn a_drawing_name_is_not_counted() {
        let root = id(1);
        let levels = vec![vec![name_edge(root, "sheet.dxf", "drawing", 2)]];
        let flat = bom_flatten(root, &levels).expect("a flat list");
        assert!(flat.is_empty());
    }

    #[test]
    fn a_name_below_level_one_gets_the_product() {
        let root = id(1);
        let levels = vec![
            vec![model(root, 10, 2)],
            vec![name_edge(id(10), "plate.step", "model", 5)],
        ];
        let flat = bom_flatten(root, &levels).expect("a flat list");
        assert_eq!(flat.len(), 2);
        let name = flat.iter().find(|e| e.name.is_some()).expect("the name entry");
        assert_eq!(name.name.as_deref(), Some("plate.step"));
        assert_eq!(name.quantity, 10);
        assert_eq!(name.level, 2);
        assert_eq!(name.child_version_id, None);
    }

    #[test]
    fn the_smallest_level_is_kept() {
        let root = id(1);
        // Part 30 is at level 1 through the root and at level 2 through 10.
        let levels = vec![
            vec![model(root, 10, 1), model(root, 30, 1)],
            vec![model(id(10), 30, 1)],
        ];
        let flat = bom_flatten(root, &levels).expect("a flat list");
        let part = find(&flat, 30);
        assert_eq!(part.level, 1);
        assert_eq!(part.quantity, 2);
    }

    #[test]
    fn a_version_reached_at_two_levels_counts_each_path() {
        let root = id(1);
        // Part 10 is at level 1 (through the root) and at level 2 (through 20). Part 40 is used by
        // 10 at both places, so its quantity is 2 and its level is 2.
        let levels = vec![
            vec![model(root, 10, 1), model(root, 20, 1)],
            vec![model(id(20), 10, 1), model(id(10), 40, 1)],
            vec![model(id(10), 40, 1)],
        ];
        let flat = bom_flatten(root, &levels).expect("a flat list");
        assert_eq!(find(&flat, 10).quantity, 2);
        assert_eq!(find(&flat, 10).level, 1);
        assert_eq!(find(&flat, 40).quantity, 2);
        assert_eq!(find(&flat, 40).level, 2);
    }

    #[test]
    fn thirty_two_levels_pass_and_thirty_three_are_too_deep() {
        let root = id(1);
        let chain = |n: usize| -> Vec<Vec<BomEdge>> {
            (0..n).map(|i| vec![model(id(i as u128 + 1), i as u128 + 2, 1)]).collect()
        };
        assert!(bom_flatten(root, &chain(MAX_BOM_LEVELS)).is_ok());
        assert_eq!(
            bom_flatten(root, &chain(MAX_BOM_LEVELS + 1)),
            Err(BomWalkError::TooDeep)
        );
    }

    #[test]
    fn an_i64_overflow_is_refused() {
        let root = id(1);
        let big = i32::MAX;
        // 1 x big x big x big is more than an i64 holds.
        let levels = vec![
            vec![model(root, 10, big)],
            vec![model(id(10), 11, big)],
            vec![model(id(11), 12, big)],
        ];
        assert_eq!(bom_flatten(root, &levels), Err(BomWalkError::Overflow));
    }

    #[test]
    fn twenty_thousand_entries_pass_and_one_more_is_too_large() {
        let root = id(1);
        let level = |n: u128| -> Vec<BomEdge> {
            (0..n).map(|i| model(root, i + 100, 1)).collect()
        };
        let ok = bom_flatten(root, &[level(MAX_FLAT_BOM_LINES as u128)]);
        assert_eq!(ok.expect("a flat list").len(), MAX_FLAT_BOM_LINES);
        assert_eq!(
            bom_flatten(root, &[level(MAX_FLAT_BOM_LINES as u128 + 1)]),
            Err(BomWalkError::TooLarge)
        );
    }

    #[test]
    fn the_reasons_and_messages_name_the_limit() {
        assert_eq!(BomWalkError::TooDeep.reason(), "bom_too_deep");
        assert_eq!(BomWalkError::Overflow.reason(), "bom_overflow");
        assert_eq!(BomWalkError::TooLarge.reason(), "bom_too_large");
        assert!(BomWalkError::TooLarge.message().contains("one level at a time"));
    }

    #[test]
    fn csv_cell_quotes_and_guards() {
        assert_eq!(csv_cell("a,b"), "\"a,b\"");
        assert_eq!(csv_cell("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_cell("line\nfeed"), "\"line\nfeed\"");
        assert_eq!(csv_cell("=1+1"), "'=1+1");
        assert_eq!(csv_cell("-2"), "'-2");
        assert_eq!(csv_cell("@x"), "'@x");
        assert_eq!(csv_cell("\tx"), "'\tx");
        assert_eq!(csv_cell("plain"), "plain");
    }

    #[test]
    fn csv_row_joins_cells_and_ends_with_crlf() {
        let cells = vec!["a".to_string(), "b c".to_string(), String::new()];
        assert_eq!(csv_row(&cells), "a,b c,\r\n");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod bom_compare_tests {
    use super::*;

    /// A resolved line of `item` at `seq`, used `occurrences` times, released as `release`.
    fn child(item: Uuid, part_number: &str, seq: i32, occurrences: i32, release: Option<&str>) -> BomLine {
        BomLine {
            child_item_id: Some(item),
            child_version_id: Some(Uuid::new_v4()),
            version: Some(seq),
            name: None,
            kind: "model".to_string(),
            occurrences,
            part_number: part_number.to_string(),
            description: format!("{part_number} part"),
            release_id: release.map(|_| Uuid::new_v4()),
            release_label: release.map(str::to_string),
            release_kind: release.map(|_| "production".to_string()),
            newer_release_label: None,
            newer_release_version: None,
            has_children: false,
            references_reported: Some(true),
            obsolete: false,
            quantity: None,
            level: None,
            bom_type: BomType::Normal,
            counted: true,
            own_bodies: None,
        }
    }

    fn named(name: &str, occurrences: i32) -> BomLine {
        BomLine {
            child_item_id: None,
            child_version_id: None,
            version: None,
            name: Some(name.to_string()),
            kind: "model".to_string(),
            occurrences,
            part_number: String::new(),
            description: String::new(),
            release_id: None,
            release_label: None,
            release_kind: None,
            newer_release_label: None,
            newer_release_version: None,
            has_children: false,
            references_reported: None,
            obsolete: false,
            quantity: None,
            level: None,
            bom_type: BomType::Normal,
            counted: true,
            own_bodies: None,
        }
    }

    fn status_of(entries: &[BomCompareEntry], part_number: &str) -> (String, Vec<String>) {
        let entry = entries
            .iter()
            .find(|e| e.part_number == part_number)
            .expect("an entry for the part number");
        (entry.status.clone(), entry.changes.clone())
    }

    #[test]
    fn a_child_only_in_b_is_added_and_only_in_a_is_removed() {
        let (x, y) = (Uuid::new_v4(), Uuid::new_v4());
        let entries = bom_compare(&[child(x, "OLD", 1, 1, None)], &[child(y, "NEW", 1, 1, None)]);
        assert_eq!(status_of(&entries, "NEW"), ("added".to_string(), vec![]));
        assert_eq!(status_of(&entries, "OLD"), ("removed".to_string(), vec![]));
        assert!(entries.iter().all(|e| e.changes.is_empty()));
        let added = entries.iter().find(|e| e.status == "added").expect("added entry");
        assert!(added.a.is_none() && added.b.is_some(), "{added:?}");
        let removed = entries.iter().find(|e| e.status == "removed").expect("removed entry");
        assert!(removed.a.is_some() && removed.b.is_none(), "{removed:?}");
    }

    #[test]
    fn a_quantity_change_is_one_changed_entry() {
        let x = Uuid::new_v4();
        let entries = bom_compare(&[child(x, "BOLT", 1, 2, None)], &[child(x, "BOLT", 1, 3, None)]);
        assert_eq!(entries.len(), 1);
        assert_eq!(status_of(&entries, "BOLT"), ("changed".to_string(), vec!["quantity".to_string()]));
    }

    #[test]
    fn a_version_change_is_one_entry_and_takes_the_b_part_number() {
        let x = Uuid::new_v4();
        let entries = bom_compare(&[child(x, "BOLT", 1, 2, None)], &[child(x, "BOLT-B", 2, 2, None)]);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(status_of(&entries, "BOLT-B"), ("changed".to_string(), vec!["version".to_string()]));
        assert_eq!(entries[0].description, "BOLT-B part", "the b side shows its own description");
        let entry = &entries[0];
        assert_eq!(entry.a.as_ref().map(|s| s.versions.clone()), Some(vec![1]));
        assert_eq!(entry.b.as_ref().map(|s| s.versions.clone()), Some(vec![2]));
    }

    #[test]
    fn a_release_change_is_reported_as_release() {
        let x = Uuid::new_v4();
        let entries = bom_compare(&[child(x, "PLATE", 1, 1, None)], &[child(x, "PLATE", 1, 1, Some("A"))]);
        assert_eq!(status_of(&entries, "PLATE"), ("changed".to_string(), vec!["release".to_string()]));
    }

    #[test]
    fn a_kind_change_is_reported_as_kind() {
        let x = Uuid::new_v4();
        let mut drawn = child(x, "PANEL", 1, 1, None);
        drawn.kind = "assembly".to_string();
        let entries = bom_compare(&[child(x, "PANEL", 1, 1, None)], &[drawn]);
        assert_eq!(status_of(&entries, "PANEL"), ("changed".to_string(), vec!["kind".to_string()]));
    }

    #[test]
    fn all_changes_list_in_the_order_kind_quantity_version_release() {
        let x = Uuid::new_v4();
        let mut drawn = child(x, "BOLT", 2, 3, Some("B"));
        drawn.kind = "assembly".to_string();
        let entries = bom_compare(&[child(x, "BOLT", 1, 2, None)], &[drawn]);
        assert_eq!(
            status_of(&entries, "BOLT").1,
            vec!["kind", "quantity", "version", "release"]
        );
    }

    #[test]
    fn a_drawing_line_and_a_part_line_of_one_item_are_two_entries() {
        let item = Uuid::new_v4();
        let part = child(item, "BR-1", 1, 2, Some("A"));
        let mut drawn = child(item, "BR-1", 2, 1, Some("A"));
        drawn.kind = "drawing".to_string();
        // In a, the item is a part and also drawn. In b, it is only drawn.
        let entries = bom_compare(&[part.clone(), drawn.clone()], &[drawn]);
        assert_eq!(entries.len(), 2, "{entries:?}");
        let statuses: Vec<&str> = entries.iter().map(|e| e.status.as_str()).collect();
        assert!(statuses.contains(&"removed") && statuses.contains(&"same"), "{statuses:?}");
        let kept = entries.iter().find(|e| e.status == "same").map(|e| e.b.as_ref().map(|b| b.kind.clone()));
        assert_eq!(kept, Some(Some("drawing".to_string())));
    }

    #[test]
    fn a_name_line_matches_by_name() {
        let entries = bom_compare(&[named("far.sc", 1)], &[named("far.sc", 1)]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, "same");
        assert_eq!(entries[0].name.as_deref(), Some("far.sc"));
        assert!(entries[0].child_item_id.is_none());

        let changed = bom_compare(&[named("far.sc", 1)], &[named("far.sc", 2)]);
        assert_eq!(changed.len(), 1);
        assert_eq!(changed[0].changes, vec!["quantity".to_string()]);
    }

    #[test]
    fn two_versions_of_one_item_in_one_release_sum_and_list_in_order() {
        let x = Uuid::new_v4();
        // The b side holds the higher version first, so the order comes from the sort.
        let a = [child(x, "BOLT", 2, 1, None), child(x, "BOLT", 1, 2, None)];
        let b = [child(x, "BOLT", 1, 3, None), child(x, "BOLT", 2, 1, None)];
        let entries = bom_compare(&a, &b);
        assert_eq!(entries.len(), 1, "{entries:?}");
        let side = entries[0].a.clone().expect("a side");
        assert_eq!(side.quantity, 3);
        assert_eq!(side.versions, vec![1, 2]);
        assert_eq!(entries[0].b.as_ref().map(|s| s.quantity), Some(4));
        assert_eq!(entries[0].b.as_ref().map(|s| s.versions.clone()), Some(vec![1, 2]));
        assert_eq!(entries[0].status, "changed");
        assert_eq!(entries[0].changes, vec!["quantity".to_string()]);
    }

    #[test]
    fn entries_are_ordered_changed_added_removed_then_same() {
        let (same, gone, new, c1, c2) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let a = [
            child(same, "P-0", 1, 1, None),
            child(gone, "P-9", 1, 1, None),
            child(c1, "P-2", 1, 1, None),
            child(c2, "P-1", 1, 1, None),
        ];
        let b = [
            child(same, "P-0", 1, 1, None),
            child(new, "P-5", 1, 1, None),
            child(c1, "P-2", 1, 2, None),
            child(c2, "P-1", 1, 2, None),
        ];
        let entries = bom_compare(&a, &b);
        let order: Vec<(String, String)> = entries
            .iter()
            .map(|e| (e.status.clone(), e.part_number.clone()))
            .collect();
        assert_eq!(
            order,
            vec![
                ("changed".to_string(), "P-1".to_string()),
                ("changed".to_string(), "P-2".to_string()),
                ("added".to_string(), "P-5".to_string()),
                ("removed".to_string(), "P-9".to_string()),
                ("same".to_string(), "P-0".to_string()),
            ]
        );
    }

    #[test]
    fn an_empty_comparison_has_no_entries() {
        assert!(bom_compare(&[], &[]).is_empty());
    }
}
