//! Org mail settings and outbound mail: invites and password links.
//!
//! Three ways to send, chosen by `mode`:
//! - `smtp` (the default): any SMTP server, with STARTTLS, TLS or no encryption.
//! - `gmail_api`: the Gmail API, as the From address's Google Workspace user. A service account
//!   with domain-wide delegation of the `gmail.send` scope signs the request. The key file stays
//!   on the server, named by `PDM_GMAIL_SERVICE_ACCOUNT_FILE`. The portal shows only the client
//!   email and the client ID.
//! - `jmap`: a JMAP server (RFC 8620 and RFC 8621) with its session address and an API token.
//!
//! Secrets (the SMTP password, the JMAP token, the key's private key and the access tokens from
//! Google) are never returned and never put in an error message. The HTTP senders use only
//! `https://` addresses.
//!
//! The SMTP password and the JMAP token are stored sealed with the settings key (see `secrets`).
//! A send opens them through [`MailSettings::for_sending`], and only the caller that sends uses
//! the result.
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use lettre::message::{Mailbox, header::ContentType};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use pdm_core::PdmError;
use ring::aead::LessSafeKey;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::path::PathBuf;
use std::time::Duration;
use uuid::Uuid;

use crate::secrets::{self, Purpose, SettingsKey};

/// The refusal for a save that needs a key while the key is not set.
pub const KEY_NOT_SET_MESSAGE: &str =
    "No settings key is set. Set PDM_SETTINGS_KEY_FILE, then restart the server.";
/// The refusal for a save or a send while the key file is broken.
/// The refusal for a new mail secret when `PDM_SETTINGS_KEY_REQUIRED` is on and no key is set.
pub const KEY_REQUIRED_MESSAGE: &str = "The new mail secret was not saved. No settings key is set, and PDM_SETTINGS_KEY_REQUIRED is on. Set PDM_SETTINGS_KEY_FILE to a key file, then restart the server. See \"Settings key\" in docs/docker-server.md.";

pub const KEY_BROKEN_MESSAGE: &str =
    "The settings key file is missing or not valid. Restore it, then restart the server.";
/// A send whose saved secret does not open with the current key.
pub const SECRET_UNREADABLE_MESSAGE: &str =
    "The saved mail secret does not open with this settings key. Enter the password or token again.";

/// The ways to send, as `mode` names them.
pub const MODES: &[&str] = &["smtp", "gmail_api", "jmap", "gmail_signed_in"];
/// The default scopes of a connected JMAP account.
pub const OAUTH_SCOPES_DEFAULT: &str = "openid email offline_access";
/// The server setting that names the service account's key file (JSON, as Google gives it).
pub const GMAIL_KEY_ENV: &str = "PDM_GMAIL_SERVICE_ACCOUNT_FILE";
const GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const GMAIL_API: &str = "https://gmail.googleapis.com";
const GMAIL_SEND_SCOPE: &str = "https://www.googleapis.com/auth/gmail.send";
const JMAP_USING: &[&str] = &[
    "urn:ietf:params:jmap:core",
    "urn:ietf:params:jmap:mail",
    "urn:ietf:params:jmap:submission",
];
const KEY_UNREADABLE: &str = "the service account private key cannot be read";

#[derive(Clone)]
pub struct MailSettings {
    /// `smtp`, `gmail_api` or `jmap`. A stored value with no mode is `smtp`.
    pub mode: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// The legacy plain SMTP password. Empty once it is sealed. A send may hold the opened value.
    pub password: String,
    pub from: String,
    pub tls: String,
    pub login_url: String,
    /// The JMAP session address, `https://` only.
    pub jmap_session_url: String,
    /// The legacy plain JMAP token. Empty once it is sealed. The API never returns it.
    pub jmap_token: String,
    /// The SMTP password, sealed with the settings key (`sealed:v1:`). Empty when none is stored.
    pub password_sealed: String,
    /// The JMAP token, sealed with the settings key (`sealed:v1:`). Empty when none is stored.
    pub jmap_token_sealed: String,
    /// `token` (the static JMAP token) or `oidc` (a connected account).
    pub jmap_auth: String,
    /// The OpenID Connect issuer of a JMAP `oidc` connection.
    pub oauth_issuer: String,
    /// The client ID of a connection (`gmail_signed_in`, or JMAP `oidc`).
    pub oauth_client_id: String,
    /// The client secret, sealed with the settings key. Empty for a public client.
    pub oauth_client_secret_sealed: String,
    /// Space-separated scopes of a JMAP `oidc` connection.
    pub oauth_scopes: String,
    /// The access token for one send, taken from the connection. Never stored.
    pub oauth_access_token: String,
}

/// What the server gives the senders besides the org's settings: the key file of the Gmail API
/// mode, and the Google addresses. `allow_http` is true only under the mail OAuth test switch, and in
/// unit tests.
#[derive(Debug, Clone)]
pub struct MailEnv {
    pub gmail_key_file: Option<PathBuf>,
    pub gmail_api_url: String,
    pub allow_http: bool,
}

impl MailEnv {
    /// The environment as the server runs. The key file path is read at each call.
    pub fn from_env() -> Self {
        let mut env = Self::with_key_var(std::env::var_os(GMAIL_KEY_ENV));
        // The mail OAuth test switch and its overrides. Only the switch changes anything, and the
        // server logs the switch once at start.
        let oauth = crate::mail_oauth::MailOAuthEnv::from_values(
            std::env::var("PDM_MAIL_OAUTH_TEST").ok().as_deref(),
            std::env::var("PDM_GOOGLE_ISSUER_OVERRIDE").ok().as_deref(),
            std::env::var("PDM_GMAIL_API_BASE").ok().as_deref(),
        );
        env.gmail_api_url = oauth.gmail_api_base();
        env.allow_http = oauth.allow_http();
        env
    }

    /// The environment with the value of the key file variable given. An empty value means no file.
    fn with_key_var(key_var: Option<std::ffi::OsString>) -> Self {
        Self {
            gmail_key_file: key_var.filter(|v| !v.is_empty()).map(PathBuf::from),
            gmail_api_url: GMAIL_API.into(),
            allow_http: false,
        }
    }
}

/// Prints every field except the two secrets, which show only whether each is set.
impl std::fmt::Debug for MailSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let secret = |s: &str| if s.is_empty() { "<empty>" } else { "<set>" };
        f.debug_struct("MailSettings")
            .field("mode", &self.mode)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &secret(&self.password))
            .field("from", &self.from)
            .field("tls", &self.tls)
            .field("login_url", &self.login_url)
            .field("jmap_session_url", &self.jmap_session_url)
            .field("jmap_token", &secret(&self.jmap_token))
            .field("password_sealed", &secret(&self.password_sealed))
            .field("jmap_token_sealed", &secret(&self.jmap_token_sealed))
            .field("jmap_auth", &self.jmap_auth)
            .field("oauth_issuer", &self.oauth_issuer)
            .field("oauth_client_id", &self.oauth_client_id)
            .field("oauth_client_secret_sealed", &secret(&self.oauth_client_secret_sealed))
            .field("oauth_scopes", &self.oauth_scopes)
            .field("oauth_access_token", &secret(&self.oauth_access_token))
            .finish()
    }
}

impl MailSettings {
    pub fn from_json(v: &Value) -> Self {
        let port = v.get("port").and_then(Value::as_u64).unwrap_or(587);
        let port = u16::try_from(port).unwrap_or(587);
        let mode = str_field(v, "mode");
        Self {
            mode: if mode.is_empty() { "smtp".into() } else { mode },
            host: str_field(v, "host"),
            port,
            username: str_field(v, "username"),
            password: str_field(v, "password"),
            from: str_field(v, "from"),
            tls: {
                let t = str_field(v, "tls");
                if t.is_empty() { "starttls".into() } else { t }
            },
            login_url: str_field(v, "login_url"),
            jmap_session_url: str_field(v, "jmap_session_url"),
            jmap_token: str_field(v, "jmap_token"),
            password_sealed: str_field(v, "password_sealed"),
            jmap_token_sealed: str_field(v, "jmap_token_sealed"),
            jmap_auth: {
                let a = str_field(v, "jmap_auth");
                if a.is_empty() { "token".into() } else { a }
            },
            oauth_issuer: str_field(v, "oauth_issuer"),
            oauth_client_id: str_field(v, "oauth_client_id"),
            oauth_client_secret_sealed: str_field(v, "oauth_client_secret_sealed"),
            oauth_scopes: {
                let s = str_field(v, "oauth_scopes");
                if s.is_empty() { OAUTH_SCOPES_DEFAULT.into() } else { s }
            },
            oauth_access_token: String::new(),
        }
    }

    /// The settings as the database stores them. This holds the sealed secrets, and a legacy
    /// plain secret only when one is still stored. A secret field is written only when it holds a
    /// value, so a save with a ready key leaves no plain field behind.
    pub fn to_stored_json(&self) -> Value {
        let mut v = json!({
            "mode": self.mode,
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "from": self.from,
            "tls": self.tls,
            "login_url": self.login_url,
            "jmap_session_url": self.jmap_session_url,
            "jmap_auth": self.jmap_auth,
            "oauth_issuer": self.oauth_issuer,
            "oauth_client_id": self.oauth_client_id,
            "oauth_scopes": self.oauth_scopes,
        });
        let fields = [
            ("password", &self.password),
            ("password_sealed", &self.password_sealed),
            ("jmap_token", &self.jmap_token),
            ("jmap_token_sealed", &self.jmap_token_sealed),
            ("oauth_client_secret_sealed", &self.oauth_client_secret_sealed),
        ];
        for (field, value) in fields {
            if !value.is_empty() {
                v[field] = json!(value);
            }
        }
        v
    }

    /// True when a send needs an access token from a connected mailbox.
    pub fn uses_oauth(&self) -> bool {
        self.mode == "gmail_signed_in" || (self.mode == "jmap" && self.jmap_auth == "oidc")
    }

    /// A JMAP token is stored, plain or sealed.
    fn has_jmap_token(&self) -> bool {
        !self.jmap_token.is_empty() || !self.jmap_token_sealed.is_empty()
    }

    pub fn configured(&self) -> bool {
        self.configured_with(&MailEnv::from_env())
    }

    /// Whether the mode has what it needs. The Gmail API needs the key file in `env`. This does not
    /// look at the sealed secrets: see [`MailSettings::configured_for_with`].
    pub fn configured_with(&self, env: &MailEnv) -> bool {
        let from = !self.from.trim().is_empty();
        match self.mode.as_str() {
            "gmail_api" => from && read_service_account(env).is_ok(),
            "gmail_signed_in" => from && !self.oauth_client_id.is_empty(),
            "jmap" if self.jmap_auth == "oidc" => {
                from && !self.jmap_session_url.is_empty()
                    && !self.oauth_issuer.is_empty()
                    && !self.oauth_client_id.is_empty()
            }
            "jmap" => from && !self.jmap_session_url.is_empty() && self.has_jmap_token(),
            _ => from && !self.host.trim().is_empty(),
        }
    }

    /// Whether the mail can be sent with `key`. The mode must be set up, and each sealed secret the
    /// mode uses must open. A sealed secret that cannot be opened makes the mail not configured.
    pub fn configured_for_with(&self, env: &MailEnv, key: &SettingsKey, org_id: Uuid) -> bool {
        self.configured_with(env) && self.for_sending(key, org_id).is_ok()
    }

    /// A link to the portal with `fragment` after the `#`. The base is the portal address in the
    /// mail form. `None` when that is empty, so no link is made without one.
    pub fn portal_link(&self, fragment: &str) -> Option<String> {
        let base = self.login_url.split('#').next().unwrap_or("").trim().trim_end_matches('/');
        if base.is_empty() {
            return None;
        }
        Some(format!("{base}/#{fragment}"))
    }

