//! OpenID Connect client for company sign-in.
//!
//! This module has no routes and no database. The routes wire it into the flow:
//! 1. `new_flow_secrets` makes the state, the nonce and the PKCE verifier.
//! 2. `OidcProvider::authorization_url` makes the URL the browser opens.
//! 3. `OidcProvider::exchange_and_verify` trades the code and checks the ID token.
//!
//! Algorithms: the ID token check accepts RS256 and ES256 only. The verifier never holds the
//! client secret, so an HS256, HS384 or HS512 token cannot verify even if its header asks for one.
//! `alg: none` fails the same allow-list.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use openidconnect::core::{
    CoreClient, CoreClientAuthMethod, CoreIdToken, CoreIdTokenClaims, CoreIdTokenVerifier,
    CoreJsonWebKeySet, CoreJwsSigningAlgorithm, CoreProviderMetadata, CoreResponseType,
    CoreTokenResponse, CoreUserInfoClaims,
};
use openidconnect::reqwest;
use openidconnect::url::form_urlencoded;
use openidconnect::{
    AuthType, AuthenticationFlow, AuthorizationCode, ClaimsVerificationError, ClientId,
    ClientSecret, CsrfToken, IssuerUrl, JsonWebKey, Nonce, OAuth2TokenResponse, PkceCodeChallenge,
    HttpRequest, HttpResponse, PkceCodeVerifier, RedirectUrl, Scope, UserInfoError,
};
use ring::rand::{SecureRandom, SystemRandom};

/// Discovery is kept this long before it is fetched again.
const CACHE_TTL: Duration = Duration::from_secs(60 * 60);
/// The ID token `iat` may differ from the local clock by this many seconds.
const MAX_IAT_SKEW_SECS: i64 = 5 * 60;
/// The HTTP timeout for the provider.
const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// The least time between two key refetches for one provider.
const KEY_REFETCH_GAP: Duration = Duration::from_secs(60);

/// A refusal or failure, with a fixed message. The message never holds a token, code, secret,
/// nonce or verifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OidcError {
    /// The provider or the way to it failed: network, discovery, keys or token endpoint.
    /// Maps to the refusal reason `provider_error`.
    ProviderError(&'static str),
    /// The ID token or the userinfo answer failed a check. Maps to `token_invalid`.
    TokenInvalid(&'static str),
    /// A setting cannot be used, such as a non-https issuer. Not a refusal reason.
    Config(&'static str),
}

impl OidcError {
    /// The reason for this error: `provider_error`, `token_invalid` or `config`.
    pub fn reason(&self) -> &'static str {
        match self {
            OidcError::ProviderError(_) => "provider_error",
            OidcError::TokenInvalid(_) => "token_invalid",
            OidcError::Config(_) => "config",
        }
    }
}

impl fmt::Display for OidcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OidcError::ProviderError(m) => write!(f, "provider_error: {m}"),
            OidcError::TokenInvalid(m) => write!(f, "token_invalid: {m}"),
            OidcError::Config(m) => write!(f, "config: {m}"),
        }
    }
}

impl std::error::Error for OidcError {}

/// The settings for one provider. `client_secret` is the secret itself (the caller reads the file).
#[derive(Clone)]
pub struct OidcConfig {
    /// The issuer, used exactly as given (path and trailing slash included).
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// The redirect address: `PDM_PUBLIC_URL` plus `/auth/oidc/callback`.
    pub redirect_uri: String,
    /// True when `PDM_OIDC_ALLOW_HTTP=1`. Allows `http://` for the issuer and the endpoints.
    pub allow_http: bool,
}

impl fmt::Debug for OidcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcConfig")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("redirect_uri", &self.redirect_uri)
            .field("allow_http", &self.allow_http)
            .finish()
    }
}

/// The user's account after a successful check. `email` and `email_verified` come from the ID
/// token, or from userinfo when the ID token has no email.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedLogin {
    pub subject: String,
    pub email: Option<String>,
    pub email_verified: Option<bool>,
}

/// The tokens of a token answer. The values are secrets: the Debug output hides them.
#[derive(Clone, PartialEq, Eq)]
pub struct TokenSet {
    pub access_token: String,
    /// Present when the grant gave one. A refresh answer may rotate it.
    pub refresh_token: Option<String>,
    /// Seconds until the access token expires, when the provider says so.
    pub expires_in: Option<u64>,
}

impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSet")
            .field("access_token", &"<hidden>")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "<hidden>"))
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// Why a refresh grant failed. `Refused` means the provider answered with status 400, 401 or 403
/// (for example `invalid_grant`). `Unreachable` covers a network error, any other status, a
/// missing endpoint and an answer that cannot be read. Each holds a fixed message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshError {
    /// The grant is gone: status 400 or 401 with the OAuth error `invalid_grant`. Only this marks
    /// the connection for reconnect.
    Refused,
    /// The provider refused for another reason (another OAuth error, a 403, or an unreadable
    /// body). The connection keeps its status.
    Rejected,
    Unreachable(&'static str),
}

/// The largest token or discovery answer that is read. A larger body is treated as unreadable.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Reads a response body up to `MAX_RESPONSE_BYTES`. A larger body is an error.
async fn read_capped(mut response: reqwest::Response) -> Result<Vec<u8>, CappedHttpError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| CappedHttpError)? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(CappedHttpError);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The HTTP failure of a capped exchange. It holds no provider text.
#[derive(Debug)]
pub struct CappedHttpError;

impl fmt::Display for CappedHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the provider answer could not be read")
    }
}

impl std::error::Error for CappedHttpError {}

/// The token exchange over the shared client, with the answer capped at `MAX_RESPONSE_BYTES`.
/// It does the same request as the crate's reqwest client, and it follows no redirect.
async fn capped_exchange(client: reqwest::Client, request: HttpRequest) -> Result<HttpResponse, CappedHttpError> {
    let mut builder = client.request(request.method().clone(), request.uri().to_string());
    for (name, value) in request.headers() {
        builder = builder.header(name.as_str(), value.as_bytes());
    }
    let response = builder
        .body(request.into_body())
        .send()
        .await
        .map_err(|_| CappedHttpError)?;
    let mut out = axum::http::Response::builder().status(response.status().as_u16());
    for (name, value) in response.headers() {
        out = out.header(name.as_str(), value.as_bytes());
    }
    let body = read_capped(response).await?;
    out.body(body).map_err(|_| CappedHttpError)
}

/// The OAuth error code of a token error answer, when the body holds one.
fn oauth_error_code(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    value.get("error")?.as_str().map(str::to_string)
}

/// The fixed message for a refresh that could not reach the provider.
const MSG_REFRESH_UNREACHABLE: &str = "the provider did not answer the refresh";

/// The random values for one sign-in. The flow stores all three.
/// The state and the nonce are 32 random bytes in base64url. The PKCE verifier is 43 characters.
#[derive(Clone, PartialEq, Eq)]
pub struct FlowSecrets {
    pub state: String,
    pub nonce: String,
    pub pkce_verifier: String,
}

impl fmt::Debug for FlowSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FlowSecrets").finish_non_exhaustive()
    }
}

/// Makes the state, the nonce and the PKCE verifier from the system random source.
pub fn new_flow_secrets() -> Result<FlowSecrets, OidcError> {
    Ok(FlowSecrets {
        state: random_token()?,
        nonce: random_token()?,
        pkce_verifier: random_token()?,
    })
}

fn random_token() -> Result<String, OidcError> {
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| OidcError::ProviderError("the server could not make random values"))?;
    Ok(URL_SAFE_NO_PAD.encode(buf))
}

