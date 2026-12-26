//! PDM CLI: operational commands for the PDM platform.
//!
//!   pdm-cli migrate
//!   pdm-cli create-org --name "Acme"
//!   pdm-cli create-user --org acme --email a@acme.com --role editor [--password s3kr3t]
//!   pdm-cli set-password --org acme --email a@acme.com --password s3kr3t
//!   pdm-cli set-sign-in --org acme --email a@acme.com --method password|sso
//!   pdm-cli create-token --org acme --user a@acme.com
//!   pdm-cli make-release-boms [--org acme] [--dry-run]
//!   pdm-cli host-admin grant --email a@acme.com [--org acme]   (also: revoke, list)
//!   pdm-cli vault-check [FOLDER] [--json]   (validate an admin-provided vault folder)
//!   pdm-cli update check [--json]
//!   pdm-cli update apply [--yes]
//!   pdm-cli vault scan <vault-dir> [--json]
//!   pdm-cli vault export --to <dir> --org <name> [--dry-run]
//!   pdm-cli vault verify --vault <dir> --org <name>
//!   pdm-cli vault reindex --vault <dir> --org <name> [--json]
//!
//! All commands read the connection string from --database-url or PDM_DATABASE_URL.
//! `update` talks to the Gitea instead (PDM_UPDATE_TOKEN; see the module docs
//! in `update.rs` for its exit codes). `vault scan` reads a directory only; the other vault
//! commands need the database (and `vault export` the blob store, see `vault.rs`).
//! `vault-check` works on a folder alone, with no database.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

mod update;
mod vault;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use sqlx::postgres::PgPoolOptions;
use tracing::{info, warn};

