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
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use lettre::message::{Mailbox, header::ContentType};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use pdm_core::PdmError;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

/// The ways to send, as `mode` names them.
pub const MODES: &[&str] = &["smtp", "gmail_api", "jmap"];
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
    pub password: String,
    pub from: String,
    pub tls: String,
    pub login_url: String,
    /// The JMAP session address, `https://` only.
    pub jmap_session_url: String,
    /// The JMAP API token. The API never returns it.
    pub jmap_token: String,
}

/// What the server gives the senders besides the org's settings: the key file of the Gmail API
/// mode, and the Google addresses. `allow_http` is set by unit tests only.
#[derive(Debug, Clone)]
pub struct MailEnv {
    pub gmail_key_file: Option<PathBuf>,
    pub gmail_api_url: String,
    pub allow_http: bool,
}

impl MailEnv {
    /// The environment as the server runs. The key file path is read at each call.
    pub fn from_env() -> Self {
        Self::with_key_var(std::env::var_os(GMAIL_KEY_ENV))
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
        }
    }

    /// The settings as the database stores them. This holds the secrets, so use it only for the
    /// database.
    pub fn to_stored_json(&self) -> Value {
        json!({
            "mode": self.mode,
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "password": self.password,
            "from": self.from,
            "tls": self.tls,
            "login_url": self.login_url,
            "jmap_session_url": self.jmap_session_url,
            "jmap_token": self.jmap_token,
        })
    }

    pub fn configured(&self) -> bool {
        self.configured_with(&MailEnv::from_env())
    }

    /// Whether the mode has what it needs. The Gmail API needs the key file in `env`.
    pub fn configured_with(&self, env: &MailEnv) -> bool {
        let from = !self.from.trim().is_empty();
        match self.mode.as_str() {
            "gmail_api" => from && read_service_account(env).is_ok(),
            "jmap" => from && !self.jmap_session_url.is_empty() && !self.jmap_token.is_empty(),
            _ => from && !self.host.trim().is_empty(),
        }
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

    /// The settings for the portal, with no secret: only whether each one is set.
    pub fn public(&self) -> Value {
        self.public_with(&MailEnv::from_env())
    }

    /// `public`, with the key file taken from `env`. For the Gmail API the answer holds the
    /// client email and the client ID from the key file, or the reason the file cannot be used.
    pub fn public_with(&self, env: &MailEnv) -> Value {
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
        json!({
            "mode": self.mode,
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "from": self.from,
            "tls": self.tls,
            "login_url": self.login_url,
            "password_set": !self.password.is_empty(),
            "jmap_session_url": self.jmap_session_url,
            "jmap_token_set": !self.jmap_token.is_empty(),
            "gmail": gmail,
            "configured": self.configured_with(env),
        })
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Send one plain-text message with the org's settings. The key file comes from the environment.
pub async fn send_mail(
    settings: &MailSettings,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), PdmError> {
    send_mail_with(settings, &MailEnv::from_env(), to, subject, body).await
}

/// Send one plain-text message. `env` gives the key file, and in tests the Google and JMAP
/// addresses.
pub async fn send_mail_with(
    settings: &MailSettings,
    env: &MailEnv,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), PdmError> {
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
        return jmap_send(settings, env, &from, &to_box, subject, body).await;
    }
    let email = build_message(&from, &to_box, subject, body)?;
    if settings.mode == "gmail_api" {
        return gmail_send(env, &from, &email).await;
    }
    smtp_send(settings, email).await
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

async fn smtp_send(settings: &MailSettings, email: Message) -> Result<(), PdmError> {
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
    let key: ServiceAccountKey = serde_json::from_str(&text)
        .map_err(|_| "the service account key file is not a JSON key file".to_string())?;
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
) -> Result<String, PdmError> {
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
    v["access_token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .ok_or_else(|| not_sent("Google sent no access token"))
}

/// Send the message as the From address's user, through the Gmail API.
async fn gmail_send(env: &MailEnv, from: &Mailbox, email: &Message) -> Result<(), PdmError> {
    let key = read_service_account(env).map_err(not_sent)?;
    let sub = from.email.to_string();
    let api = env.gmail_api_url.trim_end_matches('/');
    check_https_url(api, "the Gmail API address", env.allow_http)?;
    let client = http_client()?;
    let token = gmail_access_token(&client, &key, &sub, env).await?;
    let resp = client
        .post(format!("{api}/gmail/v1/users/me/messages/send"))
        .bearer_auth(&token)
        .json(&json!({ "raw": URL_SAFE.encode(email.formatted()) }))
        .send()
        .await
        .map_err(|e| not_sent(format!("Gmail: {}", e.without_url())))?;
    let status = resp.status();
    if !status.is_success() {
        let v: Value = resp.json().await.unwrap_or(Value::Null);
        let message = safe_text(v["error"]["message"].as_str().unwrap_or(""), &[token.as_str()]);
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
    settings: &MailSettings,
    env: &MailEnv,
    from: &Mailbox,
    to: &Mailbox,
    subject: &str,
    body: &str,
) -> Result<(), PdmError> {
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
        send_mail_with(&s, &env, "new.person@example.test", "Invitation", "Choose your password here.")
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
        let e = send_mail_with(&mode_settings("gmail_api", "pdm@example.test"), &env, "a@example.test", "s", "b")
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
        let e = send_mail_with(&s, &env, "a@example.test", "s", "b")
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
        send_mail_with(&s, &env, "new.person@example.test", "Invitation", "Choose your password here.")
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
            &jmap_settings("other@example.test", &format!("{base}/session"), "jmap-token"),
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
            &jmap_settings("pdm@example.test", &format!("{base}/session"), "wrong-token"),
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
            &jmap_settings("pdm@example.test", &format!("{base}/session"), "jmap-token"),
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
        let e = send_mail_with(&mode_settings("gmail_api", "pdm@example.test"), &env, "a@example.test", "s", "b")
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
        let e = send_mail_with(&s, &no_key_env(true), "a@example.test", "s", "b")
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
        let shown = s.public_with(&env);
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
        let shown = s.public_with(&no_key_env(false));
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
        let shown = s.public_with(&missing);
        assert_eq!(shown["configured"], false);
        let problem = shown["gmail"]["problem"].as_str().unwrap_or("").to_string();
        assert!(!problem.contains("missing.json"), "the path is not shown: {problem}");

        std::fs::write(dir.join("bad.json"), "{ not json").expect("write");
        let bad = MailEnv::with_key_var(Some(dir.join("bad.json").into_os_string()));
        assert!(!s.configured_with(&bad), "a bad key file is not configured");
        let problem = s.public_with(&bad)["gmail"]["problem"].as_str().unwrap_or("").to_string();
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
            let e = send_mail_with(&s, &no_key_env(true), "a@example.test", "s", "b")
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
            &mode_settings("gmail_api", "pdm@example.test"),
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

    #[test]
    fn pointer_segment_escapes_slashes_and_tildes() {
        assert_eq!(pointer_segment("a/b~c"), "a~1b~0c");
    }
}
