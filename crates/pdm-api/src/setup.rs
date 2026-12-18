//! First-run setup: the browser makes the organization and the first admin on a server that
//! has no accounts yet, with no command line (card:64).
//!
//! - `GET /setup/status` tells the portal whether the setup page is open: while the server has
//!   no accounts at all it is, and once an account exists the setup locks itself and the page
//!   is never offered again.
//! - `POST /setup` makes the organization, the first admin (an `admin` who is also the server's
//!   first host admin) and an optional first project, in one transaction, and signs the new
//!   admin straight in with a web session token, as `/auth/login` does.
//!
//! Both routes are public (see `auth::is_public`): nobody is signed in yet. A guarded server
//! also demands a one-time setup code printed in its log; `PDM_SETUP_CODE=off` opens the page
//! to anyone who can reach the server.
//!
//! The same job on the command line stays available: `pdm-cli create-org` and
//! `pdm-cli create-user`.
use axum::extract::{Json, State};
use pdm_core::PdmError;
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::AppError;
use crate::state::AppState;

/// The environment switch that opens the setup page without a code: `PDM_SETUP_CODE=off` (or
/// `0`). Read on every check, so a restart is the only way to change it.
const CODE_ENV: &str = "PDM_SETUP_CODE";
/// The `server_secrets` row that holds the one-time setup code.
const CODE_SECRET: &str = "first_run_setup_code";
/// Letters and digits that do not look alike, as for the desktop sign-in code: the person
/// reads the code off a screen and types it into the portal.
const CODE_ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXYZ23456789";
/// How long an organization, a display name or a project name may be.
const MAX_NAME_CHARS: usize = 200;
/// How long an email may be, as RFC 5321 allows one.
const MAX_EMAIL_CHARS: usize = 320;

/// Whether the code guard is off (`PDM_SETUP_CODE=off` or `0`): the setup page is then open
/// to anyone who can reach the server, while it has no accounts.
fn code_guard_off() -> bool {
    code_guard_off_in(|k| std::env::var(k).ok())
}

/// The same check against a lookup of the variable, so the tests need no environment.
fn code_guard_off_in(get: impl Fn(&str) -> Option<String>) -> bool {
    get(CODE_ENV).is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0"))
}

/// A new setup code: twelve letters and digits that do not look alike, in three groups, so it
/// is easy to read off a log and type into the portal.
fn new_code() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    let chars: String = (0..12)
        .map(|_| char::from(CODE_ALPHABET[rng.random_range(0..CODE_ALPHABET.len())]))
        .collect();
    format!("{}-{}-{}", &chars[..4], &chars[4..8], &chars[8..])
}