/// Builds the crate client for one set of metadata. It is a macro so the client keeps the type
/// that `from_provider_metadata` returns, which the crate needs for `exchange_code` and `user_info`.
/// Basic client authentication is the default. Post is used only when discovery lists
/// `client_secret_post` and nothing else. An empty secret means a public client: no secret is sent.
macro_rules! provider_client {
    ($config:expr, $redirect:expr, $metadata:expr) => {{
        let post_only = uses_post_auth(&$metadata);
        let secret = if $config.client_secret.is_empty() {
            None
        } else {
            Some(ClientSecret::new($config.client_secret.clone()))
        };
        let client = CoreClient::from_provider_metadata(
            $metadata.clone(),
            ClientId::new($config.client_id.clone()),
            secret,
        )
        .set_redirect_uri($redirect.clone());
        if post_only {
            client.set_auth_type(AuthType::RequestBody)
        } else {
            client
        }
    }};
}

/// Builds the authorization URL for one flow, from a client made by `provider_client!`. It is a
/// macro for the same typestate reason. It asks for `openid email profile` with an S256 challenge.
/// The scopes and extra parameters are optional. `openid` is always sent by the crate, so a
/// caller's `openid` is skipped.
macro_rules! build_authorize_url {
    ($client:expr, $state:expr, $nonce:expr, $verifier:expr) => {
        build_authorize_url!(
            $client,
            $state,
            $nonce,
            $verifier,
            &["email", "profile"],
            &[] as &[(&str, &str)]
        )
    };
    ($client:expr, $state:expr, $nonce:expr, $verifier:expr, $scopes:expr, $extra:expr) => {{
        let csrf = CsrfToken::new(($state).to_string());
        let nonce = Nonce::new(($nonce).to_string());
        let challenge = PkceCodeChallenge::from_code_verifier_sha256(&PkceCodeVerifier::new(
            ($verifier).to_string(),
        ));
        let mut request = $client.authorize_url(
            AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
            move || csrf,
            move || nonce,
        );
        for scope in $scopes {
            if *scope != "openid" {
                request = request.add_scope(Scope::new(scope.to_string()));
            }
        }
        for (name, value) in $extra {
            request = request.add_extra_param(name.to_string(), value.to_string());
        }
        let (url, _state, _nonce) = request.set_pkce_challenge(challenge).url();
        url.to_string()
    }};
}

/// One fetched copy of the discovery document and the published keys.
struct Snapshot {
    metadata: CoreProviderMetadata,
    jwks: CoreJsonWebKeySet,
    /// When discovery was fetched. The cache expires after one hour from here.
    fetched: Instant,
    /// When the keys were last fetched. A refetch for an unknown key ID waits for the gap.
    keys_fetched: Instant,
}

impl Snapshot {
    fn has_kid(&self, kid: &str) -> bool {
        self.jwks
            .keys()
            .iter()
            .any(|k| k.key_id().is_some_and(|id| id.as_str() == kid))
    }
}

/// True when a key refetch may run: at least 60 seconds after the last one. Pure, so tests can
/// call it with fixed instants.
pub fn key_refetch_allowed(last_fetch: Instant, now: Instant) -> bool {
    now.saturating_duration_since(last_fetch) >= KEY_REFETCH_GAP
}

/// The `kid` from the ID token header, if the header has one. No signature check here.
pub fn token_kid(raw: &str) -> Option<String> {
    let header = raw.split('.').next()?;
    let bytes = URL_SAFE_NO_PAD.decode(header).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value.get("kid")?.as_str().map(str::to_string)
}

/// A handle for one provider. It fetches discovery and the keys on first use and keeps them for
/// one hour. A failed fetch leaves nothing cached, so the next call tries again.
pub struct OidcProvider {
    config: OidcConfig,
    issuer: IssuerUrl,
    client_id: ClientId,
    redirect: RedirectUrl,
    http: reqwest::Client,
    cache: tokio::sync::Mutex<Option<Arc<Snapshot>>>,
    /// One fetch at a time, and the memory of a failed one (see [`FailureMemory`]).
    fetch_gate: tokio::sync::Mutex<FailureMemory>,
}

/// How long a failed discovery or key fetch is remembered. A start in that time answers the
/// provider error at once, with no outbound call.
const FAILURE_MEMORY: Duration = Duration::from_secs(30);

/// The memory of the last failed fetch. Pure, so tests can call it with fixed instants.
#[derive(Debug, Default)]
pub struct FailureMemory {
    failed_at: Option<Instant>,
}

impl FailureMemory {
    /// True while a failure from less than [`FAILURE_MEMORY`] ago is remembered.
    pub fn refused(&self, now: Instant) -> bool {
        self.failed_at
            .is_some_and(|failed| now.saturating_duration_since(failed) < FAILURE_MEMORY)
    }

    /// Remembers a failed fetch at `now`.
    pub fn note_failure(&mut self, now: Instant) {
        self.failed_at = Some(now);
    }

    /// Forgets the failure after a fetch succeeds.
    pub fn clear(&mut self) {
        self.failed_at = None;
    }
}

impl fmt::Debug for OidcProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcProvider")
            .field("issuer", &self.config.issuer)
            .field("client_id", &self.config.client_id)
            .finish_non_exhaustive()
    }
}

impl OidcProvider {
    /// Checks the settings and builds the HTTP client. This makes no network call.
    /// The issuer must be https, unless `allow_http` is set.
    pub fn new(config: OidcConfig) -> Result<Self, OidcError> {
        let issuer = IssuerUrl::new(config.issuer.clone())
            .map_err(|_| OidcError::Config("the issuer is not a URL"))?;
        if !scheme_allowed(issuer.as_str(), config.allow_http) {
            return Err(OidcError::Config("the issuer must be https"));
        }
        let redirect = RedirectUrl::new(config.redirect_uri.clone())
            .map_err(|_| OidcError::Config("the redirect address is not a URL"))?;
        let http = reqwest::Client::builder()
            // Following redirects would let the provider send us anywhere.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(|_| OidcError::ProviderError("the HTTP client could not be built"))?;
        Ok(Self {
            client_id: ClientId::new(config.client_id.clone()),
            config,
            issuer,
            redirect,
            http,
            cache: tokio::sync::Mutex::new(None),
            fetch_gate: tokio::sync::Mutex::new(FailureMemory::default()),
        })
    }

    /// The URL for the browser. It asks for `openid email profile` with the S256
    /// challenge made from `pkce_verifier`. The verifier stays with the flow, and the same value
    /// goes to `exchange_and_verify`.
    pub async fn authorization_url(
        &self,
        state: &str,
        nonce: &str,
        pkce_verifier: &str,
    ) -> Result<String, OidcError> {
        let snapshot = self.snapshot().await?;
        let client = provider_client!(self.config, self.redirect, snapshot.metadata);
        Ok(build_authorize_url!(client, state, nonce, pkce_verifier))
    }

    /// The URL for the browser with the given scopes and extra parameters. The scopes replace the
    /// default `email profile`. `openid` in the list is skipped, because the crate always sends it.
    /// The extra parameters go on the URL as they are (for example `access_type=offline`).
    pub async fn authorization_url_with(
        &self,
        state: &str,
        nonce: &str,
        pkce_verifier: &str,
        scopes: &[&str],
        extra: &[(&str, &str)],
    ) -> Result<String, OidcError> {
        check_extra_params(extra)?;
        let snapshot = self.snapshot().await?;
        let client = provider_client!(self.config, self.redirect, snapshot.metadata);
        Ok(build_authorize_url!(client, state, nonce, pkce_verifier, scopes, extra))
    }

    /// Trades the code for tokens and checks the ID token. If the ID token has no
    /// email and the provider has a userinfo endpoint, it asks userinfo and requires the same `sub`.
    pub async fn exchange_and_verify(
        &self,
        code: &str,
        pkce_verifier: &str,
        nonce: &str,
    ) -> Result<VerifiedLogin, OidcError> {
        self.exchange_and_verify_with_tokens(code, pkce_verifier, nonce)
            .await
            .map(|(login, _)| login)
    }

