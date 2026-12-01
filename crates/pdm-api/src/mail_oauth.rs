//! Mail through a connected mailbox : the connection store and the refresh of its access token.
//!
//! The connection row holds sealed tokens (purposes in `secrets.rs`). `access_token` returns an
//! access token that works now. When the stored one is too old, it renews it under a row lock, so
//! two sends at the same time refresh once. Each error carries a fixed reason word. No token,
//! secret or provider text goes into an error, a log or a Debug output.

use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::mail::{KEY_BROKEN_MESSAGE, KEY_NOT_SET_MESSAGE};
use crate::oidc_client::{OidcProvider, RefreshError};
use crate::secrets::{self, Purpose, SettingsKey};

/// The guard for the test switch. With `PDM_MAIL_OAUTH_TEST=1` the server runs only with a loopback
/// `PDM_PUBLIC_URL`, so a test build can never hand a real sign-in to a plain-http public address.
/// The message names the variable and holds no secret.
pub fn test_switch_guard(public_url: Option<&str>) -> Result<(), String> {
    match public_url {
        Some(url) if crate::oidc_config::is_loopback_url(url) => Ok(()),
        _ => Err("PDM_MAIL_OAUTH_TEST=1 needs PDM_PUBLIC_URL to be a valid address on 127.0.0.1, ::1 or localhost. Unset the test switch on a real server.".into()),
    }
}

#[cfg(test)]
mod guard_tests {
    use super::test_switch_guard;

    #[test]
    fn the_test_switch_needs_a_loopback_public_url() {
        assert!(test_switch_guard(Some("http://127.0.0.1:8080")).is_ok());
        assert!(test_switch_guard(Some("http://localhost")).is_ok());
        assert!(test_switch_guard(Some("https://pdm.example.com")).is_err());
        assert!(test_switch_guard(None).is_err(), "an unset address refuses the start");
    }
}

/// The Google issuer. The test switch can replace it.
pub const GOOGLE_ISSUER: &str = "https://accounts.google.com";
/// The Gmail API base. The test switch can replace it.
pub const GOOGLE_GMAIL_API: &str = "https://gmail.googleapis.com";
/// The Google scopes. The crate also sends `openid`, so the client skips a second one.
pub const GOOGLE_SCOPES: &[&str] = &["openid", "email", "https://www.googleapis.com/auth/gmail.send"];
/// The extra authorization parameters for Google.
pub const GOOGLE_EXTRA_PARAMS: &[(&str, &str)] = &[("access_type", "offline"), ("prompt", "consent")];
/// The path after `PDM_PUBLIC_URL` for the connect callback.
pub const CALLBACK_PATH: &str = "/auth/oauth/mail/callback";
/// An access token is reused only while it stays valid for more than this many seconds.
const REUSE_MARGIN_SECS: i64 = 60;

/// The mail OAuth settings from the environment, read once at start. The overrides
/// count only with the test switch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailOAuthEnv {
    /// True when `PDM_MAIL_OAUTH_TEST=1`. It allows `http://` for every mail OAuth address.
    pub test_switch: bool,
    /// `PDM_GOOGLE_ISSUER_OVERRIDE`, replaces the Google issuer when the switch is on.
    pub google_issuer_override: Option<String>,
    /// `PDM_GMAIL_API_BASE`, replaces the Gmail API base when the switch is on.
    pub gmail_api_base_override: Option<String>,
}

impl MailOAuthEnv {
    /// Reads the three variables. It logs a warning when the test switch is on.
    pub fn from_env() -> Self {
        let env = Self::from_values(
            std::env::var("PDM_MAIL_OAUTH_TEST").ok().as_deref(),
            std::env::var("PDM_GOOGLE_ISSUER_OVERRIDE").ok().as_deref(),
            std::env::var("PDM_GMAIL_API_BASE").ok().as_deref(),
        );
        if env.test_switch {
            tracing::warn!("PDM_MAIL_OAUTH_TEST=1: mail OAuth addresses may use http://. Test stacks only.");
        } else if env.google_issuer_override.is_some() || env.gmail_api_base_override.is_some() {
            tracing::warn!("PDM_GOOGLE_ISSUER_OVERRIDE and PDM_GMAIL_API_BASE are ignored without PDM_MAIL_OAUTH_TEST=1.");
        }
        env
    }