/// A code as the portal compares it: spaces and dashes dropped, case ignored, so a code typed
/// off a screen matches however it was written down.
fn normalize_code(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// The setup code this server demands, made and stored on first demand. Two processes asking
/// at once agree on the code the first one stored (`store_server_secret` keeps the first row).
/// The second value says whether this call made the code, so the caller can log it only then.
async fn ensure_code(pool: &PgPool) -> Result<(String, bool), PdmError> {
    if let Some(stored) = pdm_db::server_secret_value(pool, CODE_SECRET).await?
        && let Ok(text) = String::from_utf8(stored)
        && !text.is_empty()
    {
        return Ok((text, false));
    }
    let code = new_code();
    pdm_db::store_server_secret(pool, CODE_SECRET, code.as_bytes()).await?;
    // Another process may have stored one first; its code is the one that works.
    let text = match pdm_db::server_secret_value(pool, CODE_SECRET).await? {
        Some(stored) => String::from_utf8(stored).unwrap_or_else(|_| code.clone()),
        None => code.clone(),
    };
    let made = text == code;
    Ok((text, made))
}

/// What the setup page is doing right now: open or closed, and whether it demands the code.
struct PageState {
    /// The server has no accounts at all, so the setup page is open.
    needed: bool,
    /// The page demands the one-time setup code.
    code_required: bool,
    /// The code, when one is demanded.
    code: Option<String>,
    /// Whether this call made the code (only then is it worth logging).
    code_made: bool,
}

async fn page_state(pool: &PgPool) -> Result<PageState, PdmError> {
    if pdm_db::any_users(pool).await? {
        return Ok(PageState {
            needed: false,
            code_required: false,
            code: None,
            code_made: false,
        });
    }
    if code_guard_off() {
        return Ok(PageState {
            needed: true,
            code_required: false,
            code: None,
            code_made: false,
        });
    }
    let (code, made) = ensure_code(pool).await?;
    Ok(PageState {
        needed: true,
        code_required: true,
        code: Some(code),
        code_made: made,
    })
}

/// Says what the start-up log should say about first-run setup (`main` calls it after the
/// migrations). A server that already has accounts says nothing. A guarded server prints its
/// setup code here, so the person at the keyboard can finish the setup in the browser; the
/// code is printed again at every start while the server has no accounts, so a log that moved
/// on is not a dead end.
pub async fn announce_first_run(pool: &PgPool) {
    match page_state(pool).await {
        Ok(PageState { needed: false, .. }) => {
            tracing::debug!("first-run setup: the server already has accounts");
        }
        Ok(PageState {
            code_required: false,
            ..
        }) => {
            tracing::info!(
                "first-run setup: open — anyone who can reach this server can finish it in the browser at / ({CODE_ENV}=off)"
            );
        }
        Ok(PageState {
            code: Some(code), ..
        }) => {
            tracing::info!(
                "first-run setup: enter this code on the setup page at / — {code} (it works once; the log prints it again at every start until the setup is done)"
            );
        }
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "first-run setup check failed"),
    }
}

/// GET /setup/status — open for the portal's start-up: whether to show the setup page instead
/// of sign-in, whether the page asks for the code, and the password rule the form shows.
pub async fn status(State(state): State<AppState>) -> Result<Json<serde_json::Value>, AppError> {
    let st = page_state(&state.pool).await?;
    if st.code_made
        && let Some(code) = &st.code
    {
        // The start-up check failed or ran before this server existed; still put the code in
        // the log, so the page that asks for it has an answer.
        tracing::info!("first-run setup: enter this code on the setup page at / — {code}");
    }
    Ok(Json(serde_json::json!({
        "setup_needed": st.needed,
        "code_required": st.code_required,
        "password_min_length": state.auth.password.rules.min_chars,
    })))
}

#[derive(Deserialize)]
pub struct SetupReq {
    /// The organization to make (ignored when one already exists: the setup then makes its
    /// first admin there).
    pub org: String,
    /// The first admin's name, as the portal shows it.
    pub name: String,
    pub email: String,
    pub password: String,
    /// An optional first project.
    #[serde(default)]
    pub project: Option<String>,
    /// The one-time setup code, when the page demands one.
    #[serde(default)]
    pub code: Option<String>,
}

/// The checked fields of a setup request, in plain words on refusal.
#[derive(Debug)]
struct Checked {
    org: String,
    name: String,
    email: String,
    password: String,
    project: Option<String>,
}

fn check_body(body: &SetupReq, rules: &pdm_core::PasswordRules) -> Result<Checked, PdmError> {
    let org = body.org.trim();
    if org.is_empty() {
        return Err(PdmError::BadRequest("the organization needs a name".into()));
    }
    if org.chars().count() > MAX_NAME_CHARS {
        return Err(PdmError::BadRequest(format!(
            "the organization name can't be longer than {MAX_NAME_CHARS} characters"
        )));
    }
    let name = body.name.trim();
    if name.is_empty() {
        return Err(PdmError::BadRequest("tell us your name".into()));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(PdmError::BadRequest(format!(
            "your name can't be longer than {MAX_NAME_CHARS} characters"
        )));
    }
    let email = body.email.trim();
    if email.is_empty() || !email.contains('@') || email.chars().count() > MAX_EMAIL_CHARS {
        return Err(PdmError::BadRequest(
            "the email is not a valid email address".into(),
        ));
    }
    let project = body
        .project
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    if let Some(p) = project
        && p.chars().count() > MAX_NAME_CHARS
    {
        return Err(PdmError::BadRequest(format!(
            "the project name can't be longer than {MAX_NAME_CHARS} characters"
        )));
    }
    if body.password.is_empty() {
        return Err(PdmError::BadRequest(
            "the first account needs a password, so you can sign in with it".into(),
        ));
    }
    if body
        .password
        .chars()
        .nth(pdm_db::MAX_PASSWORD_CHARS)
        .is_some()
    {
        return Err(PdmError::BadRequest(
            "a password has at most 1024 characters".into(),
        ));
    }
    if let Some(problem) = pdm_core::password_problem(&body.password, rules, email) {
        return Err(PdmError::Validation(problem));
    }
    Ok(Checked {
        org: org.to_string(),
        name: name.to_string(),
        email: email.to_string(),
        password: body.password.clone(),
        project: project.map(str::to_string),
    })
}