    /// The same checks as `exchange_and_verify`, and the raw tokens of the answer too. The refresh
    /// token is `None` when the provider gave none.
    pub async fn exchange_and_verify_with_tokens(
        &self,
        code: &str,
        pkce_verifier: &str,
        nonce: &str,
    ) -> Result<(VerifiedLogin, TokenSet), OidcError> {
        let snapshot = self.snapshot().await?;
        let client = provider_client!(self.config, self.redirect, snapshot.metadata);

        let token = client
            .exchange_code(AuthorizationCode::new(code.to_string()))
            .map_err(|_| OidcError::ProviderError("the provider has no token endpoint"))?
            .set_pkce_verifier(PkceCodeVerifier::new(pkce_verifier.to_string()))
            .request_async(&move |request| capped_exchange(self.http.clone(), request))
            .await
            .map_err(|_| OidcError::ProviderError("the token endpoint refused the code or did not answer"))?;

        let id_token = token
            .extra_fields()
            .id_token()
            .ok_or(OidcError::TokenInvalid("the token response has no ID token"))?;
        let raw = id_token.to_string();
        let snapshot = self.keys_for_token(snapshot, &raw).await?;
        let claims = check_id_token(
            &raw,
            &snapshot.jwks,
            &self.issuer,
            &self.client_id,
            nonce,
            Utc::now(),
        )?;

        let subject = claims.subject().as_str().to_string();
        let mut email = claims.email().map(|e| e.as_str().to_string());
        let mut email_verified = claims.email_verified();

        if email.is_none() && client.user_info_url().is_some() {
            let info: CoreUserInfoClaims = client
                .user_info(token.access_token().clone(), Some(claims.subject().clone()))
                .map_err(|_| OidcError::ProviderError("the provider has no userinfo endpoint"))?
                .request_async(&self.http)
                .await
                .map_err(map_userinfo_error)?;
            if info.subject().as_str() != subject.as_str() {
                return Err(OidcError::TokenInvalid("userinfo subject differs from the ID token"));
            }
            email = info.email().map(|e| e.as_str().to_string());
            email_verified = info.email_verified();
        }

        let tokens = token_set(&token);
        Ok((
            VerifiedLogin {
                subject,
                email,
                email_verified,
            },
            tokens,
        ))
    }

    /// Trades a refresh token for a new access token. The answer may carry a rotated refresh
    /// token. The error says whether the provider refused the grant.
    pub async fn refresh_access_token(&self, refresh_token: &str) -> Result<TokenSet, RefreshError> {
        let snapshot = self
            .snapshot()
            .await
            .map_err(|_| RefreshError::Unreachable(MSG_REFRESH_UNREACHABLE))?;
        let endpoint = snapshot
            .metadata
            .token_endpoint()
            .ok_or(RefreshError::Unreachable("the provider has no token endpoint"))?;
        let secret = (!self.config.client_secret.is_empty()).then_some(self.config.client_secret.as_str());
        let request = refresh_request(
            refresh_token,
            &self.config.client_id,
            secret,
            uses_post_auth(&snapshot.metadata),
        );
        let mut builder = self
            .http
            .post(endpoint.as_str())
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(request.body);
        if let Some((user, pass)) = request.basic {
            builder = builder.basic_auth(user, Some(pass));
        }
        let response = builder
            .send()
            .await
            .map_err(|_| RefreshError::Unreachable(MSG_REFRESH_UNREACHABLE))?;
        let status = response.status();
        // A body that cannot be read leaves the body empty. Then the parse below fails.
        let body = read_capped(response).await.unwrap_or_default();
        refresh_outcome(status, &body)
    }

    /// Asks the provider to revoke a refresh token (RFC 7009). The caller decides what a failure
    /// means. The token is never logged or returned.
    pub async fn revoke_refresh_token(&self, token: &str) -> Result<(), RevokeError> {
        let doc: serde_json::Value = {
            let response = self
                .http
                .get(discovery_url(&self.config.issuer))
                .send()
                .await
                .map_err(|_| RevokeError::Failed)?;
            if !response.status().is_success() {
                return Err(RevokeError::Failed);
            }
            let body = read_capped(response).await.map_err(|_| RevokeError::Failed)?;
            serde_json::from_slice(&body).map_err(|_| RevokeError::Failed)?
        };
        let endpoint = revocation_endpoint(&doc, self.config.allow_http).ok_or(RevokeError::NoEndpoint)?;
        let (body, basic) = revoke_form(
            token,
            &self.config.client_id,
            &self.config.client_secret,
            post_auth_from_discovery(&doc),
        );
        let mut builder = self
            .http
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body);
        if let Some((user, pass)) = basic {
            builder = builder.basic_auth(user, Some(pass));
        }
        let response = builder.send().await.map_err(|_| RevokeError::Failed)?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(RevokeError::Failed)
        }
    }

    /// Returns the keys that hold the token's `kid`. If the kid is unknown, it refetches the keys
    /// once, when the last key fetch is at least 60 seconds old. A kid still unknown is `TokenInvalid`.
    async fn keys_for_token(&self, current: Arc<Snapshot>, raw: &str) -> Result<Arc<Snapshot>, OidcError> {
        let Some(kid) = token_kid(raw) else {
            return Ok(current);
        };
        if current.has_kid(&kid) {
            return Ok(current);
        }
        // Reserve the refetch in the cache before the network call, so two sign-ins cannot both
        // refetch. The lock is released before the fetch.
        let reserved = {
            let mut guard = self.cache.lock().await;
            let latest = guard.as_ref().map(Arc::clone).unwrap_or_else(|| Arc::clone(&current));
            // Another sign-in may have refetched the keys while this one waited for the lock.
            if latest.has_kid(&kid) {
                return Ok(latest);
            }
            if !key_refetch_allowed(latest.keys_fetched, Instant::now()) {
                return Err(OidcError::TokenInvalid(MSG_UNKNOWN_KID));
            }
            let reserved = Arc::new(Snapshot {
                metadata: latest.metadata.clone(),
                jwks: latest.jwks.clone(),
                fetched: latest.fetched,
                keys_fetched: Instant::now(),
            });
            *guard = Some(Arc::clone(&reserved));
            reserved
        };
        let jwks = CoreJsonWebKeySet::fetch_async(reserved.metadata.jwks_uri(), &self.http)
            .await
            .map_err(|_| OidcError::ProviderError("the published keys could not be fetched"))?;
        let fresh = Arc::new(Snapshot {
            metadata: reserved.metadata.clone(),
            jwks,
            fetched: reserved.fetched,
            keys_fetched: reserved.keys_fetched,
        });
        {
            let mut guard = self.cache.lock().await;
            if guard.as_ref().is_some_and(|s| Arc::ptr_eq(s, &reserved)) {
                *guard = Some(Arc::clone(&fresh));
            }
        }
        if fresh.has_kid(&kid) {
            Ok(fresh)
        } else {
            Err(OidcError::TokenInvalid(MSG_UNKNOWN_KID))
        }
    }

    /// Returns the cached snapshot, or fetches a new one when it is older than one hour or absent.
    /// The lock is not held during the fetch. A failed fetch leaves nothing cached.
    async fn snapshot(&self) -> Result<Arc<Snapshot>, OidcError> {
        if let Some(current) = self.fresh_cached().await {
            return Ok(current);
        }
        // One fetch at a time. The fetch gate is held across the fetch, so a caller that waited
        // reads the cache that the first caller filled.
        let mut gate = self.fetch_gate.lock().await;
        if let Some(current) = self.fresh_cached().await {
            return Ok(current);
        }
        if gate.refused(Instant::now()) {
            return Err(OidcError::ProviderError("the provider was unreachable a moment ago"));
        }
        match self.fetch().await {
            Ok(snapshot) => {
                gate.clear();
                let fresh = Arc::new(snapshot);
                *self.cache.lock().await = Some(Arc::clone(&fresh));
                Ok(fresh)
            }
            Err(err) => {
                gate.note_failure(Instant::now());
                *self.cache.lock().await = None;
                Err(err)
            }
        }
    }

    /// The cached snapshot, when it is younger than the cache lifetime.
    async fn fresh_cached(&self) -> Option<Arc<Snapshot>> {
        let guard = self.cache.lock().await;
        guard.as_ref().filter(|c| c.fetched.elapsed() < CACHE_TTL).map(Arc::clone)
    }

    /// Fetches discovery, checks the issuer and every endpoint, then fetches the published keys.
    /// The keys are fetched only after the endpoint check, so an http key address is never used.
    async fn fetch(&self) -> Result<Snapshot, OidcError> {
        let response = self
            .http
            .get(discovery_url(&self.config.issuer).as_str())
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| OidcError::ProviderError("the discovery request failed"))?;
        if !response.status().is_success() {
            return Err(OidcError::ProviderError("discovery answered with an error status"));
        }
        let body = response
            .bytes()
            .await
            .map_err(|_| OidcError::ProviderError("the discovery answer could not be read"))?;
        let metadata: CoreProviderMetadata = serde_json::from_slice(&body)
            .map_err(|_| OidcError::ProviderError("the discovery document is not valid"))?;
        check_discovery_issuer(metadata.issuer().as_str(), &self.config.issuer)?;
        check_metadata_endpoints(&metadata, self.config.allow_http)?;

        let jwks = CoreJsonWebKeySet::fetch_async(metadata.jwks_uri(), &self.http)
            .await
            .map_err(|_| OidcError::ProviderError("the published keys could not be fetched"))?;
        let now = Instant::now();
        Ok(Snapshot {
            metadata,
            jwks,
            fetched: now,
            keys_fetched: now,
        })
    }

}