    /// The settings a send uses, as a [`SendableMail`]. Each secret the mode needs is opened or taken
    /// as it is stored (see [`secret_for_send`]). The result holds the secrets in plain text in
    /// memory only, and it is never stored. This is the only way to build a `SendableMail`. Call it
    /// before anything is written, so a refused key creates no row.
    pub fn for_sending(&self, key: &SettingsKey, org_id: Uuid) -> Result<SendableMail, PdmError> {
        let mut s = self.clone();
        match self.mode.as_str() {
            // A connected JMAP account sends with its access token, not the static token.
            "jmap" if self.jmap_auth == "oidc" => {}
            "jmap" => {
                s.jmap_token = secret_for_send(key, Purpose::MailJmapToken, org_id, &self.jmap_token, &self.jmap_token_sealed)?;
            }
            "gmail_api" | "gmail_signed_in" => {}
            _ => {
                if !self.username.is_empty() {
                    s.password = secret_for_send(key, Purpose::MailPassword, org_id, &self.password, &self.password_sealed)?;
                }
            }
        }
        Ok(SendableMail(s))
    }

    /// The settings for the portal, with no secret. Each secret shows only its state (see
    /// [`secret_state`]), never a value.
    pub fn public(&self, org_id: Uuid, key: &SettingsKey) -> Value {
        self.public_with(&MailEnv::from_env(), org_id, key)
    }

    /// `public`, with the key file taken from `env`. For the Gmail API the answer holds the
    /// client email and the client ID from the key file, or the reason the file cannot be used.
    pub fn public_with(&self, env: &MailEnv, org_id: Uuid, key: &SettingsKey) -> Value {
        let gmail = match read_service_account(env) {
            Ok(k) => json!({
                "key_file_set": true, "client_email": k.client_email, "client_id": k.client_id,
                "problem": Value::Null,
            }),
            Err(problem) => json!({
                "key_file_set": env.gmail_key_file.is_some(), "client_email": Value::Null,
                "client_id": Value::Null, "problem": problem,
            }),
        };
        let password_state = secret_state(key, Purpose::MailPassword, org_id, &self.password, &self.password_sealed);
        let jmap_token_state = secret_state(key, Purpose::MailJmapToken, org_id, &self.jmap_token, &self.jmap_token_sealed);
        let secrets_plain = !self.password.is_empty() || !self.jmap_token.is_empty();
        let oauth_secret_state = secret_state(key, Purpose::MailOAuthClientSecret, org_id, "", &self.oauth_client_secret_sealed);
        json!({
            "jmap_auth": self.jmap_auth,
            "oauth_issuer": self.oauth_issuer,
            "oauth_client_id": self.oauth_client_id,
            "oauth_scopes": self.oauth_scopes,
            "oauth_client_secret_set": oauth_secret_state != "none",
            "oauth_client_secret_state": oauth_secret_state,
            "mode": self.mode,
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "from": self.from,
            "tls": self.tls,
            "login_url": self.login_url,
            "password_set": password_state != "none",
            "password_state": password_state,
            "jmap_session_url": self.jmap_session_url,
            "jmap_token_set": jmap_token_state != "none",
            "jmap_token_state": jmap_token_state,
            "secrets_key": key.status_label(),
            "secrets_plain": secrets_plain,
            "gmail": gmail,
            "configured": self.configured_for_with(env, key, org_id),
        })
    }
}

/// Mail settings with every secret the send needs already opened. Only [`MailSettings::for_sending`]
/// builds one, so a send never runs on the stored form, where a secret may still be sealed. Debug
/// prints no field.
pub struct SendableMail(MailSettings);

impl SendableMail {
    /// The settings for the portal address and the sender's address. The settings hold the opened
    /// secrets, so never print or log them.
    pub fn as_settings(&self) -> &MailSettings {
        &self.0
    }

    /// Puts the access token of a connected mailbox into the send. JMAP takes it as its bearer
    /// token. The caller takes the token from the connection just before the send.
    pub fn use_oauth_token(&mut self, token: String) {
        if self.0.mode == "jmap" {
            self.0.jmap_token = token.clone();
        }
        self.0.oauth_access_token = token;
    }

    /// Settings for a unit test, which sends without the stored form or a key.
    #[cfg(test)]
    pub fn for_test(settings: MailSettings) -> Self {
        Self(settings)
    }
}

impl std::fmt::Debug for SendableMail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SendableMail(<redacted>)")
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Send one plain-text message with the org's opened settings. The key file comes from the
/// environment.
pub async fn send_mail(
    sendable: &SendableMail,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), PdmError> {
    send_mail_with(sendable, &MailEnv::from_env(), to, subject, body).await
}

/// Send one plain-text message. `env` gives the key file, and in tests the Google and JMAP
/// addresses.
pub async fn send_mail_with(
    sendable: &SendableMail,
    env: &MailEnv,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), PdmError> {
    let settings = &sendable.0;
    if !settings.configured_with(env) {
        return Err(PdmError::BadRequest(
            "mail server is not configured — set it in Settings".into(),
        ));
    }
    let from: Mailbox = settings
        .from
        .parse()
        .map_err(|e| PdmError::BadRequest(format!("mail from address: {e}")))?;
    let to_box: Mailbox = to
        .parse()
        .map_err(|e| PdmError::BadRequest(format!("mail to address: {e}")))?;
    if settings.mode == "jmap" {
        return jmap_send(sendable, env, &from, &to_box, subject, body).await;
    }
    let email = build_message(&from, &to_box, subject, body)?;
    if settings.mode == "gmail_signed_in" {
        return gmail_signed_in_send(sendable, env, &email).await;
    }
    if settings.mode == "gmail_api" {
        return gmail_send(sendable, env, &from, &email).await;
    }
    smtp_send(sendable, email).await
}

// ── SMTP ─────────────────────────────────────────────────────────────────

/// The plain-text message for every mode. Mailboxes are parsed before this, so a line break in
/// an address cannot reach a header.
fn build_message(from: &Mailbox, to: &Mailbox, subject: &str, body: &str) -> Result<Message, PdmError> {
    Message::builder()
        .from(from.clone())
        .to(to.clone())
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())
        .map_err(|e| PdmError::Internal(format!("mail message: {e}")))
}

async fn smtp_send(sendable: &SendableMail, email: Message) -> Result<(), PdmError> {
    let settings = &sendable.0;
    let mut builder = match settings.tls.as_str() {
        "tls" => AsyncSmtpTransport::<Tokio1Executor>::relay(&settings.host)
            .map_err(|e| PdmError::BadRequest(format!("smtp tls: {e}")))?,
        "none" => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&settings.host),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&settings.host)
            .map_err(|e| PdmError::BadRequest(format!("smtp starttls: {e}")))?,
    };
    builder = builder.port(settings.port);
    if !settings.username.is_empty() {
        builder = builder.credentials(Credentials::new(
            settings.username.clone(),
            settings.password.clone(),
        ));
    }
    let transport = builder.build();
    transport
        .send(email)
        .await
        .map_err(|e| PdmError::Internal(format!("smtp send: {e}")))?;
    Ok(())
}

// ── HTTP senders (Gmail API, JMAP) ───────────────────────────────────────

/// The client for the HTTP senders. A request takes 30 seconds at most. Redirects are not
/// followed, so a token is never sent to another address.
fn http_client() -> Result<reqwest::Client, PdmError> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| PdmError::Internal(format!("http client: {e}")))
}

/// An address must start with `https://`. `allow_http` lets tests use a local `http://` server.
pub fn check_https_url(url: &str, what: &str, allow_http: bool) -> Result<(), PdmError> {
    let ok = match reqwest::Url::parse(url) {
        Ok(u) => u.scheme() == "https" || (allow_http && u.scheme() == "http"),
        Err(_) => false,
    };
    if ok {
        Ok(())
    } else {
        Err(PdmError::BadRequest(format!("{what} must be an https:// address")))
    }
}

/// Whether two addresses share a scheme, host and port. Hosts compare without case. A missing
/// port means the scheme's default port.
fn same_origin(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (reqwest::Url::parse(a), reqwest::Url::parse(b)) else {
        return false;
    };
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Trim a server's text for an error message, and remove each secret the text repeats.
fn safe_text(text: &str, secrets: &[&str]) -> String {
    let mut out = text.trim().to_string();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        out = out.replace(secret, "[removed]");
    }
    if out.chars().count() > 300 {
        format!("{}…", out.chars().take(300).collect::<String>())
    } else {
        out
    }
}

fn not_sent(what: impl std::fmt::Display) -> PdmError {
    PdmError::BadRequest(format!("mail not sent: {what}"))
}

// ── Sealed secrets ───────────────────────────────────────────────────────

/// The refusal for a save or a send that needs the key. Call it only when the key is not ready.
fn key_refusal(key: &SettingsKey) -> PdmError {
    match key {
        SettingsKey::Broken(_) => PdmError::conflict_because("settings_key_broken", KEY_BROKEN_MESSAGE),
        _ => PdmError::conflict_because("settings_key_not_set", KEY_NOT_SET_MESSAGE),
    }
}

fn seal_value(key: &LessSafeKey, purpose: Purpose, org_id: Uuid, plain: &str) -> Result<String, PdmError> {
    secrets::seal(key, purpose, org_id, plain)
        .map_err(|_| PdmError::Internal("the mail secret could not be sealed".into()))
}

/// The stored pair `(plain, sealed)` after a save. `typed` is the value from the form, where a
/// blank value means none. A new value is sealed when the key is ready. With no key set, a new
/// value is stored in plain text, as before the settings key existed, unless `require_key` is on.
/// With `require_key` on and no key set, a new value is refused. With a broken key, a new value
/// is refused, because the operator meant to seal it. Without a new value, a legacy plain value is
/// sealed when the key is ready. Otherwise both stored values stay as they are.
pub fn secret_for_save(
    key: &SettingsKey,
    purpose: Purpose,
    org_id: Uuid,
    typed: Option<&str>,
    plain: &str,
    sealed: &str,
    require_key: bool,
) -> Result<(String, String), PdmError> {
    let typed = typed.map(str::trim).filter(|t| !t.is_empty());
    match (typed, key.ready()) {
        (Some(new), Some(ready)) => Ok((String::new(), seal_value(ready, purpose, org_id, new)?)),
        (Some(new), None) if matches!(key, SettingsKey::NotSet) && !require_key => Ok((new.to_string(), String::new())),
        (Some(_), None) if matches!(key, SettingsKey::NotSet) => {
            Err(PdmError::conflict_because("settings_key_not_set", KEY_REQUIRED_MESSAGE))
        }
        (Some(_), None) => Err(key_refusal(key)),
        (None, Some(ready)) if !plain.is_empty() => Ok((String::new(), seal_value(ready, purpose, org_id, plain)?)),
        (None, _) => Ok((plain.to_string(), sealed.to_string())),
    }
}

/// The secret a send uses. A sealed value opens with the ready key. Without one, the legacy plain
/// value is used whatever the key state.
fn secret_for_send(
    key: &SettingsKey,
    purpose: Purpose,
    org_id: Uuid,
    plain: &str,
    sealed: &str,
) -> Result<String, PdmError> {
    if sealed.is_empty() {
        return Ok(plain.to_string());
    }
    let Some(ready) = key.ready() else {
        return Err(key_refusal(key));
    };
    secrets::open(ready, purpose, org_id, sealed)
        .map_err(|_| PdmError::conflict_because("settings_secret_unreadable", SECRET_UNREADABLE_MESSAGE))
}

/// The state of one secret for the portal: `none`, `plain` (legacy), `sealed`, or `unreadable`
/// (a sealed value that does not open with the current key, or no ready key).
fn secret_state(key: &SettingsKey, purpose: Purpose, org_id: Uuid, plain: &str, sealed: &str) -> &'static str {
    if !sealed.is_empty() {
        let opens = key
            .ready()
            .is_some_and(|ready| secrets::open(ready, purpose, org_id, sealed).is_ok());
        return if opens { "sealed" } else { "unreadable" };
    }
    if plain.is_empty() { "none" } else { "plain" }
}