/// POST /setup — the first-run setup itself. Refused once the server has any account (the
/// setup locks itself after the first admin), and, on a guarded server, without the right
/// one-time code. Answers like `/auth/login`, so the portal signs the new admin straight in.
pub async fn complete(
    State(state): State<AppState>,
    Json(body): Json<SetupReq>,
) -> Result<Json<serde_json::Value>, AppError> {
    let st = page_state(&state.pool).await?;
    if !st.needed {
        return Err(AppError(PdmError::Conflict(
            "this server is already set up — sign in instead".into(),
        )));
    }
    // The code first: a wrong code is refused before any password work.
    if st.code_required {
        let want = st.code.clone().unwrap_or_default();
        let given = body.code.as_deref().map(normalize_code).unwrap_or_default();
        if given.is_empty() || given != normalize_code(&want) {
            return Err(AppError(PdmError::Forbidden(
                "that setup code is not right".into(),
            )));
        }
    }
    let checked = check_body(&body, &state.auth.password.rules)?;
    let hash = pdm_db::hash_password(&checked.password)?;
    let made = pdm_db::complete_first_run(
        &state.pool,
        &checked.org,
        &checked.email,
        &checked.name,
        &hash,
        checked.project.as_deref(),
    )
    .await?;
    let Some(made) = made else {
        // Another setup won the race (a second browser, or the CLI at the same moment).
        return Err(AppError(PdmError::Conflict(
            "this server is already set up — sign in instead".into(),
        )));
    };
    // The code is spent with the setup: one code, one setup.
    if st.code_required {
        pdm_db::delete_server_secret(&state.pool, CODE_SECRET).await?;
    }
    // Sign the new admin straight in, as /auth/login does: a web session token.
    let token_value = format!("pdm_{}", Uuid::new_v4());
    let token_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(token_value.as_bytes());
        hex::encode(h.finalize())
    };
    if !pdm_db::create_web_session_token_if(
        &state.pool,
        made.org.id,
        made.user.id,
        &token_hash,
        "password",
    )
    .await?
    {
        return Err(AppError(PdmError::Internal(
            "the new account cannot be signed in".into(),
        )));
    }
    pdm_db::record_audit(
        &state.pool,
        made.org.id,
        Some(made.user.id),
        "",
        "setup.complete",
        "user",
        Some(made.user.id),
        Some(serde_json::json!({
            "email": made.user.email,
            "org": made.org.name,
            "project": made.project.as_ref().map(|p| p.name.clone()),
        })),
    )
    .await?;
    Ok(Json(serde_json::json!({
        "token": token_value,
        "user": made.user,
        "org": made.org,
        "project": made.project,
        "password_min_length": state.auth.password.rules.min_chars,
    })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn req(org: &str, name: &str, email: &str, password: &str) -> SetupReq {
        SetupReq {
            org: org.into(),
            name: name.into(),
            email: email.into(),
            password: password.into(),
            project: None,
            code: None,
        }
    }

    #[test]
    fn a_code_is_twelve_distinctive_characters_in_three_groups() {
        let code = new_code();
        let parts: Vec<&str> = code.split('-').collect();
        assert_eq!(parts.len(), 3, "{code}");
        assert!(parts.iter().all(|p| p.len() == 4), "{code}");
        assert!(
            code.chars()
                .filter(|c| *c != '-')
                .all(|c| CODE_ALPHABET.contains(&(c as u8))),
            "{code} has a character that looks alike"
        );
        assert_ne!(new_code(), code, "each code is new");
    }

    #[test]
    fn a_typed_code_matches_whatever_way_it_was_written() {
        assert_eq!(
            normalize_code("abcd-efgh-2345"),
            normalize_code("ABCD-EFGH-2345")
        );
        assert_eq!(normalize_code(" ab-cd-ef "), "ABCDEF");
        assert_eq!(normalize_code("abcd ef gh 2345"), "ABCDEFGH2345");
        // Spaces and dashes are dropped, case ignored; anything else must match exactly.
        assert_ne!(
            normalize_code("abcd-efgh-2346"),
            normalize_code("abcd-efgh-2345")
        );
    }

    #[test]
    fn the_code_guard_is_off_only_for_off_or_zero() {
        let get = |v: Option<&'static str>| {
            move |k: &str| {
                assert_eq!(k, CODE_ENV);
                v.map(str::to_string)
            }
        };
        for value in ["off", "OFF", " off ", "0"] {
            assert!(
                code_guard_off_in(get(Some(value))),
                "{value} should open the page"
            );
        }
        for value in ["on", "1", "", "of"] {
            assert!(
                !code_guard_off_in(get(Some(value))),
                "{value} should not open the page"
            );
        }
        assert!(!code_guard_off_in(get(None)), "unset keeps the guard");
    }

    #[test]
    fn a_setup_needs_an_organization_a_name_a_valid_email_and_a_password() {
        let rules = pdm_core::PasswordRules::default();
        let good = check_body(&req("Acme", "Sam Lee", "sam@acme.test", "s3kr3t!"), &rules);
        assert!(good.is_ok(), "{good:?}");
        let good = good.unwrap();
        assert_eq!(good.org, "Acme");
        assert_eq!(good.email, "sam@acme.test");

        for (body, want) in [
            (
                req("  ", "Sam", "sam@acme.test", "s3kr3t!"),
                "organization needs a name",
            ),
            (
                req("Acme", " ", "sam@acme.test", "s3kr3t!"),
                "tell us your name",
            ),
            (
                req("Acme", "Sam", "not-an-email", "s3kr3t!"),
                "not a valid email",
            ),
            (req("Acme", "Sam", "", "s3kr3t!"), "not a valid email"),
            (req("Acme", "Sam", "sam@acme.test", ""), "needs a password"),
        ] {
            let e = check_body(&body, &rules).expect_err("should be refused");
            assert!(e.to_string().contains(want), "{e} should say {want:?}");
        }
    }

    #[test]
    fn a_setup_password_follows_the_server_rules() {
        let rules = pdm_core::PasswordRules {
            min_chars: 8,
            refuse_common: false,
        };
        let e = check_body(&req("Acme", "Sam", "sam@acme.test", "short1"), &rules)
            .expect_err("too short");
        assert!(e.to_string().contains("at least 8 characters"), "{e}");
        assert!(check_body(&req("Acme", "Sam", "sam@acme.test", "long-enough"), &rules).is_ok());
        // The longest password is refused under any rules.
        let huge = "x".repeat(pdm_db::MAX_PASSWORD_CHARS + 1);
        let e = check_body(
            &req("Acme", "Sam", "sam@acme.test", &huge),
            &pdm_core::PasswordRules::default(),
        )
        .expect_err("too long");
        assert!(e.to_string().contains("at most 1024"), "{e}");
    }

    #[test]
    fn an_optional_project_is_trimmed_and_may_be_blank() {
        let rules = pdm_core::PasswordRules::default();
        let mut body = req("Acme", "Sam", "sam@acme.test", "s3kr3t!");
        body.project = Some("  Frame redesign ".into());
        assert_eq!(
            check_body(&body, &rules).unwrap().project.as_deref(),
            Some("Frame redesign")
        );
        body.project = Some("   ".into());
        assert_eq!(check_body(&body, &rules).unwrap().project, None);
        body.project = Some("x".repeat(MAX_NAME_CHARS + 1));
        assert!(check_body(&body, &rules).is_err());
    }
}