    /// The same reading from the raw values. Only the value `1` turns the switch on. An empty
    /// override counts as none.
    pub fn from_values(test: Option<&str>, google_issuer: Option<&str>, gmail_base: Option<&str>) -> Self {
        Self {
            test_switch: test.map(str::trim) == Some("1"),
            google_issuer_override: non_empty(google_issuer),
            gmail_api_base_override: non_empty(gmail_base),
        }
    }

    /// The Google issuer for this server: the override under the test switch, else the real one.
    pub fn google_issuer(&self) -> String {
        match (self.test_switch, &self.google_issuer_override) {
            (true, Some(issuer)) => issuer.clone(),
            _ => GOOGLE_ISSUER.to_string(),
        }
    }

    /// The Gmail API base for this server, without a trailing slash.
    pub fn gmail_api_base(&self) -> String {
        match (self.test_switch, &self.gmail_api_base_override) {
            (true, Some(base)) => base.trim_end_matches('/').to_string(),
            _ => GOOGLE_GMAIL_API.to_string(),
        }
    }

    /// True when `http://` is allowed for the mail OAuth addresses. Only the test switch allows it.
    pub fn allow_http(&self) -> bool {
        self.test_switch
    }
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
}

/// The Google sign-in settings for the connect flow: the issuer for this server, the scopes and
/// the extra parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GooglePreset {
    pub issuer: String,
    pub scopes: &'static [&'static str],
    pub extra: &'static [(&'static str, &'static str)],
}

/// The Google preset for this server.
pub fn google_preset(env: &MailOAuthEnv) -> GooglePreset {
    GooglePreset {
        issuer: env.google_issuer(),
        scopes: GOOGLE_SCOPES,
        extra: GOOGLE_EXTRA_PARAMS,
    }
}

/// The callback address for a public URL: `PDM_PUBLIC_URL` plus `/auth/oauth/mail/callback`.
pub fn callback_url(public_url: &str) -> String {
    format!("{}{CALLBACK_PATH}", public_url.trim_end_matches('/'))
}

/// Why a mailbox cannot give an access token. Each reason is a fixed word, and each message is
/// fixed text. Neither holds a token, a secret or provider text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MailOAuthError {
    /// No connection is stored for the org.
    NotConnected,
    /// The connection needs an admin to connect again (status `reconnect`, or a refused refresh).
    ReconnectNeeded,
    /// The provider did not answer the refresh (network error, 5xx, or an unreadable answer).
    ProviderUnreachable,
    /// The settings key is not set, so the stored tokens cannot be opened.
    SettingsKeyNotSet,
    /// The settings key file is broken, so the stored tokens cannot be opened.
    SettingsKeyBroken,
    /// The connection could not be read or saved (database or sealing failure).
    Store,
    /// The settings changed since the mailbox was connected (kind, issuer, client ID, or the From
    /// address for Google). No token is used or refreshed.
    SettingsChanged,
    /// The provider refused the grant for a reason other than `invalid_grant`, such as a client
    /// that the provider does not accept. The connection keeps its status.
    ProviderRefused,
    /// A sealed token does not open with the current key (another key, or a broken value). Nothing
    /// is marked: restoring the key heals the connection.
    SecretUnreadable,
}

/// The message for a sealed mailbox token that does not open.
pub const SECRET_UNREADABLE_TOKEN_MESSAGE: &str =
    "The saved mailbox sign-in does not open with this settings key. Restore the key that sealed it, then restart the server.";