/// True when the URL uses https, or http while `allow_http` is set.
fn scheme_allowed(url: &str, allow_http: bool) -> bool {
    url.starts_with("https://") || (allow_http && url.starts_with("http://"))
}

/// Checks that the issuer's endpoints use https. Pure, so tests can call it.
fn check_metadata_endpoints(metadata: &CoreProviderMetadata, allow_http: bool) -> Result<(), OidcError> {
    let mut endpoints: Vec<&str> = vec![
        metadata.authorization_endpoint().as_str(),
        metadata.jwks_uri().as_str(),
    ];
    if let Some(token) = metadata.token_endpoint() {
        endpoints.push(token.as_str());
    }
    if let Some(userinfo) = metadata.userinfo_endpoint() {
        endpoints.push(userinfo.as_str());
    }
    if endpoints.iter().all(|url| scheme_allowed(url, allow_http)) {
        Ok(())
    } else {
        Err(OidcError::ProviderError("a discovery endpoint is not https"))
    }
}

/// The raw tokens of a token answer, as a `TokenSet`.
fn token_set(token: &CoreTokenResponse) -> TokenSet {
    TokenSet {
        access_token: token.access_token().secret().to_string(),
        refresh_token: token.refresh_token().map(|r| r.secret().to_string()),
        expires_in: token.expires_in().map(|d| d.as_secs()),
    }
}

/// The revocation address of a discovery document, when it has one that the server may call.
pub fn revocation_endpoint(discovery: &serde_json::Value, allow_http: bool) -> Option<String> {
    let url = discovery.get("revocation_endpoint")?.as_str()?;
    scheme_allowed(url, allow_http).then(|| url.to_string())
}

/// True when a discovery document lists `client_secret_post` and nothing else.
pub fn post_auth_from_discovery(discovery: &serde_json::Value) -> bool {
    discovery
        .get("token_endpoint_auth_methods_supported")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|methods| {
            !methods.is_empty() && methods.iter().all(|m| m.as_str() == Some("client_secret_post"))
        })
}

/// The revoke body (RFC 7009) and, for basic client authentication, the basic pair. Built here, not
/// in the async caller, so no serializer is held across an await. A public client sends its ID only.
fn revoke_form(
    token: &str,
    client_id: &str,
    client_secret: &str,
    post_auth: bool,
) -> (String, Option<(String, String)>) {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("token", token);
    form.append_pair("token_type_hint", "refresh_token");
    if client_secret.is_empty() {
        form.append_pair("client_id", client_id);
        return (form.finish(), None);
    }
    if post_auth {
        form.append_pair("client_id", client_id);
        form.append_pair("client_secret", client_secret);
        return (form.finish(), None);
    }
    let basic = (
        form_urlencoded::byte_serialize(client_id.as_bytes()).collect::<String>(),
        form_urlencoded::byte_serialize(client_secret.as_bytes()).collect::<String>(),
    );
    (form.finish(), Some(basic))
}

/// Why a revoke did not happen. Neither holds provider text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevokeError {
    /// The discovery document lists no revocation address the server may call.
    NoEndpoint,
    /// The discovery or the revoke request failed, or the provider refused it.
    Failed,
}

/// True when discovery lists `client_secret_post` and nothing else. Otherwise basic is used.
pub fn uses_post_auth(metadata: &CoreProviderMetadata) -> bool {
    metadata
        .token_endpoint_auth_methods_supported()
        .map(|methods| {
            !methods.is_empty() && methods.iter().all(|m| *m == CoreClientAuthMethod::ClientSecretPost)
        })
        .unwrap_or(false)
}

/// The refresh grant as sent: the form body, and the basic pair when basic authentication is used.
/// The client secret sits in one of the two, never in both.
pub struct RefreshRequest {
    pub body: String,
    pub basic: Option<(String, String)>,
}

impl fmt::Debug for RefreshRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RefreshRequest")
            .field("body", &"<hidden>")
            .field("basic", &self.basic.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

/// Builds the refresh grant (RFC 6749, section 6). Pure, so tests can check the form. With no
/// secret the client is public and sends its ID in the body. With a secret it sends both in the
/// body (`post_auth`), or in a basic header with both values form-encoded.
pub fn refresh_request(
    refresh_token: &str,
    client_id: &str,
    client_secret: Option<&str>,
    post_auth: bool,
) -> RefreshRequest {
    let mut form = form_urlencoded::Serializer::new(String::new());
    form.append_pair("grant_type", "refresh_token");
    form.append_pair("refresh_token", refresh_token);
    match client_secret {
        None => {
            form.append_pair("client_id", client_id);
            RefreshRequest {
                body: form.finish(),
                basic: None,
            }
        }
        Some(secret) if post_auth => {
            form.append_pair("client_id", client_id);
            form.append_pair("client_secret", secret);
            RefreshRequest {
                body: form.finish(),
                basic: None,
            }
        }
        Some(secret) => RefreshRequest {
            body: form.finish(),
            basic: Some((
                form_urlencoded::byte_serialize(client_id.as_bytes()).collect(),
                form_urlencoded::byte_serialize(secret.as_bytes()).collect(),
            )),
        },
    }
}

/// Maps a refresh answer to the outcome. Status 400, 401 and 403 are `Refused`, whatever the body
/// says. Every other error status is `Unreachable`, including 5xx. A 200 answer is read for
/// `access_token` (required), `refresh_token` and `expires_in`. A bad 200 body is `Unreachable`.
pub fn refresh_outcome(status: reqwest::StatusCode, body: &[u8]) -> Result<TokenSet, RefreshError> {
    if matches!(status.as_u16(), 400 | 401) {
        return Err(if oauth_error_code(body).as_deref() == Some("invalid_grant") {
            RefreshError::Refused
        } else {
            RefreshError::Rejected
        });
    }
    if status.as_u16() == 403 {
        return Err(RefreshError::Rejected);
    }
    if !status.is_success() {
        return Err(RefreshError::Unreachable(MSG_REFRESH_UNREACHABLE));
    }
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| RefreshError::Unreachable(MSG_REFRESH_UNREACHABLE))?;
    let access_token = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or(RefreshError::Unreachable(MSG_REFRESH_UNREACHABLE))?;
    Ok(TokenSet {
        access_token: access_token.to_string(),
        refresh_token: value
            .get("refresh_token")
            .and_then(serde_json::Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_string),
        expires_in: value.get("expires_in").and_then(serde_json::Value::as_u64),
    })
}

