use std::sync::Arc;
use std::time::Instant;

use pdm_storage::BlobStore;
use pdm_update::UpdateState;
use sqlx::PgPool;

use crate::design_link::DesignLinks;
use crate::events::EventHub;
use crate::session::SessionLimits;

/// Shared application state, cloned into each handler.
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub store: Arc<BlobStore>,
    /// Maximum request body size in bytes (uploads).
    pub max_upload: u64,
    /// Lock lease length in hours.
    pub lease_hours: i64,
    /// Days a token made by device sign-in lasts (`PDM_DEVICE_TOKEN_DAYS`, 1 to 3650).
    pub device_token_days: i64,
    /// When this process started, for uptime reporting.
    pub started_at: Instant,
    /// Latest-release check (refreshed at most once a day by the boot task).
    pub update: Arc<tokio::sync::RwLock<UpdateState>>,
    /// Signs and checks the short-lived `/public/design/...` links.
    pub design_links: DesignLinks,
    /// How long a web sign-in lasts.
    pub sessions: SessionLimits,
    /// The sign-in throttle rules (see `security`).
    pub auth: Arc<crate::security::AuthPolicy>,
    /// Passes live change hints to `GET /events/stream` (see `events::spawn_listener`).
    pub events: EventHub,
    /// The settings key that seals the mail secrets, read once at start (see `secrets`).
    pub settings_key: crate::secrets::SettingsKey,
    /// Whether a new mail secret needs a ready settings key, from `PDM_SETTINGS_KEY_REQUIRED`
    /// (see `secrets::key_required_from_env`). Read once at start.
    pub settings_key_required: bool,
    /// The role that may hard-delete a project or an item: `editor` or `admin` (see
    /// `roles::parse_hard_delete_role`). Read once at start.
    pub hard_delete_role: &'static str,
    /// The host's public address from `PDM_PUBLIC_URL`, checked at start (see `public_url`).
    pub public_url: Option<String>,
    /// Company sign-in (OpenID Connect): the settings and the provider, when `PDM_OIDC_ISSUER` is
    /// set (see `oidc_routes`).
    pub oidc: Option<Arc<crate::oidc_routes::OidcSetup>>,
    /// Leaver sync (SCIM): the settings, when `PDM_SCIM_TOKEN_FILE`, `PDM_OIDC_ORG` and
    /// `PDM_OIDC_ISSUER` are set (see `scim`).
    pub scim: Option<Arc<crate::scim::ScimConfig>>,
    /// The mail OAuth test switch and its overrides, read once at start (see `mail_oauth`).
    pub mail_oauth: crate::mail_oauth::MailOAuthEnv,
    /// The provider handles of the mailbox connections, one per org (see `mail_oauth_routes`).
    pub mail_oauth_providers: Arc<crate::mail_oauth_routes::MailOAuthProviders>,
    /// The release feed holds back releases newer than this many seconds
    /// (`PDM_FEED_HOLD_BACK_SECS`, 0 to 3600, default 30), so a release that commits late can
    /// never sort before a cursor a consumer already holds (see `releases` and
    /// `pdm_db::list_release_feed`). Read once at start.
    pub feed_hold_back_secs: i64,
    /// The latest validation of the admin-provided vault folder (`PDM_STORAGE_LOCAL`), run at
    /// start and re-run by host admins (`POST /host/vault-check`). `None` when storage is
    /// S3/MinIO. A report with `ok == false` also blocks blob writes in `store`.
    pub vault_check: Arc<tokio::sync::RwLock<Option<pdm_storage::vault_check::VaultReport>>>,
    /// Serializes vault-folder re-checks (`POST /host/vault-check`) so two concurrent checks
    /// cannot interleave their probes and reports. Held across a check and its timeout;
    /// `GET /system-info` never waits on it.
    pub vault_check_lock: Arc<tokio::sync::Mutex<()>>,
    /// The release message settings (`PDM_RELEASE_MESSAGES_*`), read once at start. The routes use
    /// `allow_http` to check an endpoint URL (see `release_messages`).
    pub release_messages: pdm_erp::Settings,
}