/// The binding the stored connection must keep to be used. `from` is the From
/// address, checked for Google only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExpectedBinding {
    pub kind: &'static str,
    pub issuer: String,
    pub client_id: String,
    pub from: String,
    /// The JMAP session address (JMAP `oidc` only. Empty for Google.).
    pub session_url: String,
}

impl ExpectedBinding {
    /// True when the stored values match. Pure, so tests can call it.
    pub fn matches(&self, kind: &str, issuer: &str, client_id: &str, account_email: &str, session_url: &str) -> bool {
        let from_ok = kind != "google" || {
            let from = self.from.trim().parse::<lettre::message::Mailbox>();
            from.is_ok_and(|m| m.email.to_string().eq_ignore_ascii_case(account_email.trim()))
        };
        let session_ok = kind != "oidc" || session_url == self.session_url;
        kind == self.kind && issuer == self.issuer && client_id == self.client_id && from_ok && session_ok
    }

    /// True when the stored connection row matches.
    pub fn matches_row(&self, row: &pdm_db::MailOAuthConnection) -> bool {
        self.matches(&row.kind, &row.issuer, &row.client_id, &row.account_email, &row.jmap_session_url)
    }
}

impl MailOAuthError {
    /// The reason word that the API and the portal use.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotConnected => "mail_not_connected",
            Self::ReconnectNeeded => "mail_reconnect_needed",
            Self::ProviderUnreachable => "mail_provider_unreachable",
            Self::SettingsKeyNotSet => "settings_key_not_set",
            Self::SettingsKeyBroken => "settings_key_broken",
            Self::Store => "mail_store_failed",
            Self::SettingsChanged => "mail_settings_changed",
            Self::ProviderRefused => "mail_provider_refused",
            Self::SecretUnreadable => "settings_secret_unreadable",
        }
    }

    /// The message for the admin or the sender.
    pub fn message(self) -> &'static str {
        match self {
            Self::NotConnected => "No mailbox is connected. An admin must connect the mailbox in Settings, Mail.",
            Self::ReconnectNeeded => {
                "Mail sign-in has expired. An admin must reconnect the mailbox in Settings, Mail."
            }
            Self::ProviderUnreachable => {
                "The mail provider did not answer, so the mail was not sent. Try again in a few minutes."
            }
            Self::SettingsKeyNotSet => KEY_NOT_SET_MESSAGE,
            Self::SettingsKeyBroken => KEY_BROKEN_MESSAGE,
            Self::Store => "The mail sign-in could not be read or saved, so the mail was not sent. Try again.",
            Self::ProviderRefused => {
                "The mail provider refused the sign-in. Check the OAuth client settings in Settings, Mail."
            }
            Self::SecretUnreadable => SECRET_UNREADABLE_TOKEN_MESSAGE,
            Self::SettingsChanged => {
                "The mail settings changed since the mailbox was connected. Connect the mailbox again."
            }
        }
    }
}

impl std::fmt::Display for MailOAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for MailOAuthError {}

/// The error for a settings key that cannot seal or open: broken, or not set.
fn key_error(key: &SettingsKey) -> MailOAuthError {
    match key {
        SettingsKey::Broken(_) => MailOAuthError::SettingsKeyBroken,
        _ => MailOAuthError::SettingsKeyNotSet,
    }
}

/// True when the database gave up waiting for a lock (SQLSTATE 55P03, `lock_not_available`).
fn is_lock_timeout(err: &pdm_core::PdmError) -> bool {
    match err {
        pdm_core::PdmError::Db(sqlx::Error::Database(db)) => db.code().is_some_and(|code| code == "55P03"),
        _ => false,
    }
}

/// True when an access token that expires at `expires_at` stays valid for more than 60 seconds
/// after `now`. Pure, so tests can call it with fixed times.
pub fn token_reusable(expires_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    expires_at - now > Duration::seconds(REUSE_MARGIN_SECS)
}