/// The stored client secret after a save. It is only ever sealed. A new value needs a ready key:
/// with no key or a broken key the save is refused, because the secret protects a long-lived grant
/// to send as the company. Without a new value, the stored sealed value stays.
pub fn oauth_client_secret_for_save(
    key: &SettingsKey,
    org_id: Uuid,
    typed: Option<&str>,
    sealed: &str,
) -> Result<String, PdmError> {
    match typed.map(str::trim).filter(|t| !t.is_empty()) {
        Some(new) => {
            let ready = key.ready().ok_or_else(|| key_refusal(key))?;
            seal_value(ready, Purpose::MailOAuthClientSecret, org_id, new)
        }
        None => Ok(sealed.to_string()),
    }
}

/// The client secret a token refresh or a connect uses. An empty stored value means a public
/// client, and gives an empty secret. A sealed value needs the ready key.
pub fn oauth_client_secret_for_send(key: &SettingsKey, org_id: Uuid, sealed: &str) -> Result<String, PdmError> {
    secret_for_send(key, Purpose::MailOAuthClientSecret, org_id, "", sealed)
}

/// The JMAP check after a connect: one session read, then an Identity for the From address. A
/// missing identity answers `mail_identity_missing`. The token is the new access token, not one
/// from the store.
pub async fn check_jmap_identity(settings: &MailSettings, env: &MailEnv, token: &str) -> Result<(), PdmError> {
    let from: Mailbox = settings
        .from
        .parse()
        .map_err(|e| PdmError::BadRequest(format!("mail from address: {e}")))?;
    check_https_url(&settings.jmap_session_url, "the JMAP session address", env.allow_http)?;
    let client = http_client()?;
    let resp = client
        .get(&settings.jmap_session_url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| not_sent(format!("JMAP session: {}", e.without_url())))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(not_sent(format!("the JMAP server refused the session request ({status})")));
    }
    let session: Value = resp
        .json()
        .await
        .map_err(|_| not_sent("the JMAP session is not JSON"))?;
    let api_url = session["apiUrl"].as_str().unwrap_or("").to_string();
    check_https_url(&api_url, "the JMAP server's apiUrl", env.allow_http)?;
    if !same_origin(&settings.jmap_session_url, &api_url) {
        return Err(not_sent(
            "the JMAP server's apiUrl must have the same scheme, host and port as the session address",
        ));
    }
    let sub_acct = session["primaryAccounts"]["urn:ietf:params:jmap:submission"]
        .as_str()
        .ok_or_else(|| not_sent("the JMAP account cannot send mail. It has no submission account."))?;
    let answers = jmap_call(
        &client,
        &api_url,
        token,
        json!([["Identity/get", { "accountId": sub_acct }, "i"]]),
    )
    .await?;
    let want = from.email.to_string().to_lowercase();
    let found = jmap_answer(&answers, "i")
        .and_then(|r| r["list"].as_array())
        .is_some_and(|list| {
            list.iter()
                .any(|i| i["email"].as_str().is_some_and(|e| e.to_lowercase() == want))
        });
    if found {
        Ok(())
    } else {
        Err(PdmError::conflict_because(
            "mail_identity_missing",
            format!("The JMAP account has no identity for {}.", from.email),
        ))
    }
}

/// Seals the legacy plain mail secrets in one org's stored settings. Returns the new settings and
/// whether a secret was sealed. It needs no database, so the tests run it alone.
pub fn seal_legacy_mail_secrets(
    settings_mail: &Value,
    key: &LessSafeKey,
    org_id: Uuid,
) -> Result<(Value, bool), secrets::SealError> {
    let mut out = settings_mail.clone();
    let mut changed = false;
    let fields = [
        ("password", "password_sealed", Purpose::MailPassword),
        ("jmap_token", "jmap_token_sealed", Purpose::MailJmapToken),
    ];
    for (plain_field, sealed_field, purpose) in fields {
        // The legacy key goes whenever it is present, even when its value is empty.
        if settings_mail.get(plain_field).is_none() {
            continue;
        }
        let plain = settings_mail.get(plain_field).and_then(Value::as_str).unwrap_or("");
        let sealed = if plain.is_empty() {
            None
        } else {
            Some(secrets::seal(key, purpose, org_id, plain)?)
        };
        if let Some(obj) = out.as_object_mut() {
            if let Some(sealed) = sealed {
                obj.insert(sealed_field.to_string(), Value::String(sealed));
            }
            obj.remove(plain_field);
        }
        changed = true;
    }
    Ok((out, changed))
}

/// What the start-up check found in the saved mail secrets. It holds counts only.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SecretsAtStart {
    /// Orgs whose plain mail secret was sealed at this start.
    pub sealed_orgs: usize,
    /// Orgs whose mail settings still hold a plain secret.
    pub plain_orgs: usize,
    /// Sealed mail secrets stored (the password and the token count apart).
    pub sealed_values: usize,
    /// Sealed mail secrets that do not open with the ready key. Zero when the key is not ready.
    pub unopened_values: usize,
}

/// Seals the legacy plain mail secrets when the key is ready, in one transaction. Then it counts
/// the stored secrets and tries to open each sealed one. Without a ready key it changes nothing.
pub async fn settle_mail_secrets(pool: &PgPool, key: &SettingsKey) -> Result<SecretsAtStart, PdmError> {
    let mut report = SecretsAtStart::default();
    if let Some(ready) = key.ready() {
        let mut tx = pool.begin().await.map_err(PdmError::Db)?;
        for (org_id, mail) in pdm_db::mail_settings_with_plain_secrets(&mut tx).await? {
            let (sealed, changed) = seal_legacy_mail_secrets(&mail, ready, org_id)
                .map_err(|_| PdmError::Internal("a saved mail secret could not be sealed".into()))?;
            if changed {
                pdm_db::set_mail_settings_tx(&mut tx, org_id, &sealed).await?;
                report.sealed_orgs += 1;
            }
        }
        tx.commit().await.map_err(PdmError::Db)?;
    }
    for (org_id, mail) in pdm_db::all_mail_settings(pool).await? {
        let plain_here = ["password", "jmap_token"]
            .iter()
            .any(|field| mail.get(*field).and_then(Value::as_str).is_some_and(|s| !s.is_empty()));
        if plain_here {
            report.plain_orgs += 1;
        }
        for (field, purpose) in [
            ("password_sealed", Purpose::MailPassword),
            ("jmap_token_sealed", Purpose::MailJmapToken),
        ] {
            let Some(stored) = mail.get(field).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            report.sealed_values += 1;
            if key
                .ready()
                .is_some_and(|ready| secrets::open(ready, purpose, org_id, stored).is_err())
            {
                report.unopened_values += 1;
            }
        }
    }
    Ok(report)
}

// ── Gmail API through a service account ──────────────────────────────────

/// The fields this sender reads from Google's service account key file. The private key is never
/// shown.
#[derive(Deserialize)]
struct ServiceAccountKey {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    client_email: String,
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    private_key: String,
    #[serde(default)]
    token_uri: String,
    /// SHA-256 of the key file's content, set by `read_service_account`. A rotated key file gets a
    /// new cache key, so its first send asks Google for a new token.
    #[serde(skip)]
    fingerprint: String,
}

/// Read the key file that `env` names. The error text never quotes the file.
fn read_service_account(env: &MailEnv) -> Result<ServiceAccountKey, String> {
    let Some(path) = &env.gmail_key_file else {
        return Err(format!(
            "the Gmail API needs a service account key file on the server ({GMAIL_KEY_ENV})"
        ));
    };
    let text = std::fs::read_to_string(path).map_err(|e| {
        format!("the service account key file cannot be read ({})", e.kind())
    })?;
    let mut key: ServiceAccountKey = serde_json::from_str(&text)
        .map_err(|_| "the service account key file is not a JSON key file".to_string())?;
    key.fingerprint = crate::oidc_routes::sha256_hex(&text);
    if key.kind != "service_account" || key.client_email.is_empty() || key.private_key.is_empty() {
        return Err(
            "the key file is not a service account key. It needs type service_account, client_email and private_key"
                .into(),
        );
    }
    Ok(key)
}

/// The DER bytes of a PKCS#8 private key in PEM form, as Google writes it.
fn pkcs8_der(pem: &str) -> Result<Vec<u8>, String> {
    if !pem.contains("-----BEGIN PRIVATE KEY-----") {
        return Err(KEY_UNREADABLE.into());
    }
    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    STANDARD.decode(body).map_err(|_| KEY_UNREADABLE.into())
}

/// The signed assertion (a JWT, RS256) that the service account trades for an access token. It
/// acts as `sub` with the `gmail.send` scope and is valid for one hour.
fn sign_assertion(key: &ServiceAccountKey, sub: &str, aud: &str, now: i64) -> Result<String, String> {
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
    let claims = json!({
        "iss": key.client_email, "scope": GMAIL_SEND_SCOPE, "aud": aud, "sub": sub,
        "iat": now, "exp": now + 3600,
    });
    let signing_input = format!("{header}.{}", URL_SAFE_NO_PAD.encode(claims.to_string()));
    let pair = ring::signature::RsaKeyPair::from_pkcs8(&pkcs8_der(&key.private_key)?)
        .map_err(|_| KEY_UNREADABLE.to_string())?;
    let mut sig = vec![0; pair.public().modulus_len()];
    pair.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        signing_input.as_bytes(),
        &mut sig,
    )
    .map_err(|_| "signing the service account assertion failed".to_string())?;
    Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

/// The access token for `sub`, from Google's token endpoint. No error holds the assertion, the
/// private key or the token.
async fn gmail_access_token(
    client: &reqwest::Client,
    key: &ServiceAccountKey,
    sub: &str,
    env: &MailEnv,
) -> Result<(String, u64), PdmError> {
    let aud = match key.token_uri.trim() {
        "" => GOOGLE_TOKEN_URI.to_string(),
        uri => uri.to_string(),
    };
    check_https_url(&aud, "the key file's token_uri", env.allow_http)?;
    let assertion = sign_assertion(key, sub, &aud, chrono::Utc::now().timestamp()).map_err(not_sent)?;
    let resp = client
        .post(&aud)
        .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={assertion}"
        ))
        .send()
        .await
        .map_err(|e| not_sent(format!("Google sign-in: {}", e.without_url())))?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let why = format!(
            "{} {}",
            v["error"].as_str().unwrap_or(""),
            v["error_description"].as_str().unwrap_or("")
        );
        let why = safe_text(&why, &[assertion.as_str(), key.private_key.as_str()]);
        return Err(not_sent(format!(
            "Google refused the service account ({status}): {why}. Check that client ID {} has domain-wide delegation of {GMAIL_SEND_SCOPE}. Check that {sub} is a Workspace user.",
            key.client_id
        )));
    }
    let token = v["access_token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .ok_or_else(|| not_sent("Google sent no access token"))?;
    // A missing lifetime keeps no cache entry (see `GmailTokenCache::put`).
    Ok((token, v["expires_in"].as_u64().unwrap_or(0)))
}

/// Gmail access tokens of the service account, kept until 60 seconds before they expire. The key
/// is the token address, the service account, the sender and the key file's fingerprint, so no two
/// keys share a token.
static GMAIL_TOKENS: std::sync::OnceLock<std::sync::Mutex<GmailTokenCache>> = std::sync::OnceLock::new();

/// The cached tokens by key, each with the instant it stops being usable.
#[derive(Default)]
struct GmailTokenCache {
    entries: std::collections::HashMap<String, (String, std::time::Instant)>,
}

impl GmailTokenCache {
    /// The token for `key` while it is usable at `now`.
    fn get(&self, key: &str, now: std::time::Instant) -> Option<String> {
        self.entries
            .get(key)
            .filter(|(_, until)| *until > now)
            .map(|(token, _)| token.clone())
    }