/// Parameter names that the client sets itself. An extra parameter may not use one of them,
/// in any letter case.
const PROTOCOL_PARAMS: [&str; 8] = [
    "response_type",
    "client_id",
    "redirect_uri",
    "scope",
    "state",
    "nonce",
    "code_challenge",
    "code_challenge_method",
];

/// Refuses an extra parameter whose name is a protocol parameter. Pure, so tests can call it.
pub fn check_extra_params(extra: &[(&str, &str)]) -> Result<(), OidcError> {
    let clash = extra
        .iter()
        .any(|(name, _)| PROTOCOL_PARAMS.iter().any(|p| p.eq_ignore_ascii_case(name)));
    if clash {
        Err(OidcError::Config("an extra parameter names a protocol parameter"))
    } else {
        Ok(())
    }
}

fn map_userinfo_error<RE: std::error::Error + 'static>(err: UserInfoError<RE>) -> OidcError {
    match err {
        UserInfoError::ClaimsVerification(_) => {
            OidcError::TokenInvalid("userinfo subject differs from the ID token")
        }
        _ => OidcError::ProviderError("the userinfo endpoint did not answer"),
    }
}

/// Checks a raw ID token against the published keys. It returns the claims or
/// `TokenInvalid`. It does no network call, so tests can run it on signed test tokens.
///
/// It checks the signature (RS256 or ES256 only), `iss` (exact string), `aud` (holds the client
/// ID), `azp` (equal to the client ID when there are several audiences), `exp`, `iat` (within
/// five minutes of `now`) and `nonce`.
pub fn check_id_token(
    raw: &str,
    jwks: &CoreJsonWebKeySet,
    issuer: &IssuerUrl,
    client_id: &ClientId,
    nonce: &str,
    now: DateTime<Utc>,
) -> Result<CoreIdTokenClaims, OidcError> {
    let bad = |m: &'static str| OidcError::TokenInvalid(m);
    let token = CoreIdToken::from_str(raw).map_err(|_| bad(MSG_NOT_JWT))?;
    let alg_allowed = matches!(
        token.signing_alg(),
        Ok(CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256) | Ok(CoreJwsSigningAlgorithm::EcdsaP256Sha256)
    );
    if !alg_allowed {
        return Err(bad(MSG_ALG));
    }

    // The public-client verifier has no client secret, so no symmetric key can verify a token.
    let verifier: CoreIdTokenVerifier<'_> =
        CoreIdTokenVerifier::new_public_client(client_id.clone(), issuer.clone(), jwks.clone())
            .set_allowed_algs([
                CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256,
                CoreJwsSigningAlgorithm::EcdsaP256Sha256,
            ])
            .require_issuer_match(true)
            .require_audience_match(true)
            // The client checks azp below, so other audiences pass this step.
            .set_other_audience_verifier_fn(|_| true)
            .set_time_fn(move || now);

    let expected_nonce = Nonce::new(nonce.to_string());
    let claims = token
        .into_claims(&verifier, &expected_nonce)
        .map_err(|e| bad(claims_error_message(&e)))?;

    if (claims.issue_time() - now).num_seconds().abs() > MAX_IAT_SKEW_SECS {
        return Err(bad(MSG_IAT));
    }
    // azp must name this client whenever it is present. With several audiences it is required.
    match claims.authorized_party() {
        Some(azp) if azp.as_str() != client_id.as_str() => return Err(bad(MSG_AZP_MISMATCH)),
        None if claims.audiences().len() > 1 => return Err(bad(MSG_AZP_MISSING)),
        _ => {}
    }
    Ok(claims)
}

/// Messages for each refusal. Tests match on these, so each check has its own fixed text.
const MSG_NOT_JWT: &str = "the ID token is not a signed JWT";
const MSG_ALG: &str = "the ID token signature algorithm is not RS256 or ES256";
const MSG_ISSUER: &str = "the issuer does not match";
const MSG_AUD: &str = "the audience does not hold the client ID";
const MSG_AZP_MISMATCH: &str = "azp is not the client ID";
const MSG_AZP_MISSING: &str = "azp is missing with several audiences";
const MSG_IAT: &str = "the ID token was issued outside the five minute window";
const MSG_EXPIRED: &str = "the ID token is expired";
const MSG_NONCE: &str = "the nonce does not match";
const MSG_SIGNATURE: &str = "the signature check failed";
const MSG_UNSUPPORTED: &str = "the ID token uses an unsupported feature";
const MSG_OTHER: &str = "the ID token did not pass its checks";
const MSG_UNKNOWN_KID: &str = "the key ID is not in the published keys";

/// A fixed message for each failed ID token check. No claim value goes into it.
fn claims_error_message(err: &ClaimsVerificationError) -> &'static str {
    match err {
        ClaimsVerificationError::InvalidIssuer(_) => MSG_ISSUER,
        ClaimsVerificationError::InvalidAudience(_) => MSG_AUD,
        ClaimsVerificationError::Expired(_) => MSG_EXPIRED,
        ClaimsVerificationError::InvalidNonce(_) => MSG_NONCE,
        ClaimsVerificationError::SignatureVerification(_) => MSG_SIGNATURE,
        ClaimsVerificationError::Unsupported(_) => MSG_UNSUPPORTED,
        _ => MSG_OTHER,
    }
}

/// The discovery address for an issuer. Trailing slashes are trimmed first, so the issuer path
/// stays whole with or without a slash at its end.
pub fn discovery_url(issuer: &str) -> String {
    format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'))
}