/// The access token for a send. It runs in one database transaction with the
/// connection row locked. A stored access token that stays valid for more than 60 seconds is
/// reused. Otherwise the refresh grant runs, and the new access token (and a rotated refresh token,
/// when the answer has one) is saved in the same transaction.
///
/// A refused refresh, or a refresh token that does not open with the current key, sets the status
/// `reconnect` and commits it before this returns `ReconnectNeeded`. A network or 5xx error keeps
/// the status and returns `ProviderUnreachable`.
pub async fn access_token(
    pool: &PgPool,
    key: &SettingsKey,
    org_id: Uuid,
    provider: &OidcProvider,
    expected: &ExpectedBinding,
) -> Result<String, MailOAuthError> {
    let key = key.ready().ok_or_else(|| key_error(key))?;
    let mut tx = pool.begin().await.map_err(|_| MailOAuthError::Store)?;
    // A send that waits too long for the row lock gives up. The status stays as it was.
    sqlx::query("SET LOCAL lock_timeout = '15s'")
        .execute(&mut *tx)
        .await
        .map_err(|_| MailOAuthError::Store)?;
    let row = match pdm_db::lock_mail_oauth_connection(&mut tx, org_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return Err(MailOAuthError::NotConnected),
        Err(err) if is_lock_timeout(&err) => return Err(MailOAuthError::ProviderUnreachable),
        Err(_) => return Err(MailOAuthError::Store),
    };
    // The binding is checked on the locked row, before any refresh or use of a token. A mismatch
    // ends the transaction with no change.
    if !expected.matches_row(&row) {
        return Err(MailOAuthError::SettingsChanged);
    }
    if row.status != "ok" {
        return Err(MailOAuthError::ReconnectNeeded);
    }

    let now = Utc::now();
    let reusable = match (row.access_token_sealed.as_deref(), row.access_expires_at) {
        (Some(sealed), Some(expires)) if token_reusable(expires, now) => Some(
            secrets::open(key, Purpose::MailOAuthAccessToken, org_id, sealed)
                .map_err(|_| MailOAuthError::SecretUnreadable)?,
        ),
        _ => None,
    };
    if let Some(token) = reusable {
        return Ok(token);
    }

    // A sealed token that does not open is a key problem, not a refused grant. Nothing is marked,
    // and the transaction ends with no change, so restoring the right key heals the connection.
    let refresh_token = secrets::open(key, Purpose::MailOAuthRefreshToken, org_id, &row.refresh_token_sealed)
        .map_err(|_| MailOAuthError::SecretUnreadable)?;

    match provider.refresh_access_token(&refresh_token).await {
        Ok(set) => {
            let expires_at = set
                .expires_in
                .and_then(|s| i64::try_from(s).ok())
                .map(|s| now + Duration::seconds(s));
            let access_sealed = secrets::seal(key, Purpose::MailOAuthAccessToken, org_id, &set.access_token)
                .map_err(|_| MailOAuthError::Store)?;
            let rotated = match set.refresh_token.as_deref() {
                Some(new_refresh) => Some(
                    secrets::seal(key, Purpose::MailOAuthRefreshToken, org_id, new_refresh)
                        .map_err(|_| MailOAuthError::Store)?,
                ),
                None => None,
            };
            // The provider may have rotated the refresh token already. If the seal or the commit
            // below fails, the new refresh token is lost. The old one may then be refused, so the
            // next send gets reconnect (a refused refresh), not a silent failure.
            // The first save runs in the locked transaction. If it fails, that transaction is dropped
            // (its row lock ends with it), and the save runs once more in a new transaction.
            let first = {
                let mut first = tx;
                match pdm_db::save_mail_oauth_tokens(&mut first, org_id, &access_sealed, expires_at, rotated.as_deref())
                    .await
                {
                    Ok(()) => first.commit().await.map_err(|_| MailOAuthError::Store),
                    Err(_) => Err(MailOAuthError::Store),
                }
            };
            if first.is_err() {
                let mut retry = pool.begin().await.map_err(|_| MailOAuthError::Store)?;
                pdm_db::save_mail_oauth_tokens(&mut retry, org_id, &access_sealed, expires_at, rotated.as_deref())
                    .await
                    .map_err(|_| MailOAuthError::Store)?;
                retry.commit().await.map_err(|_| MailOAuthError::Store)?;
            }
            Ok(set.access_token)
        }
        Err(RefreshError::Refused) => Err(mark_reconnect(tx, pool, org_id, "refresh_refused").await),
        Err(RefreshError::Rejected) => {
            // Another refusal keeps the status. The client settings are what to check.
            drop(tx);
            Err(MailOAuthError::ProviderRefused)
        }
        Err(RefreshError::Unreachable(_)) => {
            // The transaction ends with no change: the status stays as it was.
            drop(tx);
            Err(MailOAuthError::ProviderUnreachable)
        }
    }
}