    /// Keeps a token for its lifetime less 60 seconds. A lifetime of 60 seconds or less keeps nothing.
    fn put(&mut self, key: String, token: String, lifetime: Duration, now: std::time::Instant) {
        // Entries that are no longer usable go first, so the map keeps only live tokens.
        self.entries.retain(|_, (_, until)| *until > now);
        match lifetime.checked_sub(Duration::from_secs(60)) {
            Some(usable) if !usable.is_zero() => {
                self.entries.insert(key, (token, now + usable));
            }
            _ => {
                self.entries.remove(&key);
            }
        }
    }
}

/// A Gmail access token for the sender, from the cache when it is still usable.
async fn cached_gmail_token(
    client: &reqwest::Client,
    key: &ServiceAccountKey,
    sub: &str,
    env: &MailEnv,
) -> Result<String, PdmError> {
    let cache_key = format!("{}|{}|{}|{}", key.token_uri, key.client_email, sub, key.fingerprint);
    let now = std::time::Instant::now();
    let cache = GMAIL_TOKENS.get_or_init(|| std::sync::Mutex::new(GmailTokenCache::default()));
    let hit = cache.lock().ok().and_then(|c| c.get(&cache_key, now));
    if let Some(token) = hit {
        return Ok(token);
    }
    let (token, lifetime) = gmail_access_token(client, key, sub, env).await?;
    if let Ok(mut c) = cache.lock() {
        c.put(cache_key, token.clone(), Duration::from_secs(lifetime), now);
    }
    Ok(token)
}

/// Send the message as the From address's user, through the Gmail API with the service account.
async fn gmail_send(
    sendable: &SendableMail,
    env: &MailEnv,
    from: &Mailbox,
    email: &Message,
) -> Result<(), PdmError> {
    // The Gmail sender holds no secret of its own. It takes the same type as the other senders.
    let _ = &sendable.0.mode;
    let key = read_service_account(env).map_err(not_sent)?;
    let sub = from.email.to_string();
    let client = http_client()?;
    let token = cached_gmail_token(&client, &key, &sub, env).await?;
    gmail_post(&client, env, &token, email).await
}

/// The send as the signed-in account. The access token comes from the connection, which the
/// caller resolved before the send.
async fn gmail_signed_in_send(sendable: &SendableMail, env: &MailEnv, email: &Message) -> Result<(), PdmError> {
    let token = sendable.0.oauth_access_token.as_str();
    if token.is_empty() {
        return Err(not_sent("the mailbox sign-in is missing for this send"));
    }
    let client = http_client()?;
    gmail_post(&client, env, token, email).await
}

/// Posts one message to the Gmail API's send method with a bearer token. No error holds the token.
async fn gmail_post(client: &reqwest::Client, env: &MailEnv, token: &str, email: &Message) -> Result<(), PdmError> {
    let api = env.gmail_api_url.trim_end_matches('/');
    check_https_url(api, "the Gmail API address", env.allow_http)?;
    let resp = client
        .post(format!("{api}/gmail/v1/users/me/messages/send"))
        .bearer_auth(token)
        .json(&json!({ "raw": URL_SAFE.encode(email.formatted()) }))
        .send()
        .await
        .map_err(|e| not_sent(format!("Gmail: {}", e.without_url())))?;
    let status = resp.status();
    if !status.is_success() {
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        let message = safe_text(v["error"]["message"].as_str().unwrap_or(""), &[token]);
        return Err(not_sent(format!("Gmail refused the message ({status}): {message}")));
    }
    Ok(())
}

// ── JMAP (RFC 8620, RFC 8621) ────────────────────────────────────────────

/// One JMAP request. It returns the method answers, or the first error.
async fn jmap_call(
    client: &reqwest::Client,
    api_url: &str,
    token: &str,
    calls: Value,
) -> Result<Vec<Value>, PdmError> {
    let resp = client
        .post(api_url)
        .bearer_auth(token)
        .json(&json!({ "using": JMAP_USING, "methodCalls": calls }))
        .send()
        .await
        .map_err(|e| not_sent(format!("JMAP: {}", e.without_url())))?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let detail = safe_text(v["detail"].as_str().unwrap_or(""), &[token]);
        return Err(not_sent(format!(
            "the JMAP server refused the request ({status}): {detail}"
        )));
    }
    let answers = v["methodResponses"].as_array().cloned().unwrap_or_default();
    for a in &answers {
        if a[0] == "error" {
            let description = safe_text(a[1]["description"].as_str().unwrap_or(""), &[token]);
            return Err(not_sent(format!(
                "the JMAP server answered {} with an error: {} {}",
                a[2].as_str().unwrap_or("?"),
                a[1]["type"].as_str().unwrap_or(""),
                description
            )));
        }
    }
    Ok(answers)
}

fn jmap_answer<'a>(answers: &'a [Value], tag: &str) -> Option<&'a Value> {
    answers.iter().find(|a| a[2] == tag).map(|a| &a[1])
}

/// Escape a JSON Pointer segment (RFC 6901) for a JMAP patch path.
fn pointer_segment(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}

/// Create the message in the JMAP account, then submit it from the matching identity. The
/// message is kept in Sent after it is submitted.
async fn jmap_send(
    sendable: &SendableMail,
    env: &MailEnv,
    from: &Mailbox,
    to: &Mailbox,
    subject: &str,
    body: &str,
) -> Result<(), PdmError> {
    let settings = &sendable.0;
    check_https_url(&settings.jmap_session_url, "the JMAP session address", env.allow_http)?;
    let client = http_client()?;
    let token = settings.jmap_token.as_str();
    let resp = client
        .get(&settings.jmap_session_url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| not_sent(format!("JMAP session: {}", e.without_url())))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(not_sent(format!(
            "the JMAP server refused the session request ({status}). Check the token."
        )));
    }
    let session: Value = resp
        .json()
        .await
        .map_err(|_| not_sent("the JMAP session is not JSON"))?;
    let api_url = session["apiUrl"].as_str().unwrap_or("").to_string();
    check_https_url(&api_url, "the JMAP server's apiUrl", env.allow_http)?;
    // The token goes to apiUrl, so it must answer on the address the session answered on.
    if !same_origin(&settings.jmap_session_url, &api_url) {
        return Err(not_sent(
            "the JMAP server's apiUrl must have the same scheme, host and port as the session address",
        ));
    }
    let mail_acct = session["primaryAccounts"]["urn:ietf:params:jmap:mail"].as_str();
    let sub_acct = session["primaryAccounts"]["urn:ietf:params:jmap:submission"].as_str();
    let (Some(mail_acct), Some(sub_acct)) = (mail_acct, sub_acct) else {
        return Err(not_sent(
            "the JMAP account cannot send mail. It has no mail or submission account.",
        ));
    };

    // Who may send as the From address, and where the message is kept.
    let answers = jmap_call(
        &client,
        &api_url,
        token,
        json!([
            ["Identity/get", { "accountId": sub_acct }, "i"],
            ["Mailbox/get", { "accountId": mail_acct, "ids": null, "properties": ["role"] }, "m"],
        ]),
    )
    .await?;
    let want = from.email.to_string().to_lowercase();
    let identity = jmap_answer(&answers, "i")
        .and_then(|r| r["list"].as_array())
        .and_then(|l| {
            l.iter()
                .find(|i| i["email"].as_str().is_some_and(|e| e.to_lowercase() == want))
        })
        .and_then(|i| i["id"].as_str())
        .ok_or_else(|| not_sent(format!("the JMAP account has no sending identity for {want}")))?
        .to_string();
    let boxes = jmap_answer(&answers, "m")
        .and_then(|r| r["list"].as_array())
        .cloned()
        .unwrap_or_default();
    let role = |r: &str| {
        boxes
            .iter()
            .find(|b| b["role"] == r)
            .and_then(|b| b["id"].as_str())
            .map(str::to_string)
    };
    let (drafts, sent) = (role("drafts"), role("sent"));
    let Some(keep_in) = drafts.clone().or_else(|| sent.clone()) else {
        return Err(not_sent(
            "the JMAP account has neither a Drafts nor a Sent mailbox",
        ));
    };
    let mut on_sent = serde_json::Map::new();
    on_sent.insert("keywords/$draft".into(), Value::Null);
    if let (Some(d), Some(s)) = (&drafts, &sent) {
        on_sent.insert(format!("mailboxIds/{}", pointer_segment(d)), Value::Null);
        on_sent.insert(format!("mailboxIds/{}", pointer_segment(s)), Value::Bool(true));
    }
    let name = |m: &Mailbox| m.name.clone().unwrap_or_default();
    let answers = jmap_call(
        &client,
        &api_url,
        token,
        json!([
            ["Email/set", { "accountId": mail_acct, "create": { "m": {
                "mailboxIds": { keep_in: true },
                "keywords": { "$draft": true, "$seen": true },
                "from": [{ "name": name(from), "email": from.email.to_string() }],
                "to": [{ "name": name(to), "email": to.email.to_string() }],
                "subject": subject,
                "bodyValues": { "b": { "value": body } },
                "textBody": [{ "partId": "b", "type": "text/plain" }],
            } } }, "e"],
            ["EmailSubmission/set", {
                "accountId": sub_acct,
                "create": { "s": { "emailId": "#m", "identityId": identity } },
                "onSuccessUpdateEmail": { "#s": on_sent },
            }, "s"],
        ]),
    )
    .await?;
    for (tag, id, what) in [("e", "m", "the message"), ("s", "s", "the sending")] {
        let r = jmap_answer(&answers, tag);
        if r.and_then(|r| r["created"][id].as_object()).is_none() {
            let why = r.map(|r| &r["notCreated"][id]).cloned().unwrap_or(Value::Null);
            let description = safe_text(why["description"].as_str().unwrap_or(""), &[token]);
            return Err(not_sent(format!(
                "the JMAP server did not accept {what}: {} {}",
                why["type"].as_str().unwrap_or("?"),
                description
            )));
        }
    }
    Ok(())
}

/// The invitation for a company sign-in account. It holds no link and no password. `portal` is the
/// portal address and `button` the company sign-in button text.
pub fn sso_invite_body(display_name: &str, portal: &str, button: &str) -> String {
    // A line break in a name would split the greeting, so each one becomes a space.
    let name: String = display_name.chars().map(|c| if c == '\r' || c == '\n' { ' ' } else { c }).collect();
    format!(
        "Hello {name},\n\n\
A PDM admin made an account for you.\n\
Sign in at {portal} with \"{button}\".\n\
You do not need a PDM password.\n"
    )
}

/// The mail that invites a user. It holds a one-time link to choose a password, and the time the
/// link stops working.
pub fn invite_link_body(org_name: &str, email: &str, link: &str, until: &str) -> String {
    format!(
        "You have been invited to {org_name} on Foundry PDM.\n\n\
Your account email is {email}.\n\n\
Choose your password with this link. It works once, until {until}:\n\n\
{link}\n\n\
If the link has expired, ask your administrator for a new one.\n"
    )
}