#[derive(Parser)]
#[command(name = "pdm-cli", about = "Foundry PDM operational CLI")]
struct Cli {
    /// PostgreSQL connection string (default from PDM_DATABASE_URL)
    #[arg(long, global = true)]
    database_url: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run database migrations.
    Migrate,
    /// Create an organization.
    CreateOrg {
        #[arg(long)]
        name: String,
    },
    /// Create a user in an organization. The first admin created on a server with no host
    /// admin yet also becomes host admin.
    CreateUser {
        #[arg(long)]
        org: String,
        #[arg(long)]
        email: String,
        #[arg(long, default_value = "")]
        display_name: String,
        /// 'viewer' | 'operator' | 'editor' | 'admin'
        #[arg(long, default_value = "editor")]
        role: String,
        /// Initial password (Argon2id-hashed before storage)
        #[arg(long)]
        password: Option<String>,
    },
    /// Set (or reset) a user's password.
    SetPassword {
        #[arg(long)]
        org: String,
        #[arg(long)]
        email: String,
        #[arg(long)]
        password: String,
    },
    /// Set how a user signs in: a password or the company sign-in. This is the only way to move
    /// a user back to a password.
    SetSignIn {
        #[arg(long)]
        org: String,
        #[arg(long)]
        email: String,
        /// 'password' or 'sso'
        #[arg(long, value_parser = ["password", "sso"])]
        method: String,
    },
    /// Create an API token for a user.
    CreateToken {
        #[arg(long)]
        org: String,
        #[arg(long)]
        user: String,
        #[arg(long, default_value = "cli-token")]
        name: String,
    },
    /// Grant, revoke or list host admins (recovery: works without signing in).
    HostAdmin {
        #[command(subcommand)]
        cmd: HostAdminCmd,
    },
    /// Check for / apply the newest PDM release from Gitea.
    Update {
        #[command(subcommand)]
        cmd: update::UpdateCmd,
    },
    /// The folder-tree vault commands (see docs/vault-folder-tree.md).
    Vault {
        #[command(subcommand)]
        cmd: vault::VaultCmd,
    },
    /// Validate a vault folder before the server uses it: permissions, writes, interprocess
    /// locking, atomic replacement and cloud-sync compatibility. Exits non-zero when a check
    /// fails. The folder defaults to PDM_STORAGE_LOCAL.
    VaultCheck {
        /// The folder to check (default: PDM_STORAGE_LOCAL)
        path: Option<String>,
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Make the BOM of each release that was made before the BOM table. Each line shows the
    /// child's release as of the release time. Prints one line for each release.
    MakeReleaseBoms {
        /// Organization name (default: all organizations)
        #[arg(long)]
        org: Option<String>,
        /// List the releases and their line counts, and write nothing
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum HostAdminCmd {
    /// Make an active admin a host admin.
    Grant {
        #[arg(long)]
        email: String,
        /// Organization name; needed only when the email is used in more than one.
        #[arg(long)]
        org: Option<String>,
    },
    /// Take host admin away (refused for the last one).
    Revoke {
        #[arg(long)]
        email: String,
        /// Organization name; needed only when the email is used in more than one.
        #[arg(long)]
        org: Option<String>,
    },
    /// List the host admins.
    List,
}

/// The one user with this email (in `org` when given).
async fn find_user(
    pool: &sqlx::PgPool,
    email: &str,
    org: Option<&str>,
) -> Result<pdm_core::User, pdm_core::PdmError> {
    if let Some(org) = org {
        let org_row = pdm_db::get_org_by_name(pool, org)
            .await?
            .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{org}'")))?;
        return pdm_db::get_user_by_email(pool, org_row.id, email)
            .await?
            .ok_or_else(|| pdm_core::PdmError::NotFound(format!("user '{email}' in '{org}'")));
    }
    let mut users = pdm_db::get_users_by_email(pool, email).await?;
    match users.len() {
        0 => Err(pdm_core::PdmError::NotFound(format!("user '{email}'"))),
        1 => Ok(users.remove(0)),
        n => Err(pdm_core::PdmError::Validation(format!(
            "{n} organizations have a user '{email}': add --org"
        ))),
    }
}

fn database_url(cli: &Cli) -> String {
    cli.database_url
        .clone()
        .or_else(|| std::env::var("PDM_DATABASE_URL").ok())
        .unwrap_or_else(|| {
            warn!("no --database-url or PDM_DATABASE_URL; using default localhost URL");
            "postgresql://pdm:pdm@localhost:5432/pdm".to_string()
        })
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    match &cli.command {
        Command::Update { cmd } => {
            let db_url = cli
                .database_url
                .clone()
                .or_else(|| std::env::var("PDM_DATABASE_URL").ok());
            match cmd {
                update::UpdateCmd::Check { json } => {
                    return update::check(*json, db_url.as_deref()).await;
                }
                update::UpdateCmd::Apply { yes } => return update::apply(*yes).await,
            }
        }
        Command::Vault { cmd } => {
            // `vault scan` reads a directory only; the rest need the database, and `export`
            // also the blob store (PDM_STORAGE_LOCAL / the S3 settings, like the server).
            if let vault::VaultCmd::Scan { .. } = cmd {
                return vault::run_scan(cmd.clone()).await;
            }
            let url = database_url(&cli);
            let pool = match PgPoolOptions::new().max_connections(5).connect(&url).await {
                Ok(pool) => pool,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            return vault::run_db(cmd.clone(), &pool).await;
        }
        Command::VaultCheck { path, json } => {
            let dir = path
                .clone()
                .or_else(|| std::env::var("PDM_STORAGE_LOCAL").ok());
            let Some(dir) = dir else {
                eprintln!("error: no folder given and PDM_STORAGE_LOCAL is not set");
                return ExitCode::FAILURE;
            };
            let report = pdm_storage::vault_check::validate_vault_dir(std::path::Path::new(&dir));
            if *json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(e) => {
                        eprintln!("error: cannot serialise the report: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                print_vault_report(&report);
            }
            if report.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        _ => {
            let url = database_url(&cli);
            let pool = match PgPoolOptions::new().max_connections(5).connect(&url).await {
                Ok(pool) => pool,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            };
            match run_db_command(&cli.command, &pool).await {
                Ok(()) => return ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("error: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }
}

/// The password settings from the environment, the same as the server reads them. A setting that
/// is not usable is logged and the default is used.
fn password_settings() -> pdm_core::PasswordSettings {
    let (settings, warning) = pdm_core::PasswordSettings::from_env();
    if let Some(warning) = warning {
        warn!("{warning}");
    }
    settings
}

/// The human-readable vault-check report: one line per check, then the summary.
fn print_vault_report(report: &pdm_storage::vault_check::VaultReport) {
    use pdm_storage::vault_check::CheckStatus;
    let mark = |status: CheckStatus| match status {
        CheckStatus::Pass => "ok  ",
        CheckStatus::Warn => "WARN",
        CheckStatus::Fail => "FAIL",
    };
    println!("vault folder: {}", report.path);
    for check in &report.checks {
        println!(
            "  [{}] {:<15} {}",
            mark(check.status),
            check.name,
            check.detail
        );
    }
    println!("{}", report.summary());
}

async fn run_db_command(command: &Command, pool: &sqlx::PgPool) -> Result<(), pdm_core::PdmError> {
    match command {
        Command::Migrate => {
            pdm_db::migrate(pool).await?;
        }

        Command::CreateOrg { name } => {
            let o = pdm_db::create_org(pool, name).await?;
            info!(org_id = %o.id, name = %o.name, "organization created");
            println!("org_id: {}", o.id);
        }

        Command::CreateUser {
            org,
            email,
            display_name,
            role,
            password,
        } => {
            let org_row = pdm_db::get_org_by_name(pool, org)
                .await?
                .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{org}'")))?;
            if password
                .as_deref()
                .is_some_and(|pw| pw.chars().nth(pdm_db::MAX_PASSWORD_CHARS).is_some())
            {
                return Err(pdm_core::PdmError::BadRequest(
                    "a password has at most 1024 characters".into(),
                ));
            }
            let hash = match password {
                Some(pw) => {
                    let settings = password_settings();
                    if let Some(problem) = pdm_core::password_problem(pw, &settings.rules, email) {
                        return Err(pdm_core::PdmError::Validation(problem));
                    }
                    Some(pdm_db::hash_password(pw)?)
                }
                None => None,
            };
            let u =
                pdm_db::create_user(pool, org_row.id, email, display_name, role, hash.as_deref())
                    .await?;
            info!(user_id = %u.id, email = %u.email, role = %role, "user created");
            println!("user_id: {}", u.id);
            if password.is_some() {
                println!("password: set (not shown)");
            }
            if role == "admin" && pdm_db::bootstrap_host_admin(pool, u.id).await? {
                println!("host admin: yes (the server had none)");
            }
        }

        Command::HostAdmin { cmd } => match cmd {
            HostAdminCmd::Grant { email, org } | HostAdminCmd::Revoke { email, org } => {
                let grant = matches!(cmd, HostAdminCmd::Grant { .. });
                let user = find_user(pool, email, org.as_deref()).await?;
                // The host shell is unguarded by the company sign-in rule, as before (break-glass).
                let (user, changed) = pdm_db::set_host_admin(pool, user.id, grant, false).await?;
                if changed {
                    let action = if grant {
                        "user.host_admin_granted"
                    } else {
                        "user.host_admin_revoked"
                    };
                    pdm_db::record_audit(
                        pool,
                        user.org_id,
                        None,
                        "pdm-cli",
                        action,
                        "user",
                        Some(user.id),
                        Some(serde_json::json!({ "email": user.email })),
                    )
                    .await?;
                }
                let state = if user.is_host_admin { "is" } else { "is not" };
                let note = if changed { "" } else { " (unchanged)" };
                println!("{} {state} a host admin{note}", user.email);
            }
            HostAdminCmd::List => {
                for (u, org) in pdm_db::list_host_admins(pool).await? {
                    let off = if u.active { "" } else { " (disabled)" };
                    println!("{}\t{org}{off}", u.email);
                }
            }
        },

        Command::VaultCheck { .. } => {
            // Handled in `main` before the database is opened; never reaches here.
            return Err(pdm_core::PdmError::Internal(
                "vault-check does not use the database".into(),
            ));
        }

        Command::SetPassword {
            org,
            email,
            password,
        } => {
            let org_row = pdm_db::get_org_by_name(pool, org)
                .await?
                .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{org}'")))?;
            let user_row = pdm_db::get_user_by_email(pool, org_row.id, email)
                .await?
                .ok_or_else(|| pdm_core::PdmError::NotFound(format!("user '{email}'")))?;
            if password.chars().nth(pdm_db::MAX_PASSWORD_CHARS).is_some() {
                return Err(pdm_core::PdmError::BadRequest(
                    "a password has at most 1024 characters".into(),
                ));
            }
            let settings = password_settings();
            if let Some(problem) = pdm_core::password_problem(password, &settings.rules, &user_row.email) {
                return Err(pdm_core::PdmError::Validation(problem));
            }
            let hash = pdm_db::hash_password(password)?;
            // The database writes nothing for an account on the company sign-in.
            if !pdm_db::set_user_password(pool, user_row.id, &hash).await? {
                return Err(pdm_core::PdmError::conflict_because(
                    "sso_account",
                    "This account uses the company sign-in. Move it back with pdm-cli set-sign-in --method password first.",
                ));
            }
            // A new password voids the links sent before it.
            pdm_db::void_password_links(pool, user_row.id).await?;
            // The new password ends a sign-in wait or hold, the way the portal's set-password does.
            let cleared =
                pdm_db::clear_sign_in_failures_for_user(pool, org_row.id, &user_row.email).await?;
            // The new password ends the user's portal sessions when the setting is on. API and
            // device tokens stay.
            let web_ended = if settings.ends_sessions {
                Some(pdm_db::delete_web_sessions(pool, user_row.id, None).await?)
            } else {
                None
            };
            info!(email = %email, "password updated");
            println!("password set for {email}");
            if cleared {
                println!("sign-in unlocked for {email} (failed sign-ins and any hold cleared)");
            }
            if let Some(n) = web_ended {
                println!("portal sign-ins ended for {email}: {n}");
            }
        }

        Command::SetSignIn { org, email, method } => {
            let org_row = pdm_db::get_org_by_name(pool, org)
                .await?
                .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{org}'")))?;
            let user_row = pdm_db::get_user_by_email(pool, org_row.id, email)
                .await?
                .ok_or_else(|| pdm_core::PdmError::NotFound(format!("user '{email}'")))?;
            let kind = pdm_db::user_kind(pool, user_row.id).await?.unwrap_or_default();
            if method == "sso" && kind != "staff" {
                return Err(pdm_core::PdmError::Validation(format!(
                    "'{email}' is an outside account: outside accounts use a password"
                )));
            }
            let current = pdm_db::get_user_sign_in(pool, user_row.id).await?.unwrap_or_default();
            if current == "password" && method == "password" {
                println!("{email} already signs in with password");
                return Ok(());
            }
            // The CLI reads the same environment as the server (run it where the server runs).
            let sso_on = std::env::var("PDM_OIDC_ISSUER").is_ok_and(|v| !v.trim().is_empty());
            // The same refusal as the server's move (see `set_sign_in_handler`).
            if method == "sso" && !sso_on {
                return Err(pdm_core::PdmError::Conflict("Company sign-in is off on this server.".into()));
            }
            // To the company sign-in: the same transaction as the portal. Back to a password: only the
            // sign-in changes. A move to sso also runs for an account already on sso, to clean a stale
            // hash, open links and web tokens. Nothing changed means nothing to audit.
            let sessions_ended = if method == "sso" {
                // The same guard as the portal: it refuses a move that leaves no admin who can sign in
                // with a password. The CLI has no signed-in admin, so the self-move rule does not apply.
                let cleared = pdm_db::move_user_to_sso_guarded(pool, user_row.id).await?;
                if current == "sso" && !cleared.changed {
                    println!("{email} already signs in with sso");
                    return Ok(());
                }
                Some(cleared.sessions_ended)
            } else {
                pdm_db::set_user_sign_in(pool, user_row.id, method).await?;
                None
            };
            if method == "password" {
                println!("Existing web sessions of this user stay signed in until they expire or sign out.");
                if user_row.password_hash.as_deref().unwrap_or("").is_empty() {
                    println!("Set a password with pdm-cli set-password, or send a reset link from the portal.");
                }
            }
            pdm_db::record_audit(
                pool,
                user_row.org_id,
                None,
                "pdm-cli",
                "user.sign_in_method",
                "user",
                Some(user_row.id),
                Some(serde_json::json!({ "from": current, "to": method, "sessions_ended": sessions_ended })),
            )
            .await?;
            info!(email = %email, method = %method, "sign-in method set");
            println!("{email} signs in with {method}");
        }

        Command::CreateToken { org, user, name } => {
            let org_row = pdm_db::get_org_by_name(pool, org)
                .await?
                .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{org}'")))?;
            let user_row = pdm_db::get_user_by_email(pool, org_row.id, user)
                .await?
                .ok_or_else(|| pdm_core::PdmError::NotFound(format!("user '{user}'")))?;

            let token_value = format!("pdm_{}", uuid::Uuid::new_v4());
            let hash = {
                use sha2::{Digest, Sha256};
                let mut h = Sha256::new();
                h.update(token_value.as_bytes());
                hex::encode(h.finalize())
            };

            let _tok = pdm_db::create_token(
                pool,
                org_row.id,
                Some(user_row.id),
                name,
                &hash,
                "full",
                None,
            )
            .await?;
            info!(email = %user, "token created");
            println!("token: {token_value}");
        }

        Command::MakeReleaseBoms { org, dry_run } => {
            let org_id = match org {
                Some(name) => Some(
                    pdm_db::get_org_by_name(pool, name)
                        .await?
                        .ok_or_else(|| pdm_core::PdmError::NotFound(format!("org '{name}'")))?
                        .id,
                ),
                None => None,
            };
            let made = pdm_db::make_missing_release_boms(pool, org_id, *dry_run).await?;
            for release in &made {
                println!(
                    "{} {}: {} lines",
                    release.part_number, release.label, release.lines
                );
            }
            println!("releases: {}", made.len());
            println!("The part numbers and descriptions in these lines are today's values.");
        }

        &Command::Update { .. } => {
            // Handled in main before the DB pool opens.
        }

        &Command::Vault { .. } => {
            // Handled in main: `vault scan` without a pool, the rest with one.
        }
    }

    Ok(())
}
