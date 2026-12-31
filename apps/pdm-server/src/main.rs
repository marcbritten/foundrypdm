//! PDM server binary: boots the API and (optionally) the worker in one process.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

use std::sync::Arc;

use clap::Parser;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tracing::{debug, error, info, warn};

/// Foundry PDM server
#[derive(Parser)]
struct Args {
    /// Listen address (default from PDM_LISTEN env, else 0.0.0.0:8080)
    #[arg(long)]
    listen: Option<String>,

    /// PostgreSQL connection string (default from PDM_DATABASE_URL env)
    #[arg(long)]
    database_url: Option<String>,
}

fn resolve_listen(cli: Option<&str>, env_val: Option<&str>) -> String {
    cli.map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| env_val.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("0.0.0.0:8080")
        .to_string()
}

type MainError = Box<dyn std::error::Error + Send + Sync>;

/// Stops the start: `PDM_PUBLIC_URL` is set but not valid. The reason never holds a secret.
fn refuse_public_url(reason: &str) -> ! {
    eprintln!(
        "PDM_PUBLIC_URL is not valid: {reason}. Use the address that browsers use, for example https://pdm.example.com."
    );
    std::process::exit(1);
}

/// Stops the start: company sign-in settings are missing or not valid. The message names the
/// variable and never holds the client secret.
fn refuse_oidc(message: &str) -> ! {
    eprintln!("company sign-in cannot start: {message}");
    std::process::exit(1);
}

/// Stops the start: the leaver sync (SCIM) settings are not valid. The message names the variable
/// and never holds the token.
fn refuse_scim(message: &str) -> ! {
    eprintln!("leaver sync (SCIM) cannot start: {message}");
    std::process::exit(1);
}