/// The mail that carries a new password link an administrator made for a user who has a password.
pub fn reset_link_body(org_name: &str, email: &str, link: &str, until: &str) -> String {
    format!(
        "An administrator sent you a new password link for {org_name} on Foundry PDM.\n\n\
Your account email is {email}.\n\n\
Choose a new password with this link. It works once, until {until}:\n\n\
{link}\n\n\
If you did not expect this mail, ignore it. Your password stays the same until you use the link.\n"
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use axum::Json;
    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};
    use std::sync::{Arc, Mutex};

    fn settings(login_url: &str) -> MailSettings {
        MailSettings::from_json(&json!({ "login_url": login_url }))
    }

    #[test]
    fn a_link_is_the_portal_address_with_the_token_in_the_fragment() {
        assert_eq!(
            settings("https://pdm.example.test").portal_link("pw=abc").as_deref(),
            Some("https://pdm.example.test/#pw=abc")
        );
        assert_eq!(
            settings(" https://pdm.example.test/#/items ").portal_link("pw=abc").as_deref(),
            Some("https://pdm.example.test/#pw=abc"),
            "a trailing slash or an old fragment is dropped"
        );
    }

    #[test]
    fn no_portal_address_means_no_link() {
        assert_eq!(settings("").portal_link("pw=abc"), None);
        assert_eq!(settings("   ").portal_link("pw=abc"), None);
        assert_eq!(settings("#/items").portal_link("pw=abc"), None);
    }

    #[test]
    fn the_company_sign_in_notice_names_the_portal_and_button_and_holds_no_link() {
        let body = sso_invite_body("Dana Ruiz", "https://pdm.example.com/", "Sign in with company account");
        assert!(body.starts_with("Hello Dana Ruiz,\n\nA PDM admin made an account for you.\n"));
        assert!(body.contains("Sign in at https://pdm.example.com/ with \"Sign in with company account\".\n"));
        assert!(body.ends_with("You do not need a PDM password.\n"));
        assert!(!body.contains("#pw="));
        // A name with line breaks stays on the greeting line.
        let split = sso_invite_body("Dana\r\nRuiz\nX", "https://pdm.example.com/", "B");
        assert!(split.starts_with("Hello Dana  Ruiz X,\n\n"));
    }

    #[test]
    fn the_invite_mail_carries_the_link_and_its_end_time_and_no_password() {
        let body = invite_link_body("Acme", "jo@example.test", "https://pdm.example.test/#pw=abc", "2026-12-04 10:00 UTC");
        assert!(body.contains("https://pdm.example.test/#pw=abc"));
        assert!(body.contains("until 2026-12-04 10:00 UTC"));
        assert!(body.contains("jo@example.test"));
        assert!(!body.to_lowercase().contains("temporary password"));
    }

    // A throwaway RSA key made for these tests only. It is used nowhere else.
    const TEST_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQC6GJDksyrRxccs
wVayzpR0edHVjBCsx+LOhMOZ+1edc2H2vFuq6u7JfNunnmZFSQxQCs1URJ5xZPMg
mT6D8XmU2T8JsnOSkCJ2o81ggjjIkuxfYTqBtwvVKh8SwOrO1w1rwxKvDaIN+K6J
G8dAe8pEHPKotKzjpZGh9/3cnAj7rCD6KXGIBeZS/frGL0oDWxOOUaFcj9e7l4TS
aJj52VN6CXe5XDvhU2GDID6ZtwM5TECyKWT+Cp6q9LysoUgL8Px8Vh6ZiMXDCO0Z
8ATJ9IoD13L4tMwT1VROH+PtbuRj5TgSPxBlKYfWaRLulI8+0/BqqxB3vAKPs4tZ
d7YMHMcRAgMBAAECggEAC7xi3tlhuOr1HaBvvEUE3beVARedMZhFeGqs/zf3lYli
QzIrwcKhHnnOTGrT3ki2CxIzUr4lE9ee8Y5Yf++pkDaHIDBt029djQfVeuGbfSKu
33D9RJLrnxzR6tfZtwOe6A3cTsfYUXM+Zo0m6q0j21nL/9GtGYomfgVqsA/zDRP5
LA/0j5eSxvgJebsTV2MjVR8Qw17pLAYvS5357abCCJtmQNN8fzTItWMT7Z7s66yo
monrPQ+7MU2vdJVw62gUgns4h7M9NbbDCSwEDF3gR2WjElDOCM1ZmRUlIPgPoMNZ
YIwRKrORXVGzQrZlfceDxtezHaxgwjQE8fpTTq+NNQKBgQDzBrILgCOd2KnzUYw8
k7OG48n8hJixCIDpPZuZ1I+N9cr1Ow0Z2Lc0BovXo4WCVFbeSgSIGIa6/HCGkrH4
Ihj2LjxeEw/gxVHdWFlLsHuKSSNRJWeKvAWo6fiBlrYxsO0ghgwfIp5F6Rmwxt/c
7rH51aX0WzmL3uot6KGRpNHRjwKBgQDEB9ZAtW7NncULACeZw71ujAfOURRKoQqi
KMJ+tEQni7ZPsC/09cNEdLn7BKJzC2M/5Mw9Zqm4IqmTjYWsJvqnkDUw4+SNeNrB
OEN2Hj8rIfawalIAw3Cgxcm3j9GfgilTc1VWTJhCzRjXAt9cZAPjPAs+ls+9FLXY
NPw3ykhNXwKBgQDAUO4Yd8C3qrti14eYcHHDLwOqluuWPNp2uNAnvbQUbQu9YIuP
hpYDz6JedQK0DjXoFr7bTD1iP150wCWh7KnANvqCn6cTAlM0TDPt160L07DlCCqV
+RCpiO2k7zUiwZYFBM8W3HhPbpVr9RU2apXg1RdM9dvmOfMrfUpOTRXVNQKBgQCg
EKogskUkfePsBJdRVeQzBQJGtCu2eGLfYBrYLMfN5qXZ0cqG4botBobp8bHX8H99
J4yhwldo9Fy1EAULOdTHx9e28Q6pefpddVyYcUAxLw1opZgJ6Yvoqzf3u+Z1sWmf
K3iN/AMD4MacokrR/RSzkk64L5q3ENcfELy1rWV2TwKBgQC28E0eZ8fdGXMdtIxe
4jQTHBg78aGDam7AJuHKtfdZbiegot1w/3gCxS/lYaCBWtS1pKTaCh3w6xi++tjL
fGdmOIcZbKm0+wEy14Hi9HvjI2BXoDNZz8M9H+ro8M4VVbKSJzYuxbFcc/djJxsi
rvel7zfolu/MAEl9/UFb16Kx0A==
-----END PRIVATE KEY-----
";

    #[derive(Default)]
    struct Seen {
        claims: Option<Value>,
        signature_ok: bool,
        raw_message: Option<String>,
        bearer: Option<String>,
        jmap_calls: Vec<Value>,
    }
    type Shared = Arc<Mutex<Seen>>;

    async fn serve(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    fn bearer(h: &HeaderMap) -> Option<String> {
        h.get("authorization")?.to_str().ok()?.strip_prefix("Bearer ").map(str::to_string)
    }

    /// The sendable form of settings with no sealed secret, for the send tests.
    fn sendable(settings: &MailSettings) -> SendableMail {
        SendableMail::for_test(settings.clone())
    }

    fn mode_settings(mode: &str, from: &str) -> MailSettings {
        MailSettings::from_json(&json!({ "mode": mode, "from": from }))
    }

    fn no_key_env(allow_http: bool) -> MailEnv {
        MailEnv { gmail_key_file: None, gmail_api_url: GMAIL_API.into(), allow_http }
    }

    /// A fake Google. The token endpoint checks the assertion's signature and claims. `refuse`
    /// makes it refuse, as Google does when delegation is missing. `echo_send` makes the Gmail
    /// endpoint refuse and repeat the bearer token in its error.
    async fn fake_google(seen: Shared, refuse: bool, echo_send: bool) -> String {
        let der = pkcs8_der(TEST_KEY).expect("der");
        let public = ring::signature::RsaKeyPair::from_pkcs8(&der)
            .expect("key")
            .public()
            .as_ref()
            .to_vec();
        let token = move |State(seen): State<Shared>, body: String| {
            let public = public.clone();
            async move {
                let assertion = body
                    .split('&')
                    .find_map(|kv| kv.strip_prefix("assertion="))
                    .unwrap_or("")
                    .to_string();
                let parts: Vec<&str> = assertion.split('.').collect();
                let ok = parts.len() == 3
                    && body.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer")
                    && ring::signature::UnparsedPublicKey::new(
                        &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                        &public,
                    )
                    .verify(
                        format!("{}.{}", parts[0], parts[1]).as_bytes(),
                        &URL_SAFE_NO_PAD.decode(parts[2]).unwrap_or_default(),
                    )
                    .is_ok();
                let claims: Value = serde_json::from_slice(
                    &URL_SAFE_NO_PAD.decode(parts.get(1).copied().unwrap_or("")).unwrap_or_default(),
                )
                .unwrap_or(Value::Null);
                {
                    let mut s = seen.lock().expect("lock");
                    s.signature_ok = ok;
                    s.claims = Some(claims);
                }
                if refuse || !ok {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({
                            "error": "unauthorized_client",
                            "error_description": "Client is unauthorized to retrieve access tokens using this method"
                        })),
                    )
                        .into_response();
                }
                Json(json!({ "access_token": "fake-access", "expires_in": 3600, "token_type": "Bearer" }))
                    .into_response()
            }
        };
        let send = move |State(seen): State<Shared>, headers: HeaderMap, Json(v): Json<Value>| async move {
            let raw = URL_SAFE.decode(v["raw"].as_str().unwrap_or("")).unwrap_or_default();
            let token = bearer(&headers).unwrap_or_default();
            {
                let mut s = seen.lock().expect("lock");
                s.bearer = Some(token.clone());
                s.raw_message = Some(String::from_utf8_lossy(&raw).to_string());
            }
            if echo_send {
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(json!({ "error": { "message": format!("token {token} is not accepted") } })),
                )
                    .into_response();
            }
            Json(json!({ "id": "msg-1" })).into_response()
        };
        serve(
            Router::new()
                .route("/token", post(token))
                .route("/gmail/v1/users/me/messages/send", post(send))
                .with_state(seen),
        )
        .await
    }

    fn key_file(dir: &std::path::Path, token_uri: &str) -> std::path::PathBuf {
        let p = dir.join("sa.json");
        std::fs::write(
            &p,
            json!({
                "type": "service_account",
                "client_email": "pdm-mail@example-test.iam.gserviceaccount.com",
                "client_id": "1234567890",
                "private_key": TEST_KEY,
                "token_uri": token_uri,
            })
            .to_string(),
        )
        .expect("write key");
        p
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("pdm-mail-test-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[tokio::test]
    async fn the_gmail_api_sends_as_the_from_user_with_a_signed_assertion() {
        let seen: Shared = Arc::default();
        let base = fake_google(seen.clone(), false, false).await;
        let dir = temp_dir("gmail");
        let env = MailEnv {
            gmail_key_file: Some(key_file(&dir, &format!("{base}/token"))),
            gmail_api_url: base.clone(),
            allow_http: true,
        };
        let s = mode_settings("gmail_api", "Foundry PDM <pdm@example.test>");
        assert!(s.configured_with(&env));
        send_mail_with(&sendable(&s), &env, "new.person@example.test", "Invitation", "Choose your password here.")
            .await
            .expect("sent");
        let seen = seen.lock().expect("lock");
        assert!(seen.signature_ok, "RS256 over header.claims with the key file's key");
        let c = seen.claims.clone().unwrap_or_default();
        assert_eq!(c["iss"], "pdm-mail@example-test.iam.gserviceaccount.com");
        assert_eq!(c["sub"], "pdm@example.test", "acts as the From address's user");
        assert_eq!(c["scope"], GMAIL_SEND_SCOPE);
        assert_eq!(c["aud"], format!("{base}/token"));
        assert_eq!(c["exp"].as_i64().unwrap_or(0) - c["iat"].as_i64().unwrap_or(0), 3600);
        assert_eq!(seen.bearer.as_deref(), Some("fake-access"));
        let raw = seen.raw_message.clone().unwrap_or_default();
        assert!(
            raw.contains("Subject: Invitation")
                && raw.contains("To: new.person@example.test")
                && raw.contains("Choose your password here."),
            "{raw}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_refused_service_account_says_what_to_check_and_never_shows_the_key() {
        let seen: Shared = Arc::default();
        let base = fake_google(seen.clone(), true, false).await;
        let dir = temp_dir("gmail-refused");
        let env = MailEnv {
            gmail_key_file: Some(key_file(&dir, &format!("{base}/token"))),
            gmail_api_url: base,
            allow_http: true,
        };
        let e = send_mail_with(&sendable(&mode_settings("gmail_api", "pdm@example.test")), &env, "a@example.test", "s", "b")
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            e.contains("unauthorized_client") && e.contains("1234567890") && e.contains("domain-wide delegation"),
            "{e}"
        );
        assert!(!e.contains("PRIVATE KEY") && !e.contains("MIIE") && !e.contains("eyJ"), "{e}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_gmail_api_needs_the_key_file_and_https() {
        let s = mode_settings("gmail_api", "pdm@example.test");
        assert!(!s.configured_with(&no_key_env(false)), "no key file: not configured");
        let dir = temp_dir("gmail-http");
        let env = MailEnv {
            gmail_key_file: Some(key_file(&dir, "http://127.0.0.1:9/token")),
            gmail_api_url: GMAIL_API.into(),
            allow_http: false,
        };
        let e = send_mail_with(&sendable(&s), &env, "a@example.test", "s", "b")
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(e.contains("https://"), "a plain http token address is refused: {e}");
        std::fs::write(dir.join("sa.json"), "{ not json").expect("write");
        let e = read_service_account(&env).err().unwrap_or_default();
        assert!(e.contains("is not a JSON key file") && !e.contains("not json"), "the file is not quoted: {e}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A fake JMAP server: one account, an identity for pdm@example.test, and Drafts and Sent
    /// mailboxes. `echo` makes the message step refuse and repeat the bearer token.
    async fn fake_jmap(seen: Shared, echo: bool) -> String {
        let base = Arc::new(Mutex::new(String::new()));
        let b2 = base.clone();
        let session = move |headers: HeaderMap| {
            let base = b2.lock().expect("lock").clone();
            async move {
                if bearer(&headers).as_deref() != Some("jmap-token") {
                    return (StatusCode::UNAUTHORIZED, Json(json!({}))).into_response();
                }
                Json(json!({
                    "apiUrl": format!("{base}/api"),
                    "primaryAccounts": {
                        "urn:ietf:params:jmap:mail": "A1",
                        "urn:ietf:params:jmap:submission": "A1"
                    }
                }))
                .into_response()
            }
        };
        let api = move |State(seen): State<Shared>, headers: HeaderMap, Json(v): Json<Value>| async move {
            let token = bearer(&headers).unwrap_or_default();
            let mut out = vec![];
            for call in v["methodCalls"].as_array().cloned().unwrap_or_default() {
                seen.lock().expect("lock").jmap_calls.push(call.clone());
                let tag = call[2].clone();
                let answer = match call[0].as_str().unwrap_or("") {
                    "Identity/get" => json!(["Identity/get", { "list": [{ "id": "I1", "email": "PDM@example.test" }] }, tag]),
                    "Mailbox/get" => json!(["Mailbox/get", { "list": [{ "id": "D", "role": "drafts" }, { "id": "S", "role": "sent" }] }, tag]),
                    "Email/set" if echo => json!(["error", { "type": "serverFail", "description": format!("token {token} is not accepted") }, tag]),
                    "Email/set" => json!(["Email/set", { "created": { "m": { "id": "E1" } } }, tag]),
                    "EmailSubmission/set" => json!(["EmailSubmission/set", { "created": { "s": { "id": "S1" } } }, tag]),
                    _ => json!(["error", { "type": "unknownMethod" }, tag]),
                };
                out.push(answer);
            }
            Json(json!({ "methodResponses": out })).into_response()
        };
        let url = serve(
            Router::new()
                .route("/session", get(session))
                .route("/api", post(api))
                .with_state(seen),
        )
        .await;
        *base.lock().expect("lock") = url.clone();
        url
    }

    fn jmap_settings(from: &str, session: &str, token: &str) -> MailSettings {
        MailSettings::from_json(&json!({
            "mode": "jmap", "from": from, "jmap_session_url": session, "jmap_token": token
        }))
    }

    #[tokio::test]
    async fn jmap_creates_the_message_and_submits_it_from_the_matching_identity() {
        let seen: Shared = Arc::default();
        let base = fake_jmap(seen.clone(), false).await;
        let env = no_key_env(true);
        let s = jmap_settings("Foundry PDM <pdm@example.test>", &format!("{base}/session"), "jmap-token");
        send_mail_with(&sendable(&s), &env, "new.person@example.test", "Invitation", "Choose your password here.")
            .await
            .expect("sent");
        let calls = seen.lock().expect("lock").jmap_calls.clone();
        let email = calls.iter().find(|c| c[0] == "Email/set").cloned().unwrap_or_default();
        let m = &email[1]["create"]["m"];
        assert_eq!(m["mailboxIds"], json!({ "D": true }), "kept in Drafts until sent");
        assert_eq!(m["to"][0]["email"], "new.person@example.test");
        assert_eq!(m["bodyValues"]["b"]["value"], "Choose your password here.");
        let sub = calls.iter().find(|c| c[0] == "EmailSubmission/set").cloned().unwrap_or_default();
        assert_eq!(sub[1]["create"]["s"]["identityId"], "I1", "the identity matched without regard to case");
        assert_eq!(sub[1]["create"]["s"]["emailId"], "#m");
        assert_eq!(
            sub[1]["onSuccessUpdateEmail"]["#s"],
            json!({ "keywords/$draft": null, "mailboxIds/D": null, "mailboxIds/S": true })
        );
    }

    #[tokio::test]
    async fn jmap_says_why_it_cannot_send() {
        let seen: Shared = Arc::default();
        let base = fake_jmap(seen.clone(), false).await;
        let env = no_key_env(true);
        let e = send_mail_with(
            &sendable(&jmap_settings("other@example.test", &format!("{base}/session"), "jmap-token")),
            &env,
            "a@example.test",
            "s",
            "b",
        )
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
        assert!(e.contains("no sending identity for other@example.test"), "{e}");
        let e = send_mail_with(
            &sendable(&jmap_settings("pdm@example.test", &format!("{base}/session"), "wrong-token")),
            &env,
            "a@example.test",
            "s",
            "b",
        )
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
        assert!(e.contains("refused the session") && !e.contains("wrong-token"), "{e}");
        let strict = no_key_env(false);
        let e = send_mail_with(
            &sendable(&jmap_settings("pdm@example.test", &format!("{base}/session"), "jmap-token")),
            &strict,
            "a@example.test",
            "s",
            "b",
        )
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
        assert!(e.contains("https://"), "{e}");
    }

    #[tokio::test]
    async fn an_error_from_gmail_or_jmap_never_repeats_the_token_or_the_key() {
        let seen: Shared = Arc::default();
        let base = fake_google(seen.clone(), false, true).await;
        let dir = temp_dir("gmail-echo");
        let env = MailEnv {
            gmail_key_file: Some(key_file(&dir, &format!("{base}/token"))),
            gmail_api_url: base,
            allow_http: true,
        };
        let e = send_mail_with(&sendable(&mode_settings("gmail_api", "pdm@example.test")), &env, "a@example.test", "s", "b")
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(e.contains("Gmail refused the message") && e.contains("[removed]"), "{e}");
        assert!(!e.contains("fake-access") && !e.contains("PRIVATE KEY") && !e.contains("MIIE"), "{e}");
        let _ = std::fs::remove_dir_all(dir);

        let seen: Shared = Arc::default();
        let base = fake_jmap(seen.clone(), true).await;
        let s = jmap_settings("pdm@example.test", &format!("{base}/session"), "jmap-token");
        let e = send_mail_with(&sendable(&s), &no_key_env(true), "a@example.test", "s", "b")
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(e.contains("the JMAP server answered e with an error") && e.contains("[removed]"), "{e}");
        assert!(!e.contains("jmap-token"), "{e}");
    }

    #[test]
    fn public_shows_the_client_email_and_id_but_no_secret() {
        let dir = temp_dir("public");
        let env = MailEnv {
            gmail_key_file: Some(key_file(&dir, "")),
            gmail_api_url: GMAIL_API.into(),
            allow_http: false,
        };
        let s = MailSettings::from_json(&json!({
            "mode": "gmail_api", "from": "pdm@example.test",
            "password": "smtp-secret", "jmap_token": "jmap-secret",
        }));
        let shown = s.public_with(&env, org(), &SettingsKey::NotSet);
        let text = shown.to_string();
        assert_eq!(shown["mode"], "gmail_api");
        assert_eq!(shown["gmail"]["client_email"], "pdm-mail@example-test.iam.gserviceaccount.com");
        assert_eq!(shown["gmail"]["client_id"], "1234567890");
        assert_eq!(shown["configured"], true);
        assert_eq!(shown["jmap_token_set"], true);
        assert!(
            !text.contains("smtp-secret") && !text.contains("jmap-secret") && !text.contains("PRIVATE KEY"),
            "{text}"
        );
        let shown = s.public_with(&no_key_env(false), org(), &SettingsKey::NotSet);
        assert_eq!(shown["configured"], false);
        assert!(shown["gmail"]["problem"].as_str().is_some_and(|p| p.contains(GMAIL_KEY_ENV)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stored_setting_with_no_mode_is_smtp() {
        let s = MailSettings::from_json(&json!({ "host": "smtp.example.test", "from": "pdm@example.test" }));
        assert_eq!(s.mode, "smtp");
        assert!(s.configured_with(&no_key_env(false)));
        assert_eq!(s.to_stored_json()["mode"], "smtp");
    }

    #[test]
    fn plain_http_is_refused_unless_a_test_allows_it() {
        assert!(check_https_url("https://example.test/session", "address", false).is_ok());
        assert!(check_https_url("http://127.0.0.1:9/session", "address", false).is_err());
        assert!(check_https_url("http://127.0.0.1:9/session", "address", true).is_ok());
        assert!(check_https_url("", "address", false).is_err());
    }

    #[test]
    fn a_secret_the_server_repeats_is_removed_from_the_text() {
        assert_eq!(safe_text(" token abc123 bad ", &["abc123"]), "token [removed] bad");
        assert_eq!(safe_text("plain", &[""]), "plain", "an empty secret removes nothing");
    }

    #[test]
    fn gmail_token_cache_keeps_a_token_until_sixty_seconds_before_it_expires() {
        let now = std::time::Instant::now();
        let mut cache = GmailTokenCache::default();
        cache.put("a".into(), "token-a".into(), Duration::from_secs(3600), now);
        assert_eq!(cache.get("a", now).as_deref(), Some("token-a"));
        assert_eq!(cache.get("a", now + Duration::from_secs(3539)).as_deref(), Some("token-a"));
        assert_eq!(cache.get("a", now + Duration::from_secs(3541)), None);
        assert_eq!(cache.get("other", now), None);
    }

    #[test]
    fn gmail_token_cache_keeps_nothing_for_a_short_lifetime() {
        let now = std::time::Instant::now();
        let mut cache = GmailTokenCache::default();
        cache.put("a".into(), "token-a".into(), Duration::from_secs(60), now);
        assert_eq!(cache.get("a", now), None);
        cache.put("a".into(), "token-a".into(), Duration::from_secs(0), now);
        assert_eq!(cache.get("a", now), None);
    }

    #[test]
    fn the_token_cache_drops_expired_entries_when_it_stores_one() {
        let now = std::time::Instant::now();
        let mut cache = GmailTokenCache::default();
        cache.entries.insert("old".into(), ("t1".into(), now));
        cache.put("new".into(), "t2".into(), Duration::from_secs(3600), now);
        assert!(!cache.entries.contains_key("old"));
        assert!(cache.entries.contains_key("new"));
    }

    #[test]
    fn a_client_secret_is_only_ever_sealed_and_needs_a_ready_key() {
        let typed = Some(" client-secret-typed-3 ");
        assert_eq!(
            oauth_client_secret_for_save(&SettingsKey::NotSet, org(), typed, "").unwrap_err().reason(),
            Some("settings_key_not_set")
        );
        assert_eq!(
            oauth_client_secret_for_save(&SettingsKey::Broken("bad"), org(), typed, "").unwrap_err().reason(),
            Some("settings_key_broken")
        );
        let sealed = oauth_client_secret_for_save(&ready_key(), org(), typed, "").expect("sealed");
        assert!(sealed.starts_with("sealed:v1:"), "{sealed}");
        assert!(!sealed.contains("client-secret-typed-3"));
        assert_eq!(oauth_client_secret_for_save(&SettingsKey::NotSet, org(), None, &sealed).unwrap(), sealed);
        assert_eq!(oauth_client_secret_for_send(&SettingsKey::NotSet, org(), "").unwrap(), "");
        assert_eq!(
            oauth_client_secret_for_send(&SettingsKey::NotSet, org(), &sealed).unwrap_err().reason(),
            Some("settings_key_not_set")
        );
        assert_eq!(oauth_client_secret_for_send(&ready_key(), org(), &sealed).unwrap(), "client-secret-typed-3");
    }

    #[test]
    fn debug_shows_only_whether_the_secrets_are_set() {
        let s = MailSettings::from_json(&json!({
            "host": "smtp.example.test", "password": "smtp-pw-7731", "jmap_token": "jmap-tok-9942",
        }));
        let shown = format!("{s:?}");
        assert!(!shown.contains("smtp-pw-7731") && !shown.contains("jmap-tok-9942"), "{shown}");
        assert!(shown.contains("password: \"<set>\"") && shown.contains("jmap_token: \"<set>\""), "{shown}");
        assert!(shown.contains("smtp.example.test"), "other fields are printed: {shown}");
        let empty = format!("{:?}", MailSettings::from_json(&json!({})));
        assert!(empty.contains("password: \"<empty>\"") && empty.contains("jmap_token: \"<empty>\""), "{empty}");
    }

    #[test]
    fn gmail_api_is_configured_only_when_the_key_file_reads_and_parses() {
        let dir = temp_dir("configured");
        let s = mode_settings("gmail_api", "pdm@example.test");
        let missing = MailEnv::with_key_var(Some(dir.join("missing.json").into_os_string()));
        assert!(!s.configured_with(&missing), "a missing key file is not configured");
        let shown = s.public_with(&missing, org(), &SettingsKey::NotSet);
        assert_eq!(shown["configured"], false);
        let problem = shown["gmail"]["problem"].as_str().unwrap_or("").to_string();
        assert!(!problem.contains("missing.json"), "the path is not shown: {problem}");

        std::fs::write(dir.join("bad.json"), "{ not json").expect("write");
        let bad = MailEnv::with_key_var(Some(dir.join("bad.json").into_os_string()));
        assert!(!s.configured_with(&bad), "a bad key file is not configured");
        let problem = s.public_with(&bad, org(), &SettingsKey::NotSet)["gmail"]["problem"].as_str().unwrap_or("").to_string();
        assert!(
            problem.contains("not a JSON key file") && !problem.contains("bad.json") && !problem.contains("not json"),
            "{problem}"
        );

        let good = MailEnv::with_key_var(Some(key_file(&dir, "").into_os_string()));
        assert!(s.configured_with(&good));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A fake JMAP session that answers with `api_url` as its apiUrl.
    async fn fake_jmap_session(api_url: String) -> String {
        let session = move |headers: HeaderMap| {
            let api_url = api_url.clone();
            async move {
                if bearer(&headers).as_deref() != Some("jmap-token") {
                    return (StatusCode::UNAUTHORIZED, Json(json!({}))).into_response();
                }
                Json(json!({
                    "apiUrl": api_url,
                    "primaryAccounts": {
                        "urn:ietf:params:jmap:mail": "A1",
                        "urn:ietf:params:jmap:submission": "A1"
                    }
                }))
                .into_response()
            }
        };
        serve(Router::new().route("/session", get(session))).await
    }

    /// A server that counts every POST it gets.
    async fn counting_server(hits: Arc<Mutex<usize>>) -> String {
        let api = move || {
            let hits = hits.clone();
            async move {
                *hits.lock().expect("lock") += 1;
                StatusCode::OK
            }
        };
        serve(Router::new().route("/api", post(api))).await
    }

    #[tokio::test]
    async fn a_jmap_api_address_on_another_origin_is_refused_before_the_token_is_sent() {
        let hits: Arc<Mutex<usize>> = Arc::default();
        let other = counting_server(hits.clone()).await;
        let other_host = other.replace("127.0.0.1", "localhost");
        for api in [format!("{other}/api"), format!("{other_host}/api")] {
            let session = fake_jmap_session(api).await;
            let s = jmap_settings("pdm@example.test", &format!("{session}/session"), "jmap-token");
            let e = send_mail_with(&sendable(&s), &no_key_env(true), "a@example.test", "s", "b")
                .await
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            assert!(e.contains("mail not sent") && e.contains("same scheme, host and port"), "{e}");
            assert!(!e.contains("jmap-token"), "{e}");
        }
        assert_eq!(*hits.lock().expect("lock"), 0, "the other address got no request");
    }

    #[test]
    fn a_line_break_in_an_address_is_refused() {
        assert!("new.person@example.test\r\nBcc: evil@example.test".parse::<Mailbox>().is_err());
    }

    #[test]
    fn a_line_break_in_the_subject_adds_no_header() {
        let from: Mailbox = "pdm@example.test".parse().expect("from");
        let to: Mailbox = "new.person@example.test".parse().expect("to");
        let email = build_message(&from, &to, "Invitation\r\nBcc: evil@example.test", "Body.").expect("built");
        let raw = String::from_utf8_lossy(&email.formatted()).to_string();
        assert!(!raw.lines().any(|l| l.starts_with("Bcc:")), "{raw}");
    }

    #[tokio::test]
    async fn the_gmail_raw_message_has_no_injected_bcc_header() {
        let seen: Shared = Arc::default();
        let base = fake_google(seen.clone(), false, false).await;
        let dir = temp_dir("gmail-bcc");
        let env = MailEnv {
            gmail_key_file: Some(key_file(&dir, &format!("{base}/token"))),
            gmail_api_url: base,
            allow_http: true,
        };
        send_mail_with(
            &sendable(&mode_settings("gmail_api", "pdm@example.test")),
            &env,
            "new.person@example.test",
            "Invitation\r\nBcc: evil@example.test",
            "Body.",
        )
        .await
        .expect("sent");
        let raw = seen.lock().expect("lock").raw_message.clone().unwrap_or_default();
        assert!(raw.contains("Subject:") && !raw.lines().any(|l| l.starts_with("Bcc:")), "{raw}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A key from fixed bytes, for these tests only. It seals nothing real.
    fn test_key(fill: u8) -> LessSafeKey {
        let unbound = ring::aead::UnboundKey::new(&ring::aead::AES_256_GCM, &[fill; 32]).expect("key");
        LessSafeKey::new(unbound)
    }

    fn ready_key() -> SettingsKey {
        SettingsKey::Ready(Arc::new(test_key(0x42)))
    }

    fn org() -> Uuid {
        Uuid::from_u128(0x5e)
    }

    /// A fake SMTP server that offers AUTH PLAIN and accepts only one user and password. It answers
    /// 235 for that pair and 535 for any other, and records the lines it reads.
    async fn fake_smtp_login(user: &'static str, password: &'static str) -> (u16, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let l2 = lines.clone();
        tokio::spawn(async move {
            let Ok((sock, _)) = listener.accept().await else { return };
            let (r, mut w) = sock.into_split();
            let mut r = BufReader::new(r);
            let _ = w.write_all(b"220 fake ESMTP\r\n").await;
            let mut data = false;
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                l2.lock().expect("lock").push(line.trim_end().to_string());
                let reply: &[u8] = if data {
                    if line == ".\r\n" {
                        data = false;
                        b"250 queued\r\n"
                    } else {
                        continue;
                    }
                } else {
                    let up = line.to_uppercase();
                    if up.starts_with("EHLO") {
                        b"250-fake\r\n250-AUTH PLAIN\r\n250 8BITMIME\r\n"
                    } else if let Some(b64) = line.trim_end().strip_prefix("AUTH PLAIN ") {
                        let want = format!("\0{user}\0{password}");
                        let ok = STANDARD.decode(b64.trim()).map(|raw| raw == want.as_bytes()).unwrap_or(false);
                        if ok { b"235 welcome\r\n" } else { b"535 bad credentials\r\n" }
                    } else if up.starts_with("DATA") {
                        data = true;
                        b"354 go\r\n"
                    } else if up.starts_with("QUIT") {
                        let _ = w.write_all(b"221 bye\r\n").await;
                        break;
                    } else {
                        b"250 ok\r\n"
                    }
                };
                let _ = w.write_all(reply).await;
            }
        });
        (port, lines)
    }

    #[tokio::test]
    async fn smtp_with_a_sealed_password_and_a_ready_key_logs_in_and_sends() {
        let (port, lines) = fake_smtp_login("pdm@example.test", "smtp-secret-7731").await;
        let key = ready_key();
        let sealed = secrets::seal(key.ready().expect("ready"), Purpose::MailPassword, org(), "smtp-secret-7731")
            .expect("sealed");
        let stored = json!({
            "mode": "smtp", "host": "127.0.0.1", "port": port, "tls": "none", "from": "pdm@example.test",
            "username": "pdm@example.test", "password_sealed": sealed
        });
        let s = MailSettings::from_json(&stored).for_sending(&key, org()).expect("opened");
        send_mail_with(&s, &no_key_env(false), "new.person@example.test", "Invitation", "Choose your password here.")
            .await
            .expect("sent after AUTH PLAIN with the opened password");
        let lines = lines.lock().expect("lock").clone();
        assert!(lines.iter().any(|l| l.starts_with("AUTH PLAIN ")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("Choose your password here.")), "{lines:?}");
    }

    #[test]
    fn a_save_with_a_ready_key_seals_the_secret_and_stores_no_plain_field() {
        let key = ready_key();
        let (plain, sealed) =
            secret_for_save(&key, Purpose::MailPassword, org(), Some(" smtp-typed-9 "), "", "", false).expect("saved");
        let s = MailSettings {
            password: plain,
            password_sealed: sealed,
            ..MailSettings::from_json(&json!({ "mode": "smtp", "host": "mail.example.test", "from": "pdm@example.test" }))
        };
        let stored = s.to_stored_json().to_string();
        assert!(!stored.contains("smtp-typed-9"), "{stored}");
        assert!(stored.contains("\"password_sealed\""), "{stored}");
        assert!(!stored.contains("\"password\""), "no legacy field: {stored}");
        assert!(!stored.contains("jmap_token"), "{stored}");
        let shown = s.public(org(), &key).to_string();
        assert!(!shown.contains("smtp-typed-9") && !shown.contains("sealed:v1:"), "{shown}");
        assert_eq!(s.public(org(), &key)["password_state"], "sealed");
    }

    #[test]
    fn a_save_with_no_key_stores_the_secret_in_plain_text_as_before() {
        let (plain, sealed) =
            secret_for_save(&SettingsKey::NotSet, Purpose::MailPassword, org(), Some("new-pw"), "", "", false).expect("saved");
        assert_eq!((plain.as_str(), sealed.as_str()), ("new-pw", ""));
        // A new plain value replaces a sealed one that the key cannot open.
        let (plain, sealed) = secret_for_save(
            &SettingsKey::NotSet,
            Purpose::MailPassword,
            org(),
            Some("new-pw"),
            "",
            "sealed:v1:AAAA",
            false,
        )
        .expect("saved");
        assert_eq!((plain.as_str(), sealed.as_str()), ("new-pw", ""));
        // A blank save keeps what is stored.
        let kept = secret_for_save(&SettingsKey::NotSet, Purpose::MailPassword, org(), None, "", "sealed:v1:AAAA", false)
            .expect("kept");
        assert_eq!(kept, (String::new(), "sealed:v1:AAAA".to_string()));
    }

    #[test]
    fn a_new_secret_with_no_key_follows_the_key_required_setting() {
        // Setting off: a new value is stored in plain text, as before.
        let off = secret_for_save(&SettingsKey::NotSet, Purpose::MailPassword, org(), Some("new-pw"), "", "", false);
        assert_eq!(off.expect("plain"), ("new-pw".to_string(), String::new()));
        // Setting on: a new value is refused with the reason, and nothing is stored.
        let on = secret_for_save(&SettingsKey::NotSet, Purpose::MailPassword, org(), Some("new-pw"), "", "", true);
        let e = on.expect_err("refused");
        assert_eq!(e.reason(), Some("settings_key_not_set"));
        assert!(e.to_string().contains(KEY_REQUIRED_MESSAGE), "{e}");
        assert!(!e.to_string().contains("new-pw"), "{e}");
        // Setting on, no new value: the stored values are kept.
        let kept = secret_for_save(&SettingsKey::NotSet, Purpose::MailPassword, org(), None, "old-pw", "", true);
        assert_eq!(kept.expect("kept"), ("old-pw".to_string(), String::new()));
        // Setting on, key ready: the new value is sealed.
        let key = ready_key();
        let (plain, sealed) =
            secret_for_save(&key, Purpose::MailPassword, org(), Some("new-pw"), "", "", true).expect("sealed");
        assert!(plain.is_empty() && sealed.starts_with("sealed:v1:"), "{sealed}");
    }

    #[test]
    fn a_save_with_a_broken_key_is_refused_with_its_reason_and_keeps_nothing_new() {
        let key = SettingsKey::Broken("file missing");
        let e = secret_for_save(&key, Purpose::MailPassword, org(), Some("new-pw"), "", "", false).expect_err("refused");
        assert_eq!(e.reason(), Some("settings_key_broken"));
        assert!(e.to_string().contains(KEY_BROKEN_MESSAGE), "{e}");
        assert!(!e.to_string().contains("new-pw"), "{e}");
    }

    #[test]
    fn a_send_that_needs_a_sealed_secret_with_no_key_says_no_key_is_set() {
        let sealed = "sealed:v1:AAAA";
        let settings = MailSettings::from_json(&json!({
            "mode": "smtp", "host": "mail.example.test", "username": "pdm", "from": "pdm@example.test",
            "password_sealed": sealed
        }));
        let e = settings.for_sending(&SettingsKey::NotSet, org()).expect_err("refused");
        assert_eq!(e.reason(), Some("settings_key_not_set"));
    }

    #[test]
    fn configured_only_when_each_sealed_secret_opens() {
        let good = secrets::seal(ready_key().ready().expect("ready"), Purpose::MailJmapToken, org(), "tok-good")
            .expect("sealed");
        let s = MailSettings::from_json(&json!({
            "mode": "jmap", "from": "pdm@example.test", "jmap_session_url": "https://jmap.example.test/session",
            "jmap_token_sealed": good
        }));
        let env = no_key_env(false);
        assert!(s.configured_for_with(&env, &ready_key(), org()), "a ready key opens it");
        assert!(!s.configured_for_with(&env, &SettingsKey::NotSet, org()), "no key: not configured");
        assert!(!s.configured_for_with(&env, &SettingsKey::Broken("file missing"), org()), "broken key: not configured");
        let other = SettingsKey::Ready(Arc::new(test_key(0x24)));
        assert!(!s.configured_for_with(&env, &other, org()), "another key: not configured");
        let shown = s.public_with(&env, org(), &SettingsKey::NotSet);
        assert_eq!(shown["configured"], false, "the answer never says configured for an unopenable secret");
        assert_eq!(s.public_with(&env, org(), &ready_key())["configured"], true);
    }

    #[test]
    fn a_sendable_mail_debug_prints_no_field() {
        let sendable = SendableMail::for_test(MailSettings::from_json(&json!({
            "mode": "smtp", "host": "mail.example.test", "password": "pw-visible-4417"
        })));
        let shown = format!("{sendable:?}");
        assert_eq!(shown, "SendableMail(<redacted>)");
        assert!(!shown.contains("pw-visible-4417"));
    }

    #[test]
    fn a_new_secret_replaces_an_old_sealed_value_that_does_not_open() {
        let old = secrets::seal(&test_key(0x24), Purpose::MailPassword, org(), "old-pw").expect("sealed");
        let key = ready_key();
        let (plain, sealed) =
            secret_for_save(&key, Purpose::MailPassword, org(), Some("new-pw"), "", &old, false).expect("saved");
        assert!(plain.is_empty());
        let ready = key.ready().expect("ready");
        assert_eq!(secrets::open(ready, Purpose::MailPassword, org(), &sealed).expect("opens"), "new-pw");
        let (kept_plain, kept_sealed) =
            secret_for_save(&key, Purpose::MailPassword, org(), None, "", &sealed, false).expect("kept");
        assert_eq!((kept_plain.as_str(), kept_sealed.as_str()), ("", sealed.as_str()));
    }

    #[tokio::test]
    async fn a_sealed_jmap_token_sends_with_the_ready_key() {
        let seen: Shared = Arc::default();
        let base = fake_jmap(seen.clone(), false).await;
        let env = no_key_env(true);
        let key = ready_key();
        let sealed = secrets::seal(key.ready().expect("ready"), Purpose::MailJmapToken, org(), "jmap-token")
            .expect("sealed");
        let stored = json!({
            "mode": "jmap", "from": "pdm@example.test", "jmap_session_url": format!("{base}/session"),
            "jmap_token_sealed": sealed
        });
        let s = MailSettings::from_json(&stored).for_sending(&key, org()).expect("opened");
        send_mail_with(&s, &env, "new.person@example.test", "Invitation", "Choose your password here.")
            .await
            .expect("sent");
        assert!(!seen.lock().expect("lock").jmap_calls.is_empty());
    }

    #[tokio::test]
    async fn a_legacy_plain_token_still_sends_without_a_ready_key() {
        let seen: Shared = Arc::default();
        let base = fake_jmap(seen.clone(), false).await;
        let env = no_key_env(true);
        let stored = json!({
            "mode": "jmap", "from": "pdm@example.test", "jmap_session_url": format!("{base}/session"),
            "jmap_token": "jmap-token"
        });
        for key in [SettingsKey::NotSet, SettingsKey::Broken("file missing")] {
            let s = MailSettings::from_json(&stored).for_sending(&key, org()).expect("plain value used");
            send_mail_with(&s, &env, "new.person@example.test", "Invitation", "Choose your password here.")
                .await
                .expect("sent");
        }
    }

    #[test]
    fn a_sealed_secret_that_does_not_open_fails_the_send_without_the_value() {
        let sealed = secrets::seal(&test_key(0x24), Purpose::MailPassword, org(), "smtp-secret-7731").expect("sealed");
        let settings = MailSettings::from_json(&json!({
            "mode": "smtp", "host": "mail.example.test", "username": "pdm", "from": "pdm@example.test",
            "password_sealed": sealed
        }));
        let e = settings.for_sending(&ready_key(), org()).expect_err("refused");
        assert_eq!(e.reason(), Some("settings_secret_unreadable"));
        assert!(e.to_string().contains(SECRET_UNREADABLE_MESSAGE), "{e}");
        assert!(!e.to_string().contains("smtp-secret-7731") && !e.to_string().contains("sealed:v1:"), "{e}");
        let e = settings.for_sending(&SettingsKey::NotSet, org()).expect_err("refused");
        assert_eq!(e.reason(), Some("settings_key_not_set"));
    }

    #[test]
    fn the_portal_sees_each_secret_state_and_no_value() {
        let key = ready_key();
        let good = secrets::seal(key.ready().expect("ready"), Purpose::MailPassword, org(), "pw-good").expect("sealed");
        let old = secrets::seal(&test_key(0x24), Purpose::MailJmapToken, org(), "tok-old").expect("sealed");
        let s = MailSettings::from_json(&json!({ "mode": "smtp", "password_sealed": good, "jmap_token_sealed": old }));
        let v = s.public(org(), &key);
        assert_eq!(v["password_state"], "sealed");
        assert_eq!(v["password_set"], true);
        assert_eq!(v["jmap_token_state"], "unreadable");
        assert_eq!(v["jmap_token_set"], true);
        assert_eq!(v["secrets_key"], "ready");
        assert_eq!(v["secrets_plain"], false);
        let text = v.to_string();
        assert!(!text.contains("pw-good") && !text.contains("tok-old") && !text.contains("sealed:v1:"), "{text}");

        let legacy = MailSettings::from_json(&json!({ "mode": "smtp", "password": "pw-plain" }));
        let v = legacy.public(org(), &SettingsKey::NotSet);
        assert_eq!(v["password_state"], "plain");
        assert_eq!(v["secrets_key"], "not_set");
        assert_eq!(v["secrets_plain"], true);
        assert_eq!(v["jmap_token_state"], "none");
        assert_eq!(v["jmap_token_set"], false);

        let sealed_without_key = MailSettings::from_json(&json!({ "password_sealed": "sealed:v1:AAAA" }));
        assert_eq!(sealed_without_key.public(org(), &SettingsKey::NotSet)["password_state"], "unreadable");
        assert_eq!(MailSettings::from_json(&json!({})).public(org(), &key)["password_state"], "none");
    }

    #[test]
    fn the_start_up_seal_moves_legacy_plain_secrets_into_sealed_fields() {
        let key = test_key(0x42);
        let before = json!({ "mode": "jmap", "from": "pdm@example.test", "password": "pw-legacy", "jmap_token": "tok-legacy" });
        let (after, changed) = seal_legacy_mail_secrets(&before, &key, org()).expect("sealed");
        assert!(changed);
        assert!(after.get("password").is_none() && after.get("jmap_token").is_none(), "{after}");
        let text = after.to_string();
        assert!(!text.contains("pw-legacy") && !text.contains("tok-legacy"), "{text}");
        let pw = after["password_sealed"].as_str().expect("sealed");
        assert_eq!(secrets::open(&key, Purpose::MailPassword, org(), pw).expect("opens"), "pw-legacy");
        let tok = after["jmap_token_sealed"].as_str().expect("sealed");
        assert_eq!(secrets::open(&key, Purpose::MailJmapToken, org(), tok).expect("opens"), "tok-legacy");
        assert_eq!(after["from"], "pdm@example.test", "other fields stay");
        assert!(secrets::open(&key, Purpose::MailPassword, Uuid::from_u128(9), pw).is_err(), "another org does not open it");
    }

    #[test]
    fn the_start_up_seal_changes_nothing_without_legacy_secrets() {
        let key = test_key(0x42);
        let already = json!({ "mode": "smtp", "password_sealed": "sealed:v1:AAAA" });
        let (after, changed) = seal_legacy_mail_secrets(&already, &key, org()).expect("ok");
        assert!(!changed);
        assert_eq!(after, already);
        // An empty legacy key is removed too, and nothing is sealed for it.
        let empty = json!({ "mode": "smtp", "jmap_token": "" });
        let (after, changed) = seal_legacy_mail_secrets(&empty, &key, org()).expect("ok");
        assert!(changed);
        assert_eq!(after, json!({ "mode": "smtp" }));
        let (after, changed) = seal_legacy_mail_secrets(&json!({}), &key, org()).expect("ok");
        assert!(!changed);
        assert_eq!(after, json!({}));
    }

    #[test]
    fn debug_output_shows_the_sealed_fields_only_as_set() {
        let s = MailSettings::from_json(&json!({
            "mode": "smtp", "host": "mail.example.test", "password_sealed": "sealed:v1:AAAA"
        }));
        let shown = format!("{s:?}");
        assert!(!shown.contains("sealed:v1:"), "{shown}");
        assert!(shown.contains("password_sealed: \"<set>\""), "{shown}");
        assert!(shown.contains("jmap_token_sealed: \"<empty>\""), "{shown}");
    }

    #[test]
    fn pointer_segment_escapes_slashes_and_tildes() {
        assert_eq!(pointer_segment("a/b~c"), "a~1b~0c");
    }
}