/// The issuer in the discovery document must equal the configured issuer as an exact string.
fn check_discovery_issuer(found: &str, configured: &str) -> Result<(), OidcError> {
    if found == configured {
        Ok(())
    } else {
        Err(OidcError::ProviderError("discovery names another issuer"))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use openidconnect::core::CoreJsonWebKeySet;
    use ring::hmac;
    use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
    use serde_json::{Value, json};

    /// A throwaway RSA key made for these tests (openssl genpkey). It signs nothing real.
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
    /// The modulus of `TEST_KEY` in base64url, for the JWKS.
    const TEST_JWK_N: &str = "uhiQ5LMq0cXHLMFWss6UdHnR1YwQrMfizoTDmftXnXNh9rxbquruyXzbp55mRUkMUArNVESecWTzIJk-g_F5lNk_CbJzkpAidqPNYII4yJLsX2E6gbcL1SofEsDqztcNa8MSrw2iDfiuiRvHQHvKRBzyqLSs46WRoff93JwI-6wg-ilxiAXmUv36xi9KA1sTjlGhXI_Xu5eE0miY-dlTegl3uVw74VNhgyA-mbcDOUxAsilk_gqeqvS8rKFIC_D8fFYemYjFwwjtGfAEyfSKA9dy-LTME9VUTh_j7W7kY-U4Ej8QZSmH1mkS7pSPPtPwaqsQd7wCj7OLWXe2DBzHEQ";
    const KID: &str = "test-key";
    const ISSUER: &str = "https://auth.example.test/application/o/pdm/";
    const CLIENT_ID: &str = "pdm-test-client";
    const CLIENT_SECRET: &str = "test-client-secret-value";
    const NONCE: &str = "nonce-under-test";
    const SUB: &str = "user-123";

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).expect("a valid timestamp")
    }

    fn issuer() -> IssuerUrl {
        IssuerUrl::new(ISSUER.to_string()).expect("issuer")
    }

    fn client_id() -> ClientId {
        ClientId::new(CLIENT_ID.to_string())
    }

    fn jwks() -> CoreJsonWebKeySet {
        let v = json!({"keys": [{"kty": "RSA", "kid": KID, "alg": "RS256", "use": "sig", "n": TEST_JWK_N, "e": "AQAB"}]});
        serde_json::from_value(v).expect("jwks")
    }

    fn key_pair() -> RsaKeyPair {
        let body: String = TEST_KEY
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("-----"))
            .collect();
        let der = base64::engine::general_purpose::STANDARD.decode(body).expect("pem body");
        RsaKeyPair::from_pkcs8(&der).expect("test key")
    }

    fn b64(bytes: &[u8]) -> String {
        URL_SAFE_NO_PAD.encode(bytes)
    }

    /// Signs header and payload with RS256 and the given key ID.
    fn sign_rs256(kid: &str, payload: &Value) -> String {
        let header = b64(json!({"alg": "RS256", "typ": "JWT", "kid": kid}).to_string().as_bytes());
        let input = format!("{header}.{}", b64(payload.to_string().as_bytes()));
        let pair = key_pair();
        let mut sig = vec![0u8; pair.public().modulus_len()];
        pair.sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), input.as_bytes(), &mut sig)
            .expect("sign");
        format!("{input}.{}", b64(&sig))
    }

    fn good_claims() -> Value {
        let t = now().timestamp();
        json!({
            "iss": ISSUER, "sub": SUB, "aud": CLIENT_ID, "exp": t + 300, "iat": t,
            "nonce": NONCE, "email": "person@example.test", "email_verified": true,
        })
    }

    fn with(mut claims: Value, key: &str, value: Value) -> Value {
        claims[key] = value;
        claims
    }

    fn check(token: &str, nonce: &str) -> Result<CoreIdTokenClaims, OidcError> {
        check_id_token(token, &jwks(), &issuer(), &client_id(), nonce, now())
    }

    /// The fixed message for a refused token, or `None` when the token passes.
    fn refusal(token: &str, nonce: &str) -> Option<&'static str> {
        match check(token, nonce) {
            Err(OidcError::TokenInvalid(message)) => Some(message),
            _ => None,
        }
    }

    fn settings(issuer: &str, allow_http: bool) -> OidcConfig {
        OidcConfig {
            issuer: issuer.to_string(),
            client_id: CLIENT_ID.to_string(),
            client_secret: CLIENT_SECRET.to_string(),
            redirect_uri: "https://pdm.example.test/auth/oidc/callback".to_string(),
            allow_http,
        }
    }

    #[test]
    fn a_failed_fetch_is_remembered_for_thirty_seconds_only() {
        let start = Instant::now();
        let mut memory = FailureMemory::default();
        assert!(!memory.refused(start), "nothing remembered at first");
        memory.note_failure(start);
        assert!(memory.refused(start + Duration::from_secs(29)), "inside the window");
        assert!(!memory.refused(start + Duration::from_secs(30)), "the window is over at 30 s");
        memory.clear();
        assert!(!memory.refused(start + Duration::from_secs(1)), "a success clears the memory");
    }

    #[test]
    fn good_token_passes() {
        let claims = check(&sign_rs256(KID, &good_claims()), NONCE).expect("good token");
        assert_eq!(claims.subject().as_str(), SUB);
        assert_eq!(claims.email().map(|e| e.as_str().to_string()).as_deref(), Some("person@example.test"));
        assert_eq!(claims.email_verified(), Some(true));
    }

    #[test]
    fn wrong_audience_is_refused() {
        let token = sign_rs256(KID, &with(good_claims(), "aud", json!("some-other-client")));
        assert_eq!(refusal(&token, NONCE), Some(MSG_AUD));
    }

    #[test]
    fn several_audiences_need_matching_azp() {
        let multi = with(good_claims(), "aud", json!([CLIENT_ID, "other-client"]));
        assert_eq!(refusal(&sign_rs256(KID, &multi), NONCE), Some(MSG_AZP_MISSING));
        let wrong_azp = with(multi.clone(), "azp", json!("other-client"));
        assert_eq!(refusal(&sign_rs256(KID, &wrong_azp), NONCE), Some(MSG_AZP_MISMATCH));
        let right_azp = with(multi, "azp", json!(CLIENT_ID));
        assert_eq!(refusal(&sign_rs256(KID, &right_azp), NONCE), None);
    }

    #[test]
    fn azp_naming_another_client_is_refused_with_one_audience() {
        let token = sign_rs256(KID, &with(good_claims(), "azp", json!("other-client")));
        assert_eq!(refusal(&token, NONCE), Some(MSG_AZP_MISMATCH));
        let own = sign_rs256(KID, &with(good_claims(), "azp", json!(CLIENT_ID)));
        assert_eq!(refusal(&own, NONCE), None);
    }

    #[test]
    fn wrong_issuer_is_refused() {
        let token = sign_rs256(KID, &with(good_claims(), "iss", json!("https://auth.example.test/other/")));
        assert_eq!(refusal(&token, NONCE), Some(MSG_ISSUER));
    }

    #[test]
    fn issuer_trailing_slash_difference_is_refused() {
        let without_slash = ISSUER.trim_end_matches('/');
        let token = sign_rs256(KID, &with(good_claims(), "iss", json!(without_slash)));
        assert_eq!(refusal(&token, NONCE), Some(MSG_ISSUER));
    }

    #[test]
    fn expired_token_is_refused() {
        let t = now().timestamp();
        let token = sign_rs256(KID, &with(good_claims(), "exp", json!(t - 60)));
        assert_eq!(refusal(&token, NONCE), Some(MSG_EXPIRED));
    }

    #[test]
    fn issued_ten_minutes_ahead_is_refused() {
        let t = now().timestamp();
        let claims = with(with(good_claims(), "iat", json!(t + 600)), "exp", json!(t + 900));
        assert_eq!(refusal(&sign_rs256(KID, &claims), NONCE), Some(MSG_IAT));
    }

    #[test]
    fn bad_signature_is_refused() {
        let good = sign_rs256(KID, &good_claims());
        let other = sign_rs256(KID, &with(good_claims(), "sub", json!("someone-else")));
        let parts: Vec<&str> = good.split('.').collect();
        let other_parts: Vec<&str> = other.split('.').collect();
        // Keep the good signature, put in the other payload.
        let tampered = format!("{}.{}.{}", parts[0], other_parts[1], parts[2]);
        assert_eq!(refusal(&tampered, NONCE), Some(MSG_SIGNATURE));
    }

    #[test]
    fn wrong_nonce_is_refused() {
        let token = sign_rs256(KID, &good_claims());
        assert_eq!(refusal(&token, "a-different-nonce"), Some(MSG_NONCE));
    }

    #[test]
    fn alg_none_is_refused() {
        let header = b64(json!({"alg": "none", "typ": "JWT"}).to_string().as_bytes());
        let token = format!("{header}.{}.", b64(good_claims().to_string().as_bytes()));
        assert_eq!(refusal(&token, NONCE), Some(MSG_ALG));
    }

    #[test]
    fn hs256_signed_with_client_secret_is_refused() {
        let header = b64(json!({"alg": "HS256", "typ": "JWT", "kid": KID}).to_string().as_bytes());
        let input = format!("{header}.{}", b64(good_claims().to_string().as_bytes()));
        let key = hmac::Key::new(hmac::HMAC_SHA256, CLIENT_SECRET.as_bytes());
        let sig = hmac::sign(&key, input.as_bytes());
        let token = format!("{input}.{}", b64(sig.as_ref()));
        assert_eq!(refusal(&token, NONCE), Some(MSG_ALG));
    }

    #[test]
    fn hs256_keyed_with_the_jwks_modulus_is_refused() {
        // The public key bytes as an HMAC secret: the classic algorithm confusion attack.
        let modulus = URL_SAFE_NO_PAD.decode(TEST_JWK_N).expect("modulus");
        let header = b64(json!({"alg": "HS256", "typ": "JWT", "kid": KID}).to_string().as_bytes());
        let input = format!("{header}.{}", b64(good_claims().to_string().as_bytes()));
        let key = hmac::Key::new(hmac::HMAC_SHA256, &modulus);
        let sig = hmac::sign(&key, input.as_bytes());
        let token = format!("{input}.{}", b64(sig.as_ref()));
        assert_eq!(refusal(&token, NONCE), Some(MSG_ALG));
    }

    #[test]
    fn unknown_key_id_is_refused() {
        let token = sign_rs256("some-other-key", &good_claims());
        assert_eq!(refusal(&token, NONCE), Some(MSG_SIGNATURE));
    }

    #[test]
    fn discovery_with_http_endpoint_is_refused_without_allow_http() {
        let base = "http://auth.example.test/application/o/pdm/";
        let metadata: CoreProviderMetadata = serde_json::from_value(metadata_json(base)).expect("metadata");
        assert_eq!(
            check_metadata_endpoints(&metadata, false),
            Err(OidcError::ProviderError("a discovery endpoint is not https"))
        );
        assert_eq!(check_metadata_endpoints(&metadata, true), Ok(()));
    }

    #[test]
    fn discovery_on_another_https_host_is_accepted() {
        let base = "https://sso-endpoints.example.test/o/pdm/";
        let metadata: CoreProviderMetadata = serde_json::from_value(metadata_json(base)).expect("metadata");
        assert_eq!(check_metadata_endpoints(&metadata, false), Ok(()));
    }

    #[test]
    fn issuer_must_be_https_unless_allow_http() {
        assert!(matches!(
            OidcProvider::new(settings("http://auth.example.test/o/", false)),
            Err(OidcError::Config(_))
        ));
        assert!(OidcProvider::new(settings("http://auth.example.test/o/", true)).is_ok());
        assert!(OidcProvider::new(settings(ISSUER, false)).is_ok());
    }

    #[test]
    fn provider_keeps_the_issuer_exactly_as_given() {
        let with_slash = OidcProvider::new(settings(ISSUER, false)).expect("provider");
        assert_eq!(with_slash.issuer.as_str(), ISSUER);
        assert_eq!(
            discovery_url(&with_slash.config.issuer),
            format!("{ISSUER}.well-known/openid-configuration")
        );
        let without_slash = OidcProvider::new(settings(ISSUER.trim_end_matches('/'), false)).expect("provider");
        assert_eq!(without_slash.issuer.as_str(), ISSUER.trim_end_matches('/'));
        assert!(without_slash.issuer != with_slash.issuer);
    }

    #[test]
    fn discovery_url_keeps_the_issuer_path_with_or_without_a_slash() {
        let expected = "https://auth.example.test/application/o/pdm/.well-known/openid-configuration";
        assert_eq!(discovery_url("https://auth.example.test/application/o/pdm/"), expected);
        assert_eq!(discovery_url("https://auth.example.test/application/o/pdm"), expected);
    }

    #[test]
    fn discovery_issuer_differing_by_a_trailing_slash_is_refused() {
        let without_slash = ISSUER.trim_end_matches('/');
        assert_eq!(
            check_discovery_issuer(without_slash, ISSUER),
            Err(OidcError::ProviderError("discovery names another issuer"))
        );
        assert_eq!(check_discovery_issuer(ISSUER, ISSUER), Ok(()));
    }

    #[test]
    fn key_refetch_waits_sixty_seconds() {
        let last = Instant::now();
        assert!(!key_refetch_allowed(last, last));
        assert!(!key_refetch_allowed(last, last + Duration::from_secs(59)));
        assert!(key_refetch_allowed(last, last + Duration::from_secs(60)));
    }

    #[test]
    fn token_kid_reads_only_the_header() {
        let with_kid = sign_rs256(KID, &good_claims());
        assert_eq!(token_kid(&with_kid).as_deref(), Some(KID));
        let header = b64(json!({"alg": "RS256"}).to_string().as_bytes());
        let no_kid = format!("{header}.{}.sig", b64(good_claims().to_string().as_bytes()));
        assert_eq!(token_kid(&no_kid), None);
        assert_eq!(token_kid("not-a-token"), None);
    }

    #[test]
    fn authorization_url_asks_for_the_right_things() {
        let metadata: CoreProviderMetadata =
            serde_json::from_value(metadata_json("https://auth.example.test/application/o/pdm/")).expect("metadata");
        let config = settings(ISSUER, false);
        let redirect = RedirectUrl::new(config.redirect_uri.clone()).expect("redirect");
        let client = provider_client!(config, redirect, metadata);
        let verifier = "v".repeat(43);
        let url = build_authorize_url!(client, "state-value", NONCE, verifier);
        let expected_challenge = b64(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
        assert!(url.starts_with("https://auth.example.test/application/o/pdm/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains(&format!("client_id={CLIENT_ID}")));
        assert!(url.contains("redirect_uri=https%3A%2F%2Fpdm.example.test%2Fauth%2Foidc%2Fcallback"));
        assert!(url.contains("scope=openid+email+profile") || url.contains("scope=openid%20email%20profile"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&format!("code_challenge={expected_challenge}")));
        assert!(url.contains("state=state-value"));
        assert!(url.contains(&format!("nonce={NONCE}")));
    }

    #[test]
    fn flow_secrets_have_the_right_shape_and_debug_hides_them() {
        let secrets = new_flow_secrets().expect("secrets");
        assert_eq!(secrets.state.len(), 43);
        assert_eq!(secrets.nonce.len(), 43);
        assert_eq!(secrets.pkce_verifier.len(), 43);
        assert_ne!(secrets.state, secrets.nonce);
        assert!(!format!("{secrets:?}").contains(&secrets.pkce_verifier));
    }

    #[test]
    fn config_debug_hides_the_client_secret() {
        assert!(!format!("{:?}", settings(ISSUER, false)).contains(CLIENT_SECRET));
    }

    #[test]
    fn errors_carry_only_fixed_messages() {
        let e = OidcError::TokenInvalid("the nonce does not match");
        assert_eq!(e.reason(), "token_invalid");
        assert_eq!(e.to_string(), "token_invalid: the nonce does not match");
        assert_eq!(OidcError::ProviderError("x").reason(), "provider_error");
    }

    #[test]
    fn invalid_grant_on_400_or_401_marks_the_grant_refused() {
        for code in [400u16, 401] {
            let status = reqwest::StatusCode::from_u16(code).expect("status");
            assert_eq!(refresh_outcome(status, br#"{"error":"invalid_grant"}"#), Err(RefreshError::Refused));
        }
    }

    #[test]
    fn other_oauth_errors_on_400_or_401_keep_the_status() {
        for code in [400u16, 401] {
            let status = reqwest::StatusCode::from_u16(code).expect("status");
            for body in [
                br#"{"error":"invalid_client"}"#.as_slice(),
                br#"{"error":"unauthorized_client"}"#.as_slice(),
                br#"{"error":"invalid_scope"}"#.as_slice(),
                b"<html>no</html>".as_slice(),
                b"".as_slice(),
            ] {
                assert_eq!(refresh_outcome(status, body), Err(RefreshError::Rejected));
            }
        }
    }

    #[test]
    fn a_403_keeps_the_status_whatever_the_body() {
        let status = reqwest::StatusCode::FORBIDDEN;
        assert_eq!(refresh_outcome(status, br#"{"error":"invalid_grant"}"#), Err(RefreshError::Rejected));
    }

    #[test]
    fn revocation_needs_an_endpoint_the_server_may_call() {
        let with = serde_json::json!({ "revocation_endpoint": "https://auth.example.test/revoke" });
        assert_eq!(revocation_endpoint(&with, false).as_deref(), Some("https://auth.example.test/revoke"));
        let plain = serde_json::json!({ "revocation_endpoint": "http://auth.example.test/revoke" });
        assert_eq!(revocation_endpoint(&plain, false), None, "http is refused without the test switch");
        assert!(revocation_endpoint(&serde_json::json!({}), false).is_none());
    }

    #[test]
    fn post_auth_is_read_from_the_discovery_methods() {
        let post = serde_json::json!({ "token_endpoint_auth_methods_supported": ["client_secret_post"] });
        assert!(post_auth_from_discovery(&post));
        let both = serde_json::json!({ "token_endpoint_auth_methods_supported": ["client_secret_basic", "client_secret_post"] });
        assert!(!post_auth_from_discovery(&both));
        assert!(!post_auth_from_discovery(&serde_json::json!({})));
    }

    #[test]
    fn refresh_5xx_and_other_errors_are_unreachable() {
        for code in [500u16, 502, 503, 404, 429] {
            let status = reqwest::StatusCode::from_u16(code).expect("status");
            assert_eq!(
                refresh_outcome(status, br#"{"error":"invalid_grant"}"#),
                Err(RefreshError::Unreachable(MSG_REFRESH_UNREACHABLE))
            );
        }
    }

    #[test]
    fn a_good_refresh_answer_gives_the_tokens() {
        let ok = reqwest::StatusCode::OK;
        let set = refresh_outcome(
            ok,
            br#"{"access_token":"new-access","expires_in":3599,"refresh_token":"rotated"}"#,
        )
        .expect("tokens");
        assert_eq!(set.access_token, "new-access");
        assert_eq!(set.expires_in, Some(3599));
        assert_eq!(set.refresh_token.as_deref(), Some("rotated"));
        let plain = refresh_outcome(ok, br#"{"access_token":"a"}"#).expect("tokens");
        assert_eq!(plain.refresh_token, None);
        assert_eq!(plain.expires_in, None);
    }

    #[test]
    fn a_bad_200_body_is_unreachable() {
        let ok = reqwest::StatusCode::OK;
        let unreachable = Err(RefreshError::Unreachable(MSG_REFRESH_UNREACHABLE));
        assert_eq!(refresh_outcome(ok, b"not json"), unreachable);
        assert_eq!(refresh_outcome(ok, b""), unreachable);
        assert_eq!(refresh_outcome(ok, br#"{"access_token":""}"#), unreachable);
        assert_eq!(refresh_outcome(ok, br#"{"expires_in":3600}"#), unreachable);
    }

    #[test]
    fn a_public_client_sends_its_id_and_no_secret() {
        let req = refresh_request("r+1", "pdm client", None, false);
        assert_eq!(req.body, "grant_type=refresh_token&refresh_token=r%2B1&client_id=pdm+client");
        assert_eq!(req.basic, None);
    }

    #[test]
    fn post_auth_puts_both_values_in_the_body() {
        let req = refresh_request("r", "id", Some("s3cret"), true);
        assert!(req.body.contains("client_id=id"));
        assert!(req.body.contains("client_secret=s3cret"));
        assert_eq!(req.basic, None);
    }

    #[test]
    fn basic_auth_keeps_the_secret_out_of_the_body_and_encodes_it() {
        let req = refresh_request("r", "id", Some("a b+c"), false);
        assert!(!req.body.contains("client_secret"));
        assert!(!req.body.contains("client_id"));
        assert_eq!(req.basic, Some(("id".to_string(), "a+b%2Bc".to_string())));
        assert!(!format!("{req:?}").contains("a+b"));
    }

    #[test]
    fn extra_parameters_may_not_name_a_protocol_parameter_in_any_case() {
        assert!(check_extra_params(&[("access_type", "offline"), ("prompt", "consent")]).is_ok());
        for name in ["state", "STATE", "Redirect_URI", "code_challenge_method", "scope", "Nonce"] {
            assert_eq!(
                check_extra_params(&[(name, "x")]),
                Err(OidcError::Config("an extra parameter names a protocol parameter")),
                "{name} must be refused"
            );
        }
    }

    #[test]
    fn token_set_keeps_the_tokens_and_hides_them_in_debug() {
        let token: CoreTokenResponse = serde_json::from_value(json!({
            "access_token": "access-value-under-test",
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": "refresh-value-under-test",
        }))
        .expect("token response");
        let set = token_set(&token);
        assert_eq!(set.access_token, "access-value-under-test");
        assert_eq!(set.refresh_token.as_deref(), Some("refresh-value-under-test"));
        assert_eq!(set.expires_in, Some(3600));
        let shown = format!("{set:?}");
        assert!(!shown.contains("access-value-under-test"));
        assert!(!shown.contains("refresh-value-under-test"));
    }

    #[test]
    fn token_set_without_refresh_token_or_expiry() {
        let token: CoreTokenResponse = serde_json::from_value(json!({
            "access_token": "a", "token_type": "Bearer",
        }))
        .expect("token response");
        let set = token_set(&token);
        assert_eq!(set.refresh_token, None);
        assert_eq!(set.expires_in, None);
    }

    #[test]
    fn authorization_url_takes_scopes_and_extra_parameters_once() {
        let metadata: CoreProviderMetadata =
            serde_json::from_value(metadata_json("https://auth.example.test/application/o/pdm/")).expect("metadata");
        let config = settings(ISSUER, false);
        let redirect = RedirectUrl::new(config.redirect_uri.clone()).expect("redirect");
        let client = provider_client!(config, redirect, metadata);
        let verifier = "v".repeat(43);
        let scopes = ["openid", "email", "https://www.googleapis.com/auth/gmail.send"];
        let extra = [("access_type", "offline"), ("prompt", "consent")];
        let url = build_authorize_url!(client, "state-value", NONCE, verifier, &scopes, &extra);
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("prompt=consent"));
        assert!(url.contains("gmail.send"));
        assert!(!url.contains("profile"));
        assert_eq!(url.matches("openid").count(), 1, "openid is sent once: {url}");
    }

    #[test]
    fn default_authorization_url_is_unchanged_by_the_new_macro_arm() {
        let metadata: CoreProviderMetadata =
            serde_json::from_value(metadata_json("https://auth.example.test/application/o/pdm/")).expect("metadata");
        let config = settings(ISSUER, false);
        let redirect = RedirectUrl::new(config.redirect_uri.clone()).expect("redirect");
        let client = provider_client!(config, redirect, metadata);
        let verifier = "v".repeat(43);
        let url = build_authorize_url!(client, "state-value", NONCE, verifier);
        assert!(!url.contains("access_type"));
        assert!(url.contains("scope=openid+email+profile") || url.contains("scope=openid%20email%20profile"));
    }

    fn metadata_json(base: &str) -> Value {
        json!({
            "issuer": ISSUER,
            "authorization_endpoint": format!("{base}authorize"),
            "token_endpoint": format!("{base}token"),
            "userinfo_endpoint": format!("{base}userinfo"),
            "jwks_uri": format!("{base}jwks"),
            "response_types_supported": ["code"],
            "subject_types_supported": ["public"],
            "id_token_signing_alg_values_supported": ["RS256"],
        })
    }
}