/// Sets the status `reconnect` with a fixed reason and commits it. Then it writes the audit row
/// (after the commit, so the status holds even if the audit fails). It returns the error for the
/// caller to return. A failed commit returns `Store`.
async fn mark_reconnect(
    mut tx: Transaction<'_, Postgres>,
    pool: &PgPool,
    org_id: Uuid,
    reason: &'static str,
) -> MailOAuthError {
    if pdm_db::set_mail_oauth_status(&mut *tx, org_id, "reconnect", Some(reason))
        .await
        .is_err()
    {
        return MailOAuthError::Store;
    }
    if tx.commit().await.is_err() {
        return MailOAuthError::Store;
    }
    if pdm_db::record_audit(
        pool,
        org_id,
        None,
        "mail_oauth",
        "mail.oauth_reconnect_needed",
        "mail_connection",
        None,
        Some(json!({ "reason": reason })),
    )
    .await
    .is_err()
    {
        tracing::warn!("the mail reconnect audit row was not written");
    }
    MailOAuthError::ReconnectNeeded
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).expect("a valid timestamp")
    }

    #[test]
    fn the_switch_is_off_unless_the_value_is_one() {
        assert!(!MailOAuthEnv::from_values(None, None, None).test_switch);
        assert!(!MailOAuthEnv::from_values(Some("true"), None, None).test_switch);
        assert!(!MailOAuthEnv::from_values(Some("0"), None, None).test_switch);
        assert!(MailOAuthEnv::from_values(Some(" 1 "), None, None).test_switch);
    }

    #[test]
    fn overrides_are_ignored_without_the_switch() {
        let env = MailOAuthEnv::from_values(None, Some("http://127.0.0.1:8443/google/"), Some("http://127.0.0.1:8443/gmail"));
        assert_eq!(env.google_issuer(), GOOGLE_ISSUER);
        assert_eq!(env.gmail_api_base(), GOOGLE_GMAIL_API);
        assert!(!env.allow_http());
    }

    #[test]
    fn overrides_replace_the_addresses_with_the_switch() {
        let env = MailOAuthEnv::from_values(
            Some("1"),
            Some("http://127.0.0.1:8443/google/"),
            Some("http://127.0.0.1:8443/gmail/"),
        );
        assert_eq!(env.google_issuer(), "http://127.0.0.1:8443/google/");
        assert_eq!(env.gmail_api_base(), "http://127.0.0.1:8443/gmail");
        assert!(env.allow_http());
    }

    #[test]
    fn an_empty_override_counts_as_none() {
        let env = MailOAuthEnv::from_values(Some("1"), Some("   "), Some(""));
        assert_eq!(env.google_issuer(), GOOGLE_ISSUER);
        assert_eq!(env.gmail_api_base(), GOOGLE_GMAIL_API);
    }

    #[test]
    fn the_google_preset_asks_for_the_send_scope_and_offline_access() {
        let preset = google_preset(&MailOAuthEnv::from_values(None, None, None));
        assert_eq!(preset.issuer, "https://accounts.google.com");
        assert!(preset.scopes.contains(&"openid"));
        assert!(preset.scopes.contains(&"email"));
        assert!(preset.scopes.contains(&"https://www.googleapis.com/auth/gmail.send"));
        assert!(preset.extra.contains(&("access_type", "offline")));
        assert!(preset.extra.contains(&("prompt", "consent")));
    }

    #[test]
    fn the_callback_address_joins_the_public_url_and_the_path() {
        assert_eq!(
            callback_url("https://pdm.example.test/"),
            "https://pdm.example.test/auth/oauth/mail/callback"
        );
        assert_eq!(
            callback_url("https://pdm.example.test"),
            "https://pdm.example.test/auth/oauth/mail/callback"
        );
    }

    #[test]
    fn a_token_is_reused_only_while_it_lasts_more_than_sixty_seconds() {
        assert!(!token_reusable(now() + Duration::seconds(60), now()));
        assert!(token_reusable(now() + Duration::seconds(61), now()));
        assert!(!token_reusable(now() - Duration::seconds(1), now()));
        assert!(!token_reusable(now(), now()));
    }

    #[test]
    fn a_key_that_is_not_ready_gives_its_own_reason() {
        assert_eq!(key_error(&SettingsKey::NotSet), MailOAuthError::SettingsKeyNotSet);
        assert_eq!(
            key_error(&SettingsKey::Broken("not 64 hex characters")),
            MailOAuthError::SettingsKeyBroken
        );
    }

    #[test]
    fn a_stored_connection_must_keep_the_binding_it_was_made_with() {
        let google = ExpectedBinding {
            kind: "google",
            issuer: GOOGLE_ISSUER.into(),
            client_id: "g-id".into(),
            from: "Foundry PDM <pdm@example.test>".into(),
            session_url: String::new(),
        };
        assert!(google.matches("google", GOOGLE_ISSUER, "g-id", "PDM@example.test", ""));
        assert!(!google.matches("google", GOOGLE_ISSUER, "other", "pdm@example.test", ""), "client changed");
        assert!(!google.matches("google", GOOGLE_ISSUER, "g-id", "boss@example.test", ""), "account changed");
        assert!(!google.matches("google", "https://other.test", "g-id", "pdm@example.test", ""), "issuer changed");
        let oidc = ExpectedBinding {
            kind: "oidc",
            issuer: "https://auth.example.test/o/".into(),
            client_id: "m".into(),
            from: "x@example.test".into(),
            session_url: "https://mail.example.test/jmap/session".into(),
        };
        let session = "https://mail.example.test/jmap/session";
        assert!(oidc.matches("oidc", "https://auth.example.test/o/", "m", "anyone@example.test", session), "oidc ignores the account");
        assert!(!oidc.matches("oidc", "https://auth.example.test/o/", "m", "x@example.test", "https://other.example.test/session"), "session changed");
        assert!(!oidc.matches("google", "https://auth.example.test/o/", "m", "x@example.test", session), "kind changed");
    }

    #[test]
    fn each_reason_is_a_fixed_word_with_a_fixed_message() {
        let cases = [
            (MailOAuthError::NotConnected, "mail_not_connected"),
            (MailOAuthError::ReconnectNeeded, "mail_reconnect_needed"),
            (MailOAuthError::ProviderUnreachable, "mail_provider_unreachable"),
            (MailOAuthError::SettingsKeyNotSet, "settings_key_not_set"),
            (MailOAuthError::SettingsKeyBroken, "settings_key_broken"),
            (MailOAuthError::Store, "mail_store_failed"),
            (MailOAuthError::SettingsChanged, "mail_settings_changed"),
            (MailOAuthError::ProviderRefused, "mail_provider_refused"),
            (MailOAuthError::SecretUnreadable, "settings_secret_unreadable"),
        ];
        for (error, reason) in cases {
            assert_eq!(error.reason(), reason);
            assert_eq!(error.to_string(), error.message());
        }
        assert_eq!(
            MailOAuthError::ReconnectNeeded.message(),
            "Mail sign-in has expired. An admin must reconnect the mailbox in Settings, Mail."
        );
    }
}