#[tokio::main]
async fn main() -> Result<(), MainError> {
    let args = Args::parse();

    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    // The settings key seals the mail secrets. It is read once here, and the server starts in any
    // state. The log names the state only, never the key or its path.
    let settings_key = pdm_api::secrets::from_env();
    match &settings_key {
        pdm_api::secrets::SettingsKey::Ready(_) => info!("settings key: ready"),
        pdm_api::secrets::SettingsKey::NotSet => info!("settings key: not set"),
        pdm_api::secrets::SettingsKey::Broken(reason) => warn!("settings key: broken ({reason})"),
    }
    // PDM_SETTINGS_KEY_REQUIRED refuses a new mail secret while no key is set. Read once here.
    let settings_key_required = pdm_api::secrets::key_required_from_env();
    if settings_key_required && matches!(settings_key, pdm_api::secrets::SettingsKey::NotSet) {
        warn!("PDM_SETTINGS_KEY_REQUIRED is on and no settings key is set, so new mail secrets will be refused until a key is set");
    }
    // PDM_HARD_DELETE_ROLE names the role that may hard-delete a project or an item. A bad value
    // keeps the default, editor, and the start log says so.
    let hard_delete_role = match pdm_api::parse_hard_delete_role(std::env::var("PDM_HARD_DELETE_ROLE").ok().as_deref()) {
        Ok(role) => role,
        Err(value) => {
            warn!("PDM_HARD_DELETE_ROLE is not editor or admin ({value}), so hard deletes use editor");
            "editor"
        }
    };
    if let Some(mode) = pdm_api::secrets::loose_key_file_mode() {
        warn!(
            mode = format!("{mode:o}"),
            "settings key file can be read by other users. Set its mode to 0600."
        );
    }

    // The host's public address. It is the base of the company sign-in redirect. An invalid
    // address stops the start.
    // Read and checked only when company sign-in is on. With it off, the server starts as it did
    // before, whatever PDM_PUBLIC_URL holds.
    let sso_on = std::env::var("PDM_OIDC_ISSUER").is_ok_and(|v| !v.trim().is_empty());
    // PDM_PUBLIC_URL is read whenever it is set. Mailbox sign-in needs it even without company sign-in.
    let raw_public_url = match std::env::var("PDM_PUBLIC_URL") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => Some("not valid text".to_owned()),
    };
    let public_url = match pdm_api::public_url::decide_public_url(raw_public_url.as_deref(), sso_on) {
        pdm_api::public_url::PublicUrlDecision::Unset => None,
        pdm_api::public_url::PublicUrlDecision::Use(url) => Some(url),
        pdm_api::public_url::PublicUrlDecision::Refuse(reason) => refuse_public_url(&reason),
        pdm_api::public_url::PublicUrlDecision::Ignore(reason) => {
            warn!("PDM_PUBLIC_URL is not valid ({reason}) and is ignored. Set it to the address that browsers use, for example https://pdm.example.com. Company sign-in and mailbox sign-in need it.");
            None
        }
    };
    // The mail OAuth test switch reads its variables once here. With the switch on, the public
    // address must be a loopback address, or the start stops.
    let mail_oauth = pdm_api::MailOAuthEnv::from_env();
    if mail_oauth.test_switch
        && let Err(message) = pdm_api::test_switch_guard(public_url.as_deref())
    {
        eprintln!("mail sign-in test switch cannot start: {message}");
        std::process::exit(1);
    }

    // Company sign-in (OpenID Connect). A setting that is missing or not valid stops the start.
    // The messages name the variable and never hold the secret. The provider is not contacted here.
    let oidc = match pdm_api::oidc_config::from_env() {
        Err(message) => refuse_oidc(&message),
        Ok(None) => {
            info!("company sign-in: off");
            None
        }
        Ok(Some(config)) => {
            let issuer = config.issuer.clone();
            match pdm_api::oidc_routes::OidcSetup::new(config) {
                Ok(setup) => {
                    info!("company sign-in: on (issuer {issuer})");
                    Some(Arc::new(setup))
                }
                Err(err) => refuse_oidc(&err.to_string()),
            }
        }
    };

    // Leaver sync (SCIM). Off unless PDM_SCIM_TOKEN_FILE is set. A setting that is not valid stops the
    // start. Missing company sign-in settings keep it off, and the log says which ones. The messages
    // never hold the token.
    let scim = match pdm_api::scim::from_env() {
        Err(message) => refuse_scim(&message),
        Ok(pdm_api::scim::Setup::Off) => {
            info!("leaver sync (SCIM): off");
            None
        }
        Ok(pdm_api::scim::Setup::Disabled(reason)) => {
            warn!("leaver sync (SCIM): off. {reason}");
            None
        }
        Ok(pdm_api::scim::Setup::On(config)) => {
            info!("leaver sync (SCIM): on");
            Some(Arc::new(config))
        }
    };

    let database_url = args
        .database_url
        .clone()
        .or_else(|| std::env::var("PDM_DATABASE_URL").ok())
        .unwrap_or_else(|| {
            warn!("PDM_DATABASE_URL not set; using localhost default");
            "postgresql://pdm:pdm@localhost:5432/pdm".to_string()
        });

    let database = database_options(&database_url)?;
    let place = database_place(&database);
    let pool = PgPoolOptions::new()
        .max_connections(20)
        .connect_with(database)
        .await
        .map_err(|e| format!("failed to connect to PostgreSQL: {e}"))?;
    info!(database = %place, "connected to database");

    pdm_db::migrate(&pool).await?;
    info!("migrations applied");

    // Tools the image was built without (WITH_DUTCHMAN=0 and friends set
    // PDM_IMAGE_EXCLUDED_TOOLS) start off; a host admin can turn one back on
    // later, and it then downloads at runtime. Applies once per database.
    if let Err(e) = pdm_db::apply_image_tool_exclusions(&pool).await {
        warn!(%e, "could not apply the image's tool exclusions");
    }
    // First-run setup (the browser makes the organization and the first admin, see
    // pdm_api::setup): while the server has no accounts, the portal opens a setup page at /.
    // A guarded server prints its one-time setup code here.
    pdm_api::announce_first_run(&pool).await;

    // Seals the plain mail secrets (key ready) and counts the stored ones. Logs counts only.
    let secrets = pdm_api::settle_mail_secrets(&pool, &settings_key)
        .await
        .map_err(|e| format!("mail secrets check failed: {e}"))?;
    match &settings_key {
        pdm_api::secrets::SettingsKey::Ready(_) => {
            if secrets.sealed_orgs > 0 {
                info!(orgs = secrets.sealed_orgs, "moved the plain mail secrets of organizations to the sealed form");
            }
            if secrets.unopened_values > 0 {
                warn!(
                    "settings key: {} saved mail secrets do not open with this key",
                    secrets.unopened_values
                );
            }
        }
        _ => {
            if secrets.plain_orgs > 0 {
                warn!("mail secrets are stored in plain text, set PDM_SETTINGS_KEY_FILE");
            }
            if secrets.sealed_values > 0 {
                error!(
                    state = settings_key.status_label(),
                    count = secrets.sealed_values,
                    "settings key is not ready, so saved mail secrets cannot be read"
                );
            }
        }
    }

    // Vault folder validation (roadmap issue #81): the host admin points PDM_STORAGE_LOCAL at
    // an existing folder — a local disk, a mounted SMB/NFS share or a cloud-synced directory.
    // Check what it must support (permissions, writes, exclusive locking, atomic replacement)
    // and what a sync client may leave in it, before the store can write a single blob. A
    // report with failures blocks blob writes (uploads and jobs answer with the reason) until
    // a host admin re-checks from System; warnings are logged but do not block. The check runs
    // after the backend resolved the folder — on a fresh install the backend creates it first,
    // and an empty folder it just made validates as the empty folder it is.
    let vault_dir = std::env::var("PDM_STORAGE_LOCAL")
        .ok()
        .map(std::path::PathBuf::from);
    let backend = pdm_storage::Backend::from_env()
        .map_err(|e| format!("storage backend config failed: {e}"))?;
    let store = Arc::new(
        pdm_storage::BlobStore::create(&backend)
            .await
            .map_err(|e| format!("storage init failed: {e}"))?,
    );
    info!(backend = %backend.bucket_name(), "object storage ready");
    let vault_report = match &vault_dir {
        Some(dir) => {
            let report = pdm_storage::vault_check::validate_vault_dir(dir);
            for check in &report.checks {
                match check.status {
                    pdm_storage::vault_check::CheckStatus::Fail => {
                        error!(check = check.name, detail = %check.detail, "vault folder check failed");
                    }
                    pdm_storage::vault_check::CheckStatus::Warn => {
                        warn!(check = check.name, detail = %check.detail, "vault folder check warning");
                    }
                    pdm_storage::vault_check::CheckStatus::Pass => {
                        debug!(check = check.name, "vault folder check passed");
                    }
                }
            }
            Some(report)
        }
        None => None,
    };
    let vault_check = Arc::new(tokio::sync::RwLock::new(vault_report.clone()));
    let vault_check_lock = Arc::new(tokio::sync::Mutex::new(()));
    if let Some(report) = &vault_report
        && !report.ok
    {
        store.block_writes(report.summary());
        error!(
            summary = %report.summary(),
            "the vault folder failed its validation; blob writes are blocked until a host admin re-checks it (System › Infrastructure)"
        );
    }

    // 2 GiB: a native CAD file with its history (Inventor, SolidWorks) easily exceeds the old
    // 256 MB cap; blobs are content-addressed and stored on the vault's disk.
    let max_upload: u64 = std::env::var("PDM_MAX_UPLOAD_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2 * 1024 * 1024 * 1024);
    let lease_hours: i64 = std::env::var("PDM_LOCK_LEASE_HOURS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    // Days a token made by a desktop client's device sign-in lasts. The client signs in again after.
    let device_token_days: i64 = std::env::var("PDM_DEVICE_TOKEN_DAYS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(90)
        .clamp(1, 3650);
    // The release feed holds back releases newer than this many seconds, so a release that
    // commits late can never sort before a cursor a consumer already holds (0 = no hold-back).
    let feed_hold_back_secs: i64 = std::env::var("PDM_FEED_HOLD_BACK_SECS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(30)
        .clamp(0, 3600);
    let sessions = pdm_api::SessionLimits::from_env();
    info!(
        idle_minutes = sessions.idle_minutes,
        lifetime_minutes = sessions.lifetime_minutes,
        "web sign-in limits (0 = off; API tokens never expire)"
    );

    // The key that signs the SolidCraft web editor's short-lived design links: random, made
    // once and kept in the database (shared by every API process on it), so nothing to set.
    let design_link_key = pdm_db::server_secret(&pool, "design_link", 32).await?;
    let design_links = pdm_api::DesignLinks::new(&design_link_key)?;

    let release_messages = pdm_erp::Settings::from_env();
    info!(
        poll_secs = release_messages.poll_secs,
        retry_secs = release_messages.retry_secs,
        max_attempts = release_messages.max_attempts,
        allow_http = release_messages.allow_http,
        "release messages: settings"
    );
    let state = pdm_api::AppState {
        pool: pool.clone(),
        store: store.clone(),
        max_upload,
        lease_hours,
        device_token_days,
        started_at: std::time::Instant::now(),
        update: std::sync::Arc::new(tokio::sync::RwLock::new(pdm_update::UpdateState {
            repo_override: pdm_db::host_pdm_update_repo(&pool).await?,
            ..Default::default()
        })),
        design_links,
        sessions,
        auth: std::sync::Arc::new(pdm_api::AuthPolicy::from_env()),
        events: pdm_api::EventHub::default(),
        settings_key,
        settings_key_required,
        hard_delete_role,
        public_url,
        oidc,
        scim,
        mail_oauth,
        mail_oauth_providers: std::sync::Arc::new(pdm_api::MailOAuthProviders::default()),
        feed_hold_back_secs,
        vault_check,
        vault_check_lock,
        release_messages,
    };
    // Live updates: pass audit hints (also from a separate worker process) to open streams.
    pdm_api::spawn_event_listener(pool.clone(), state.events.clone());
    // Release messages: the worker sends the signed release messages to the endpoints (issue #156 part 2).
    {
        let key = state.settings_key.clone();
        let opener: pdm_erp::SecretOpener = std::sync::Arc::new(move |org, stored: &str| {
            pdm_api::release_messages::open_endpoint_secret(&key, org, stored)
        });
        match pdm_erp::Worker::new(pool.clone(), release_messages, opener) {
            Ok(worker) => {
                tokio::spawn(worker.run_forever());
                info!("release messages: worker started");
            }
            Err(e) => warn!(error = %e, "release messages: the worker did not start"),
        }
    }
    let app = pdm_api::build_router(state.clone());

    // Background release check: at most once every 24 h (marker file next to
    // the local data dir when storage is local), silent on failure, opt out
    // with PDM_UPDATE_CHECK=0. Needs PDM_UPDATE_TOKEN for the private repo.
    if !pdm_update::check_disabled() {
        let update = state.update.clone();
        let marker = std::env::var("PDM_STORAGE_LOCAL")
            .ok()
            .map(|d| std::path::Path::new(&d).join(".pdm-update-check"));
        let build = pdm_api::version_info();
        let current = build["build"]
            .as_str()
            .map(str::to_string)
            .or_else(|| build["version"].as_str().map(str::to_string))
            .unwrap_or_default();
        tokio::spawn(async move {
            pdm_update::boot_check(update, marker.as_deref(), &current).await;
        });
    }
    // The runtime auto-update loops. The env vars (PDM_CLI_UPDATE,
    // PDM_WEB_UPDATE, PDM_DUTCHMAN_UPDATE, PDM_CRAFT_UPDATE) stay the
    // deployment-level override, read once at boot: where one forces the
    // update off, the loop never starts. The System panel's per-tool settings
    // (host_settings: the Install switch, the repo and the version) are read
    // on every iteration, so a change applies without a restart; a tool the
    // settings turn off idles (no check, no download) until it is turned back
    // on. PDM_DUTCHMAN_REPO and PDM_DUTCHMAN_CHANNEL override the saved
    // repo and channel for this deployment.
    if !pdm_update::cad_cli_update_disabled() {
        let dest = std::env::var("PDM_SOLVECRAFT_CLI")
            .unwrap_or_else(|_| pdm_update::CAD_CLI_DEFAULT_PATH.to_string());
        let dest = std::path::PathBuf::from(dest);
        let pool = pool.clone();
        tokio::spawn(async move {
            loop {
                let setting =
                    pdm_db::host_tool_setting(&pool, pdm_db::ToolKey::CadCli).await.unwrap_or(
                        pdm_db::ToolSetting::for_tool(pdm_db::ToolKey::CadCli),
                    );
                if pdm_update::tool_loop(false, setting.enabled) == pdm_update::ToolLoop::Run {
                    let repo =
                        pdm_update::repo_in_effect(None, &setting.repo, pdm_db::ToolKey::CadCli.default_repo());
                    let version =
                        pdm_update::version_in_effect(None, &setting.version);
                    pdm_update::boot_cad_cli_update_for(&dest, &repo, &version).await;
                }
                tokio::time::sleep(pdm_update::cad_cli_interval()).await;
            }
        });
    }
    // Keep Dutchman (native CAD → SolidCraft with a feature tree) on the
    // release the server's settings name: check at boot, then on an interval
    // (PDM_DUTCHMAN_UPDATE=0 opts out; PDM_DUTCHMAN_CLI names the binary,
    // default /usr/local/bin/dutchman; PDM_DUTCHMAN_REPO and
    // PDM_DUTCHMAN_CHANNEL override the saved repo and channel for this
    // host). Conversion and Onshape-import jobs also pull the referenced
    // release on demand.
    if !pdm_update::dutchman_update_disabled() {
        let dest = std::path::PathBuf::from(pdm_update::dutchman_cli_path());
        let pool = pool.clone();
        let env_repo = std::env::var(pdm_update::DUTCHMAN_REPO_ENV).ok();
        let env_channel = std::env::var(pdm_update::DUTCHMAN_CHANNEL_ENV).ok();
        tokio::spawn(async move {
            loop {
                let setting =
                    pdm_db::host_tool_setting(&pool, pdm_db::ToolKey::Dutchman).await.unwrap_or(
                        pdm_db::ToolSetting::for_tool(pdm_db::ToolKey::Dutchman),
                    );
                if pdm_update::tool_loop(false, setting.enabled) == pdm_update::ToolLoop::Run {
                    let repo = pdm_update::repo_in_effect(
                        env_repo.as_deref(),
                        &setting.repo,
                        pdm_update::DUTCHMAN_GITHUB,
                    );
                    let channel =
                        pdm_update::version_in_effect(env_channel.as_deref(), &setting.version);
                    pdm_update::boot_dutchman_update_for(&dest, &repo, &channel).await;
                }
                tokio::time::sleep(pdm_update::dutchman_interval()).await;
            }
        });
    }
    // Keep the bundled SolidCraft web build ("Edit in SolidCraft web") on the
    // release its settings name, the way the CLI is kept current. Only where
    // the portal actually ships it (the image's PDM_PORTAL_DIR);
    // PDM_WEB_UPDATE=0 opts out.
    if !pdm_update::sc_web_update_disabled()
        && let Some(dest) = pdm_update::solidcraft_web_dir()
    {
        let pool = pool.clone();
        tokio::spawn(async move {
            loop {
                let setting = pdm_db::host_tool_setting(&pool, pdm_db::ToolKey::SolidcraftWeb)
                    .await
                    .unwrap_or(pdm_db::ToolSetting::for_tool(
                        pdm_db::ToolKey::SolidcraftWeb,
                    ));
                if pdm_update::tool_loop(false, setting.enabled) == pdm_update::ToolLoop::Run {
                    let repo = pdm_update::repo_in_effect(
                        None,
                        &setting.repo,
                        pdm_db::ToolKey::SolidcraftWeb.default_repo(),
                    );
                    let version = pdm_update::version_in_effect(None, &setting.version);
                    pdm_update::boot_solidcraft_web_update_for(&dest, &repo, &version).await;
                }
                tokio::time::sleep(pdm_update::sc_web_interval()).await;
            }
        });
    }
    // Keep the bundled ArtCraft editors (PdfCraft / CadCraft) on the releases
    // their settings name, the way the SolidCraft web build is kept current.
    // Each editor has its own record (repo and version); the loop covers both.
    // Only where the portal actually ships them (the image's PDM_PORTAL_DIR);
    // PDM_CRAFT_UPDATE=0 opts out.
    if !pdm_update::craft_update_disabled()
        && let Some(dirs) = pdm_update::craft_editor_dirs()
    {
        let pool = pool.clone();
        tokio::spawn(async move {
            loop {
                for (app, dir) in &dirs {
                    let Some(tool) = pdm_db::ToolKey::parse(app) else {
                        continue;
                    };
                    let setting = pdm_db::host_tool_setting(&pool, tool)
                        .await
                        .unwrap_or(pdm_db::ToolSetting::for_tool(tool));
                    if pdm_update::tool_loop(false, setting.enabled)
                        != pdm_update::ToolLoop::Run
                    {
                        continue;
                    }
                    let repo = pdm_update::repo_in_effect(
                        None,
                        &setting.repo,
                        tool.default_repo(),
                    );
                    let version = pdm_update::version_in_effect(None, &setting.version);
                    pdm_update::boot_craft_update_for(app, dir, &repo, &version).await;
                }
                tokio::time::sleep(pdm_update::craft_interval()).await;
            }
        });
    }

    // Optional in-process worker (disable with PDM_WORKER=0 to run a dedicated
    // worker container instead).
    let worker_enabled: bool = std::env::var("PDM_WORKER")
        .map(|v| v != "0")
        .unwrap_or(true);
    if worker_enabled {
        let worker = pdm_worker::Worker::new(
            pool.clone(),
            store.clone(),
            pdm_worker::WorkerConfig::from_env(),
        );
        tokio::spawn(async move {
            worker.run_forever().await;
        });
        info!("worker started in-process");
    }

    let build = pdm_api::version_info();
    info!(
        version = build["version"].as_str().unwrap_or("?"),
        commit = build["commit"].as_str().unwrap_or("unknown"),
        built_at = build["built_at"].as_str().unwrap_or("unknown"),
        "PDM server build"
    );
    let listen = resolve_listen(
        args.listen.as_deref(),
        std::env::var("PDM_LISTEN").ok().as_deref(),
    );
    let listener = tokio::net::TcpListener::bind(&listen)
        .await
        .map_err(|e| format!("bind {listen} failed: {e}"))?;
    info!(listen = %listen, "PDM server listening");
    axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .await
        .map_err(|e| format!("server error: {e}"))?;
    Ok(())
}

/// The connection options from the database address. The address holds the password, so no error
/// text shows the address, and two mistakes that move the password to another place are refused:
/// - an address with no `://`: the parser takes all of it as the name of a database;
/// - a password with a `/`, `?` or `#` that is not encoded: the parser ends the host part there, and
///   the rest of the password becomes a database name or a parameter. An `@` after that point shows it.
fn database_options(address: &str) -> Result<PgConnectOptions, String> {
    let address = address.trim();
    let Some((_, rest)) = address.split_once("://") else {
        return Err(
            "the database address must have the form postgresql://user:password@host:port/name"
                .into(),
        );
    };
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if rest[host_end..].contains('@') {
        return Err(
            "the database address has an @ after the host. Write the special characters of the \
             password in their encoded form, for example %2F for /, %3F for ? and %23 for #"
                .into(),
        );
    }
    address
        .parse()
        .map_err(|e| format!("the database address is not valid: {e}"))
}

/// Where the database is, for the log: `host:port/name`, or `socket folder/name`. It reads the parsed
/// options and never the address itself, because the address holds the password.
fn database_place(database: &PgConnectOptions) -> String {
    let server = match database.get_socket() {
        Some(folder) => folder.display().to_string(),
        None => format!("{}:{}", database.get_host(), database.get_port()),
    };
    match database.get_database() {
        Some(name) => format!("{server}/{name}"),
        None => server,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn the_logged_database_place_has_no_password() {
        // Each row is the address after "postgresql://pdm", and the place that the log shows.
        for (rest, want) in [
            // A random password, "pdm" itself, one that ends in it, one with an "@", one with
            // encoded special characters, and one in the query.
            (":9f3c0a7be1@db.example:5433/plm", "db.example:5433/plm"),
            (":pdm@db.example:5432/plm", "db.example:5432/plm"),
            (":secretpdm@db.example:5432/plm", "db.example:5432/plm"),
            (":sec@ret@db.example:5432/plm", "db.example:5432/plm"),
            (":s%2Fe%40c%3Fret@db.example:5432/plm", "db.example:5432/plm"),
            ("@db.example:5432/plm?password=secret", "db.example:5432/plm"),
            // A socket folder.
            (":secret@%2Fvar%2Frun%2Fpg/plm", "/var/run/pg/plm"),
        ] {
            let address = format!(" postgresql://pdm{rest}\n");
            let database = database_options(&address).expect(&address);
            assert_eq!(database_place(&database), want, "{address}");
        }
    }

    #[test]
    fn a_wrong_database_address_is_refused_without_its_password() {
        for address in [
            // Not a URL.
            "pdm:secret@db.example/plm",
            // Special characters in the password that are not encoded.
            "postgresql://pdm:12/secret@db.example/plm",
            "postgresql://pdm:12?secret@db.example/plm",
            "postgresql://pdm:12#secret@db.example/plm",
            // A wrong port.
            "postgresql://pdm:secret@db.example:port/plm",
        ] {
            let error = database_options(address).expect_err(address);
            for text in ["secret", "12", "db.example"] {
                assert!(!error.contains(text), "{address}: {error}");
            }
        }
    }

    #[test]
    fn resolve_listen_prefers_cli_then_env_then_default() {
        assert_eq!(
            resolve_listen(Some("127.0.0.1:9000"), Some("0.0.0.0:8081")),
            "127.0.0.1:9000"
        );
        assert_eq!(resolve_listen(None, Some(" 127.0.0.1:8081 ")), "127.0.0.1:8081");
        assert_eq!(resolve_listen(Some("  "), Some("127.0.0.1:8082")), "127.0.0.1:8082");
        assert_eq!(resolve_listen(None, Some("")), "0.0.0.0:8080");
        assert_eq!(resolve_listen(None, None), "0.0.0.0:8080");
    }
}
