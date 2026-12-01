//! Leaver sync: a SCIM endpoint for an identity provider.
//!
//! The provider pushes its users and groups to `/scim/v2` with a bearer token. A pushed user links
//! to a PDM user of the company sign-in organization. When the provider disables or deletes that
//! user, the PDM turns the linked user off and ends its web sessions and API tokens. The endpoint
//! never makes, renames or deletes a PDM account, and it never sets a role or a password.
//!
//! The gate (`gate`) checks the SCIM token before any handler runs. Each request logs one info line
//! with the method, the path without the query, and the status (`log_request`). No line holds the
//! token, a body, an email or a user name.

use std::collections::HashMap;
use std::fmt;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use pdm_core::PdmError;
use pdm_db::{GroupPatch, ScimGroup, ScimLinkCandidate, ScimUser, ScimUserValues};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

use crate::error::AppError;
use crate::security::{self, ClientIp};
use crate::state::AppState;

/// The least length of the SCIM token, in characters.
pub const TOKEN_MIN_CHARS: usize = 32;
/// Axum's default request body limit (2 MiB). The SCIM routes do not use the upload cap.
const BODY_LIMIT: usize = 2_097_152;
/// Resources per page when a request names no count.
const DEFAULT_COUNT: i64 = 100;
/// The most resources per page.
const MAX_COUNT: i64 = 200;

const USER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:User";
const GROUP_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:Group";
const LIST_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";
const ERROR_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:Error";
const PROVIDER_SCHEMA: &str = "urn:ietf:params:scim:schemas:core:2.0:ServiceProviderConfig";

/// Runs a database step inside a handler. A failure answers a SCIM 500 and leaves the handler. The
/// error text is not used: it may hold a value from the request.
macro_rules! db {
    ($step:expr) => {
        match $step {
            Ok(value) => value,
            Err(_) => return db_failed(),
        }
    };
}

/// A refusal: the SCIM answer, boxed so that a `Result` stays small.
pub type Refusal = Box<Response>;

// ── Settings ─────────────────────────────────────────────────────────────

/// The SCIM settings from the host environment. Only [`from_env`] or [`parse`] make one, and only
/// when `PDM_SCIM_TOKEN_FILE` is set, `PDM_OIDC_ORG` names the organization and `PDM_OIDC_ISSUER`
/// names the identity issuer. Links need the issuer, so the endpoint is off without it.
#[derive(Clone)]
pub struct ScimConfig {
    /// The token that the identity provider sends. Never printed.
    token: String,
    /// The organization that the endpoint serves (`PDM_OIDC_ORG`).
    pub org_name: String,
    /// The identity issuer for links (`PDM_OIDC_ISSUER`).
    pub issuer: String,
}

impl fmt::Debug for ScimConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScimConfig")
            .field("token", &"<hidden>")
            .field("org_name", &self.org_name)
            .field("issuer", &self.issuer)
            .finish()
    }
}

impl ScimConfig {
    fn token_matches(&self, given: &str) -> bool {
        same_secret(given, &self.token)
    }
}

/// What the settings make of the environment.
#[derive(Clone, Debug)]
pub enum Setup {
    /// `PDM_SCIM_TOKEN_FILE` is empty or unset.
    Off,
    /// The token file is set, but a setting that links need is missing. The endpoint stays off.
    /// The text names the missing variables and never holds the token.
    Disabled(String),
    /// The endpoint is on.
    On(ScimConfig),
}

/// Reads the SCIM settings from the process environment and the token file. `Err` holds a message
/// that names the variable and stops the start.
pub fn from_env() -> Result<Setup, String> {
    parse(|name| std::env::var(name).ok(), |path| std::fs::read_to_string(path))
}

/// Parses the SCIM settings from a lookup of variable values and a reader for the token file.
/// Both are passed in so that tests need no process environment and no disk. The organization and
/// the issuer are checked before the token file is read.
pub fn parse<L, R>(lookup: L, read_secret: R) -> Result<Setup, String>
where
    L: Fn(&str) -> Option<String>,
    R: Fn(&str) -> std::io::Result<String>,
{
    let Some(path) = value(&lookup, "PDM_SCIM_TOKEN_FILE") else {
        return Ok(Setup::Off);
    };
    let org_name = value(&lookup, "PDM_OIDC_ORG");
    let issuer = value(&lookup, "PDM_OIDC_ISSUER");
    let (org_name, issuer) = match (org_name, issuer) {
        (Some(org_name), Some(issuer)) => (org_name, issuer),
        (org_name, issuer) => {
            let missing: Vec<&str> = [
                ("PDM_OIDC_ORG", org_name.is_none()),
                ("PDM_OIDC_ISSUER", issuer.is_none()),
            ]
            .into_iter()
            .filter_map(|(name, missing)| missing.then_some(name))
            .collect();
            return Ok(Setup::Disabled(format!(
                "{} must be set when PDM_SCIM_TOKEN_FILE is set. Leaver sync stays off.",
                missing.join(" and ")
            )));
        }
    };
    let token = match read_secret(&path) {
        Ok(text) => text.trim().to_owned(),
        Err(err) => {
            return Err(format!("PDM_SCIM_TOKEN_FILE cannot be read ({:?}).", err.kind()));
        }
    };
    if token.chars().count() < TOKEN_MIN_CHARS {
        return Err(format!(
            "PDM_SCIM_TOKEN_FILE must hold a token of at least {TOKEN_MIN_CHARS} characters."
        ));
    }
    Ok(Setup::On(ScimConfig { token, org_name, issuer }))
}

/// The variable's value, trimmed. An empty or blank value counts as unset.
fn value<L: Fn(&str) -> Option<String>>(lookup: &L, name: &str) -> Option<String> {
    lookup(name).map(|raw| raw.trim().to_owned()).filter(|text| !text.is_empty())
}

/// True when both texts are equal. Both are hashed first, so the length of the token does not show,
/// and the bytes are compared without an early return.
fn same_secret(given: &str, expected: &str) -> bool {
    let a = Sha256::digest(given.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    a.iter().zip(b.iter()).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

// ── Pure helpers (tested below) ──────────────────────────────────────────

/// The value of `<attr> eq "<value>"` when `filter` is exactly that. The attribute name
/// ignores letter case. The only escapes in the value are `\"` and `\\`. Any other filter is `None`.
pub fn filter_value(filter: &str, attr: &str) -> Option<String> {
    let text = filter.trim();
    let (name, rest) = text.split_once(char::is_whitespace)?;
    if !name.eq_ignore_ascii_case(attr) {
        return None;
    }
    let (op, rest) = rest.trim_start().split_once(char::is_whitespace)?;
    if !op.eq_ignore_ascii_case("eq") {
        return None;
    }
    let rest = rest.trim_start().strip_prefix('"')?;
    let mut value = String::new();
    let mut chars = rest.chars();
    loop {
        match chars.next()? {
            '"' => return chars.as_str().trim().is_empty().then_some(value),
            '\\' => match chars.next()? {
                c @ ('"' | '\\') => value.push(c),
                _ => return None,
            },
            c => value.push(c),
        }
    }
}

/// True when a user may be linked: staff, and on the company sign-in.
fn staff_sso(candidate: ScimLinkCandidate) -> bool {
    candidate.staff && candidate.sso
}

/// The PDM user a mirror row links to. `identity` is the confirmed identity of the row's
/// externalId under `PDM_OIDC_ISSUER`, if one exists. A confirmed identity links to its user when
/// that user is staff on the company sign-in and no other row links to it. Otherwise it links
/// nothing, and an email match does not apply after it. An email links only when exactly one staff
/// company sign-in user matches, that user is not linked by another row, and that user has no
/// confirmed identity under the issuer (it links only through the identity). Without an email, only
/// an identity links.
pub fn decide_link(
    identity: Option<ScimLinkCandidate>,
    email: Option<&str>,
    email_matches: &[ScimLinkCandidate],
) -> Option<Uuid> {
    if let Some(found) = identity {
        return (staff_sso(found) && !found.linked_elsewhere).then_some(found.user_id);
    }
    email?;
    let mut matches = email_matches.iter().copied().filter(|c| staff_sso(*c));
    let only = matches.next()?;
    if matches.next().is_some() || only.linked_elsewhere || only.has_identity {
        return None;
    }
    Some(only.user_id)
}

/// The SCIM error body. `scimType` is left out when the error has none.
pub fn scim_error_body(status: u16, scim_type: Option<&str>, detail: &str) -> Value {
    let mut body = json!({
        "schemas": [ERROR_SCHEMA],
        "status": status.to_string(),
        "detail": detail,
    });
    if let Some(scim_type) = scim_type {
        body["scimType"] = json!(scim_type);
    }
    body
}

/// The SCIM user resource. It holds no PDM user id, role or account fact.
pub fn user_json(row: &ScimUser, public_url: Option<&str>) -> Value {
    let emails: Vec<Value> = row.email.iter().map(|e| json!({ "value": e, "primary": true })).collect();
    let mut out = json!({
        "schemas": [USER_SCHEMA],
        "id": row.id.to_string(),
        "userName": row.user_name,
        "active": row.active,
        "emails": emails,
        "meta": meta(public_url, "User", "/scim/v2/Users", row.id, row.created_at.to_rfc3339(), row.updated_at.to_rfc3339()),
    });
    if let Some(external_id) = &row.external_id {
        out["externalId"] = json!(external_id);
    }
    out
}

/// The SCIM group resource. Its members are SCIM ids of mirror rows.
pub fn group_json(row: &ScimGroup, public_url: Option<&str>) -> Value {
    json!({
        "schemas": [GROUP_SCHEMA],
        "id": row.id.to_string(),
        "displayName": row.display_name,
        "members": row.members,
        "meta": meta(public_url, "Group", "/scim/v2/Groups", row.id, row.created_at.to_rfc3339(), row.updated_at.to_rfc3339()),
    })
}

fn meta(public_url: Option<&str>, resource_type: &str, path: &str, id: Uuid, created: String, updated: String) -> Value {
    let mut meta = json!({
        "resourceType": resource_type,
        "created": created,
        "lastModified": updated,
    });
    if let Some(base) = public_url {
        meta["location"] = json!(format!("{base}{path}/{id}"));
    }
    meta
}

/// The attributes a user request carries that the PDM stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserInput {
    pub user_name: String,
    pub external_id: Option<String>,
    pub email: Option<String>,
    pub active: bool,
}

impl UserInput {
    fn values(&self) -> ScimUserValues<'_> {
        ScimUserValues {
            external_id: self.external_id.as_deref(),
            user_name: &self.user_name,
            email: self.email.as_deref(),
            active: self.active,
        }
    }
}

/// Reads a user request. `active` defaults to true. The primary email is the one marked primary,
/// else the first with a value. A problem gives a short reason for the 400 detail.
pub fn user_input(body: &Value) -> Result<UserInput, &'static str> {
    let user_name = body
        .get("userName")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or("userName is required.")?;
    let external_id = match body.get("externalId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().to_owned()).filter(|t| !t.is_empty()),
        Some(_) => return Err("externalId must be text."),
    };
    let active = match body.get("active") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("active must be true or false."),
    };
    Ok(UserInput {
        user_name: user_name.to_owned(),
        external_id,
        email: primary_email(body)?,
        active,
    })
}

fn primary_email(body: &Value) -> Result<Option<String>, &'static str> {
    let list = match body.get("emails") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(items)) => items,
        Some(_) => return Err("emails must be a list."),
    };
    let mut first: Option<&str> = None;
    for item in list {
        let Some(value) = item.get("value").and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty())
        else {
            continue;
        };
        if item.get("primary").and_then(Value::as_bool) == Some(true) {
            return Ok(Some(value.to_owned()));
        }
        first.get_or_insert(value);
    }
    Ok(first.map(str::to_owned))
}

/// A group's displayName and member ids (the SCIM ids of mirror rows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupState {
    pub display_name: String,
    pub members: Vec<String>,
}

/// A group PATCH that cannot apply: the SCIM error type and the detail.
pub type PatchFailure = (&'static str, &'static str);

const PATCH_SYNTAX: PatchFailure = ("invalidSyntax", "The patch needs an Operations list with op and path or value.");
const PATCH_PATH: PatchFailure = ("invalidPath", "This path is not supported for a group. Use displayName or members.");
const PATCH_VALUE: PatchFailure = ("invalidValue", "The patch value is not valid for this path.");

/// Applies a group PATCH. Supported: `add`, `replace` and `remove` on `displayName` and
/// `members`, and `remove` on `members[value eq "<id>"]`. An operation without a path takes its
/// attributes from the value object.
pub fn apply_group_patch(mut state: GroupState, body: &Value) -> Result<GroupState, PatchFailure> {
    let ops = body.get("Operations").and_then(Value::as_array).ok_or(PATCH_SYNTAX)?;
    for op in ops {
        let kind = op.get("op").and_then(Value::as_str).unwrap_or_default().to_ascii_lowercase();
        if !matches!(kind.as_str(), "add" | "replace" | "remove") {
            return Err(PATCH_SYNTAX);
        }
        let value = op.get("value");
        match op.get("path").and_then(Value::as_str) {
            Some(path) => apply_path(&mut state, &kind, path, value)?,
            None => {
                let attrs = value.and_then(Value::as_object).ok_or(PATCH_SYNTAX)?;
                for (path, attr_value) in attrs {
                    apply_path(&mut state, &kind, path, Some(attr_value))?;
                }
            }
        }
    }
    Ok(state)
}

fn apply_path(state: &mut GroupState, kind: &str, path: &str, value: Option<&Value>) -> Result<(), PatchFailure> {
    if path.eq_ignore_ascii_case("displayName") {
        if kind == "remove" {
            return Err(PATCH_VALUE);
        }
        state.display_name = value.and_then(Value::as_str).filter(|n| !n.is_empty()).ok_or(PATCH_VALUE)?.to_owned();
        return Ok(());
    }
    if path.eq_ignore_ascii_case("members") {
        let ids = patch_member_ids(value)?;
        match kind {
            "add" => {
                for id in ids {
                    if !state.members.contains(&id) {
                        state.members.push(id);
                    }
                }
            }
            "replace" => state.members = ids,
            _ => state.members.retain(|member| !ids.contains(member)),
        }
        return Ok(());
    }
    if path.get(..8).is_some_and(|head| head.eq_ignore_ascii_case("members[")) {
        let inner = path.get(8..).and_then(|rest| rest.strip_suffix(']')).ok_or(PATCH_PATH)?;
        let id = filter_value(inner, "value").ok_or(PATCH_PATH)?;
        if kind != "remove" {
            return Err(PATCH_PATH);
        }
        state.members.retain(|member| *member != id);
        return Ok(());
    }
    Err(PATCH_PATH)
}

fn patch_member_ids(value: Option<&Value>) -> Result<Vec<String>, PatchFailure> {
    let ids = match value {
        None => None,
        Some(Value::Array(items)) => items.iter().map(member_id).collect::<Option<Vec<String>>>(),
        Some(item) => member_id(item).map(|id| vec![id]),
    };
    ids.ok_or(PATCH_VALUE)
}

/// The member id of one `{"value": "<id>"}` item.
fn member_id(item: &Value) -> Option<String> {
    item.get("value").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_owned)
}

/// The member ids of a group request's `members` list. Absent means no members.
pub fn members_from_body(value: Option<&Value>) -> Result<Vec<String>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            items.iter().map(|item| member_id(item).ok_or("each member needs a value.")).collect()
        }
        Some(_) => Err("members must be a list."),
    }
}

/// The stored member list (`[{"value": id}]`) as ids.
pub fn stored_member_ids(members: &Value) -> Vec<String> {
    members.as_array().map_or_else(Vec::new, |items| items.iter().filter_map(member_id).collect())
}

/// The member ids as the stored list (`[{"value": id}]`).
pub fn members_json(ids: &[String]) -> Value {
    Value::Array(ids.iter().map(|id| json!({ "value": id })).collect())
}

// ── Answers ──────────────────────────────────────────────────────────────

/// A SCIM error answer.
fn scim_error(status: StatusCode, scim_type: Option<&str>, detail: &str) -> Response {
    scim_json(status, scim_error_body(status.as_u16(), scim_type, detail))
}

/// A JSON answer with the SCIM media type.
fn scim_json(status: StatusCode, body: Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/scim+json")], body.to_string()).into_response()
}

/// The answer for a database failure. The error text is not logged.
fn db_failed() -> Response {
    warn!("SCIM: a database step failed");
    scim_error(StatusCode::INTERNAL_SERVER_ERROR, None, "The server could not finish the SCIM request.")
}

/// The answer for a locked address. The wait is in `Retry-After`.
fn locked(retry_after_secs: i64) -> Response {
    let mut response = scim_error(StatusCode::TOO_MANY_REQUESTS, None, "Too many failed attempts. Try again later.");
    if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn uniqueness(what: &str) -> Response {
    scim_error(StatusCode::CONFLICT, Some("uniqueness"), &format!("A {what} with this name already exists."))
}

fn not_found(what: &str) -> Response {
    scim_error(StatusCode::NOT_FOUND, None, &format!("No {what} has this id."))
}

fn invalid_filter(attr: &str) -> Response {
    scim_error(StatusCode::BAD_REQUEST, Some("invalidFilter"), &format!("The filter must be {attr} eq \"<value>\"."))
}

/// The answer when SCIM is off: the routes answer as unknown routes do.
fn off() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

/// The request body as a JSON object. Both media types are read the same way.
fn parse_object(body: &[u8]) -> Result<Value, Refusal> {
    match serde_json::from_slice::<Value>(body) {
        Ok(value) if value.is_object() => Ok(value),
        _ => Err(Box::new(scim_error(
            StatusCode::BAD_REQUEST,
            Some("invalidSyntax"),
            "The request body must be a JSON object.",
        ))),
    }
}

fn parse_id(id: &str) -> Option<Uuid> {
    Uuid::parse_str(id).ok()
}

/// The start index (from 1) and the count of a list request.
fn paging(params: &HashMap<String, String>) -> (i64, i64) {
    let start = params.get("startIndex").and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(1).max(1);
    let count = params
        .get("count")
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(DEFAULT_COUNT)
        .clamp(0, MAX_COUNT);
    (start, count)
}

fn list_json(total: i64, start: i64, resources: &[Value]) -> Value {
    json!({
        "schemas": [LIST_SCHEMA],
        "totalResults": total,
        "startIndex": start,
        "itemsPerPage": resources.len(),
        "Resources": resources,
    })
}

// ── Gate and organization ────────────────────────────────────────────────

/// Checks the SCIM token before any handler runs. SCIM off answers 404. A correct token
/// passes at once, so a locked address cannot lock out the real caller. A wrong or missing token
/// checks the address lock (429 when locked), then counts as a failure (401). Mounted on the SCIM
/// routes only, so no body is read before the check.
pub async fn gate(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some(config) = state.scim.clone() else {
        return off();
    };
    let given_ok = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
        .is_some_and(|token| config.token_matches(token));
    if given_ok {
        return next.run(request).await;
    }
    let ip = request.extensions().get::<ClientIp>().cloned().unwrap_or_default();
    let ip_key = security::scim_ip_key(&ip);
    match security::check_ip_locked(&state, ip_key.as_deref()).await {
        Ok(()) => {}
        Err(AppError(PdmError::TooManyRequests { retry_after_secs, .. })) => return locked(retry_after_secs),
        Err(_) => return db_failed(),
    }
    if security::note_ip_failure(&state, ip_key.as_deref()).await.is_err() {
        return db_failed();
    }
    scim_error(StatusCode::UNAUTHORIZED, None, "The SCIM token is missing or wrong.")
}

/// The organization named by `PDM_OIDC_ORG`, found at each request. No organization is a
/// 503.
async fn org_of(state: &AppState) -> Result<Uuid, Refusal> {
    let Some(config) = state.scim.as_ref() else {
        return Err(Box::new(off()));
    };
    match pdm_db::find_org_id_by_name(&state.pool, &config.org_name).await {
        Ok(Some(org)) => Ok(org),
        Ok(None) => Err(Box::new(scim_error(
            StatusCode::SERVICE_UNAVAILABLE,
            None,
            "PDM_OIDC_ORG names no organization",
        ))),
        Err(_) => Err(Box::new(db_failed())),
    }
}

/// The token of an `Authorization` header with the Bearer scheme. The scheme ignores letter case
/// (RFC 6750). `None` for any other scheme or a missing token.
pub fn bearer_token(header: &str) -> Option<&str> {
    let (scheme, token) = header.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("Bearer") && !token.is_empty()).then_some(token)
}

/// The issuer for links (`PDM_OIDC_ISSUER`), when leaver sync is on. Routes use the same source.
pub fn issuer_of(state: &AppState) -> Option<&str> {
    state.scim.as_ref().map(|config| config.issuer.as_str())
}

// ── The link and the active rule ─────────────────────────────

/// Writes a SCIM audit row. The actor is none and the agent is `scim`.
async fn audit(pool: &PgPool, org: Uuid, user: Uuid, action: &str, detail: Option<Value>) -> Result<(), PdmError> {
    pdm_db::record_audit(pool, org, None, "scim", action, "user", Some(user), detail).await.map(|_| ())
}

/// The PDM user a row should link to now: identity first, then email.
async fn wanted_link(
    pool: &PgPool,
    org: Uuid,
    row: &ScimUser,
    issuer: Option<&str>,
) -> Result<Option<Uuid>, PdmError> {
    let identity = match (issuer, row.external_id.as_deref()) {
        (Some(issuer), Some(subject)) => {
            pdm_db::find_scim_identity_candidate(pool, org, issuer, subject, row.id).await?
        }
        _ => None,
    };
    let email_matches = match (identity, row.email.as_deref()) {
        (None, Some(email)) => pdm_db::find_scim_email_candidates(pool, org, email, row.id, issuer).await?,
        _ => Vec::new(),
    };
    Ok(decide_link(identity, row.email.as_deref(), &email_matches))
}

/// Applies the row's `active` flag to its linked user. `false` turns the user off
/// and ends its tokens. `true` turns it on, only when SCIM turned it off.
///
/// The last-administrator guard of the admin path does not apply here. The provider is the source
/// of truth for leavers. SCIM changes only company sign-in users, and those cannot be the
/// password break-glass admins. So a provider's disable of the last admin goes through.
async fn apply_active(pool: &PgPool, org: Uuid, user: Uuid, active: bool) -> Result<(), PdmError> {
    if active {
        if pdm_db::scim_activate_sso_user(pool, org, user).await? {
            audit(pool, org, user, "scim.user_enabled", None).await?;
        }
        return Ok(());
    }
    let Some(done) = pdm_db::scim_deactivate_sso_user(pool, org, user).await? else {
        return Ok(());
    };
    if done.changed || done.tokens_removed > 0 || done.links_voided > 0 {
        let detail = json!({
            "tokens_removed": done.tokens_removed,
            "password_links_voided": done.links_voided,
        });
        audit(pool, org, user, "scim.user_disabled", Some(detail)).await?;
    }
    Ok(())
}

/// The user whose SCIM link a change moves away from: the stored link was `previous` and is now
/// `stored`. `None` when the link did not move, or when there was no link.
pub fn released_user(previous: Option<Uuid>, stored: Option<Uuid>) -> Option<Uuid> {
    previous.filter(|old| stored != Some(*old))
}

/// The user a deleted row releases: its link goes away with the row, so the same rule as a link
/// that moves to no user applies.
pub fn released_on_delete(linked: Option<Uuid>) -> Option<Uuid> {
    released_user(linked, None)
}

/// True when a body has no usable `active` flag: the key is absent or null. A PUT then keeps the
/// stored flag. The flag is never read as true from a null.
pub fn active_absent(body: &Value) -> bool {
    body.get("active").is_none_or(Value::is_null)
}

/// Recomputes the row's link and stores it. The stored link is set or cleared to match
/// the rule. A link that another row already holds is refused by the database, and the row keeps
/// its previous link. Then the active rule runs on the linked user. Used on create,
/// replace and relink, so an email change at the provider does not keep a stale link.
async fn settle(pool: &PgPool, org: Uuid, issuer: Option<&str>, mut row: ScimUser) -> Result<ScimUser, PdmError> {
    let wanted = wanted_link(pool, org, &row, issuer).await?;
    let stored = if wanted == row.linked_user_id {
        row.linked_user_id
    } else if pdm_db::set_scim_user_link(pool, org, row.id, wanted).await? {
        wanted
    } else {
        // Another row holds the user. The row has no link, never its old one.
        pdm_db::set_scim_user_link(pool, org, row.id, None).await?;
        None
    };
    // A link that moves off a user releases that user's SCIM off flag. The user stays off until an
    // admin turns it on, so a link change never turns a leaver back on.
    if let Some(user) = released_user(row.linked_user_id, stored) {
        pdm_db::scim_release_user(pool, org, user).await?;
        audit(pool, org, user, "scim.user_unlinked", None).await?;
    }
    if let Some(user) = stored.filter(|_| stored != row.linked_user_id) {
        audit(pool, org, user, "scim.user_linked", None).await?;
    }
    row.linked_user_id = stored;
    if let Some(user) = row.linked_user_id {
        apply_active(pool, org, user, row.active).await?;
    }
    Ok(row)
}

/// Runs the link rule on every unlinked mirror row of the organization. Called when a
/// user is made or invited, when a user moves to the company sign-in, and when a company sign-in
/// link is confirmed. An email change in the provider reaches the rule on the row's next PUT. The
/// admin status card also runs it. Returns how many rows were newly linked.
pub async fn scim_relink(pool: &PgPool, org_id: Uuid, issuer: Option<&str>) -> Result<u64, PdmError> {
    let rows = pdm_db::list_unlinked_scim_users(pool, org_id).await?;
    let mut linked = 0;
    for row in rows {
        let row_id = row.id;
        let was_unlinked = row.linked_user_id.is_none();
        match settle(pool, org_id, issuer, row).await {
            Ok(row) => {
                if was_unlinked && row.linked_user_id.is_some() {
                    linked += 1;
                }
            }
            // The error text is not logged: it may hold a value from the row.
            Err(_) => warn!(row = %row_id, "SCIM relink: a row could not be linked, the others go on"),
        }
    }
    Ok(linked)
}

// ── Users ────────────────────────────────────────────────────────────────

/// GET /scim/v2/Users: a page of the mirror rows, with the userName filter.
async fn list_users(State(state): State<AppState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let user_name = match params.get("filter") {
        None => None,
        Some(filter) => match filter_value(filter, "userName") {
            Some(value) => Some(value),
            None => return invalid_filter("userName"),
        },
    };
    let (start, count) = paging(&params);
    let total = db!(pdm_db::count_scim_users(&state.pool, org, user_name.as_deref()).await);
    let rows = db!(pdm_db::list_scim_users(&state.pool, org, user_name.as_deref(), start - 1, count).await);
    let public_url = state.public_url.as_deref();
    let resources: Vec<Value> = rows.iter().map(|row| user_json(row, public_url)).collect();
    scim_json(StatusCode::OK, list_json(total, start, &resources))
}

/// POST /scim/v2/Users: stores a mirror row, links it, and applies its active flag.
async fn create_user(State(state): State<AppState>, body: Bytes) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let value = match parse_object(&body) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let input = match user_input(&value) {
        Ok(input) => input,
        Err(detail) => return scim_error(StatusCode::BAD_REQUEST, Some("invalidValue"), detail),
    };
    let values = input.values();
    let Some(row) = db!(pdm_db::insert_scim_user(&state.pool, org, &values).await) else {
        return uniqueness("user");
    };
    let row = db!(settle(&state.pool, org, issuer_of(&state), row).await);
    scim_json(StatusCode::CREATED, user_json(&row, state.public_url.as_deref()))
}

/// GET /scim/v2/Users/{id}.
async fn get_user(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let Some(id) = parse_id(&id) else {
        return not_found("user");
    };
    match db!(pdm_db::get_scim_user(&state.pool, org, id).await) {
        Some(row) => scim_json(StatusCode::OK, user_json(&row, state.public_url.as_deref())),
        None => not_found("user"),
    }
}

/// PUT /scim/v2/Users/{id}: replaces the row, recomputes its link, and applies its active flag
///.
async fn replace_user(State(state): State<AppState>, Path(id): Path<String>, body: Bytes) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let Some(id) = parse_id(&id) else {
        return not_found("user");
    };
    let Some(existing) = db!(pdm_db::get_scim_user(&state.pool, org, id).await) else {
        return not_found("user");
    };
    let value = match parse_object(&body) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let mut input = match user_input(&value) {
        Ok(input) => input,
        Err(detail) => return scim_error(StatusCode::BAD_REQUEST, Some("invalidValue"), detail),
    };
    // Without an "active" field, or with null, the row keeps its current flag. The default true is for
    // POST only.
    if active_absent(&value) {
        input.active = existing.active;
    }
    let values = input.values();
    let Some(row) = db!(pdm_db::replace_scim_user(&state.pool, org, id, &values).await) else {
        return uniqueness("user");
    };
    let row = db!(settle(&state.pool, org, issuer_of(&state), row).await);
    scim_json(StatusCode::OK, user_json(&row, state.public_url.as_deref()))
}

/// PATCH /scim/v2/Users/{id}: not supported. The provider sends a PUT for users.
async fn patch_user() -> Response {
    scim_error(StatusCode::NOT_IMPLEMENTED, None, "PATCH is not supported for users. Send a PUT.")
}

/// DELETE /scim/v2/Users/{id}: applies the active rule as for `active: false`, then deletes the row
///. The PDM account stays.
async fn delete_user(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let Some(id) = parse_id(&id) else {
        return not_found("user");
    };
    let Some(row) = db!(pdm_db::get_scim_user(&state.pool, org, id).await) else {
        return not_found("user");
    };
    if let Some(user) = row.linked_user_id {
        db!(apply_active(&state.pool, org, user, false).await);
        // The row's link goes away with the row. The user is released as a link move releases it, so
        // a later user with the same email cannot take the account back on.
        if let Some(released) = released_on_delete(row.linked_user_id) {
            db!(pdm_db::scim_release_user(&state.pool, org, released).await);
            db!(audit(&state.pool, org, released, "scim.user_unlinked", None).await);
        }
    }
    db!(pdm_db::delete_scim_user(&state.pool, org, id).await);
    StatusCode::NO_CONTENT.into_response()
}

// ── Groups ───────────────────────────────────────────────────────────────

/// GET /scim/v2/Groups: a page of the groups, with the displayName filter.
async fn list_groups(State(state): State<AppState>, Query(params): Query<HashMap<String, String>>) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let display_name = match params.get("filter") {
        None => None,
        Some(filter) => match filter_value(filter, "displayName") {
            Some(value) => Some(value),
            None => return invalid_filter("displayName"),
        },
    };
    let (start, count) = paging(&params);
    let total = db!(pdm_db::count_scim_groups(&state.pool, org, display_name.as_deref()).await);
    let rows = db!(pdm_db::list_scim_groups(&state.pool, org, display_name.as_deref(), start - 1, count).await);
    let public_url = state.public_url.as_deref();
    let resources: Vec<Value> = rows.iter().map(|row| group_json(row, public_url)).collect();
    scim_json(StatusCode::OK, list_json(total, start, &resources))
}

/// POST /scim/v2/Groups. A group never changes a PDM role.
async fn create_group(State(state): State<AppState>, body: Bytes) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let value = match parse_object(&body) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(display_name) = value.get("displayName").and_then(Value::as_str).filter(|n| !n.trim().is_empty()) else {
        return scim_error(StatusCode::BAD_REQUEST, Some("invalidValue"), "displayName is required.");
    };
    let members = match members_from_body(value.get("members")) {
        Ok(ids) => ids,
        Err(detail) => return scim_error(StatusCode::BAD_REQUEST, Some("invalidValue"), detail),
    };
    let Some(row) = db!(pdm_db::insert_scim_group(&state.pool, org, display_name, &members_json(&members)).await)
    else {
        return uniqueness("group");
    };
    scim_json(StatusCode::CREATED, group_json(&row, state.public_url.as_deref()))
}

/// GET /scim/v2/Groups/{id}.
async fn get_group(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let Some(id) = parse_id(&id) else {
        return not_found("group");
    };
    match db!(pdm_db::get_scim_group(&state.pool, org, id).await) {
        Some(row) => scim_json(StatusCode::OK, group_json(&row, state.public_url.as_deref())),
        None => not_found("group"),
    }
}

/// PUT /scim/v2/Groups/{id}: replaces the displayName and the members.
async fn replace_group(State(state): State<AppState>, Path(id): Path<String>, body: Bytes) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let Some(id) = parse_id(&id) else {
        return not_found("group");
    };
    if db!(pdm_db::get_scim_group(&state.pool, org, id).await).is_none() {
        return not_found("group");
    }
    let value = match parse_object(&body) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(display_name) = value.get("displayName").and_then(Value::as_str).filter(|n| !n.trim().is_empty()) else {
        return scim_error(StatusCode::BAD_REQUEST, Some("invalidValue"), "displayName is required.");
    };
    let members = match members_from_body(value.get("members")) {
        Ok(ids) => ids,
        Err(detail) => return scim_error(StatusCode::BAD_REQUEST, Some("invalidValue"), detail),
    };
    let Some(row) =
        db!(pdm_db::replace_scim_group(&state.pool, org, id, display_name, &members_json(&members)).await)
    else {
        return uniqueness("group");
    };
    scim_json(StatusCode::OK, group_json(&row, state.public_url.as_deref()))
}

/// PATCH /scim/v2/Groups/{id}: applies the operations to the displayName and the members. The read
/// and the write are one transaction with the row locked.
async fn patch_group(State(state): State<AppState>, Path(id): Path<String>, body: Bytes) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let Some(id) = parse_id(&id) else {
        return not_found("group");
    };
    let value = match parse_object(&body) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let outcome = db!(
        pdm_db::patch_scim_group(&state.pool, org, id, |row: &ScimGroup| {
            let current = GroupState {
                display_name: row.display_name.clone(),
                members: stored_member_ids(&row.members),
            };
            apply_group_patch(current, &value).map(|next| (next.display_name, members_json(&next.members)))
        })
        .await
    );
    match outcome {
        GroupPatch::NotFound => not_found("group"),
        GroupPatch::Refused((scim_type, detail)) => scim_error(StatusCode::BAD_REQUEST, Some(scim_type), detail),
        GroupPatch::Clash => uniqueness("group"),
        GroupPatch::Updated(row) => scim_json(StatusCode::OK, group_json(&row, state.public_url.as_deref())),
    }
}

/// DELETE /scim/v2/Groups/{id}.
async fn delete_group(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let org = match org_of(&state).await {
        Ok(org) => org,
        Err(response) => return *response,
    };
    let Some(id) = parse_id(&id) else {
        return not_found("group");
    };
    if !db!(pdm_db::delete_scim_group(&state.pool, org, id).await) {
        return not_found("group");
    }
    StatusCode::NO_CONTENT.into_response()
}

/// GET /scim/v2/ServiceProviderConfig.
async fn service_provider_config() -> Response {
    scim_json(
        StatusCode::OK,
        json!({
            "schemas": [PROVIDER_SCHEMA],
            "patch": { "supported": false },
            "bulk": { "supported": false },
            "filter": { "supported": true, "maxResults": MAX_COUNT },
            "changePassword": { "supported": false },
            "sort": { "supported": false },
            "etag": { "supported": false },
            "authenticationSchemes": [{
                "type": "oauthbearertoken",
                "name": "OAuth Bearer Token",
                "description": "The SCIM token from PDM_SCIM_TOKEN_FILE",
                "primary": true,
            }],
        }),
    )
}

/// Logs one line per request: the method, the path without the query, and the status.
/// It runs outside the gate, so refused requests are logged too.
pub async fn log_request(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    info!(method = %method, path = %path, status = response.status().as_u16(), "SCIM request");
    response
}

/// The SCIM routes. `build_router` adds the gate and the log layer, and no role or outside
/// layer applies: these routes carry their own token. Each write route is listed in
/// `roles::POLICY` as public.
pub fn scim_router() -> Router<AppState> {
    Router::new()
        .route("/scim/v2/ServiceProviderConfig", get(service_provider_config))
        .route("/scim/v2/Users", get(list_users).post(create_user))
        .route(
            "/scim/v2/Users/{id}",
            get(get_user).put(replace_user).patch(patch_user).delete(delete_user),
        )
        .route("/scim/v2/Groups", get(list_groups).post(create_group))
        .route(
            "/scim/v2/Groups/{id}",
            get(get_group).put(replace_group).patch(patch_group).delete(delete_group),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn candidate(staff: bool, sso: bool, linked_elsewhere: bool) -> ScimLinkCandidate {
        ScimLinkCandidate {
            user_id: Uuid::new_v4(),
            staff,
            sso,
            linked_elsewhere,
            has_identity: false,
        }
    }

    fn good() -> ScimLinkCandidate {
        candidate(true, true, false)
    }

    fn with_identity(found: ScimLinkCandidate) -> ScimLinkCandidate {
        ScimLinkCandidate { has_identity: true, ..found }
    }

    #[test]
    fn filters_accept_only_user_name_and_display_name_equality() {
        assert_eq!(filter_value("userName eq \"ann@example.test\"", "userName").as_deref(), Some("ann@example.test"));
        assert_eq!(filter_value("username  EQ  \"Ann\"", "userName").as_deref(), Some("Ann"));
        assert_eq!(filter_value("displayName eq \"Shop\"", "displayName").as_deref(), Some("Shop"));
        assert_eq!(filter_value("userName eq \"\"", "userName").as_deref(), Some(""));
        assert_eq!(filter_value("userName eq \"a\\\"b\"", "userName").as_deref(), Some("a\"b"), "escaped quote");
        assert_eq!(filter_value("userName eq \"a\\\\b\"", "userName").as_deref(), Some("a\\b"), "escaped backslash");
        assert_eq!(filter_value("userName eq \"x\" ", "userName").as_deref(), Some("x"), "trailing space");
    }

    #[test]
    fn other_filters_are_refused() {
        for bad in [
            "",
            "userName",
            "userName eq",
            "userName eq x",
            "userName ne \"x\"",
            "userName co \"x\"",
            "active eq \"x\"",
            "displayName eq \"x\"",
            "userName eq \"x\" and active eq true",
            "userName eq \"unterminated",
            "userName eq \"bad \\n escape\"",
            "userName eq \"x\\\"",
            "userName eq \"x\"\"",
            "userName eq\"x\"",
        ] {
            assert!(filter_value(bad, "userName").is_none(), "{bad} must be refused");
        }
    }

    #[test]
    fn an_identity_links_only_a_staff_company_sign_in_user() {
        let found = good();
        assert_eq!(decide_link(Some(found), None, &[]), Some(found.user_id));
        assert_eq!(decide_link(Some(found), Some("x@example.test"), &[]), Some(found.user_id));
        let password = candidate(true, false, false);
        let outside = candidate(false, true, false);
        for other in [password, outside] {
            assert_eq!(decide_link(Some(other), Some("ann@example.test"), &[]), None, "never linked");
        }
    }

    #[test]
    fn an_identity_linked_elsewhere_gives_no_link() {
        let taken = candidate(true, true, true);
        assert_eq!(decide_link(Some(taken), Some("ann@example.test"), &[]), None);
        assert_eq!(decide_link(Some(taken), None, &[]), None, "no fallback to a free email match");
    }

    #[test]
    fn one_email_match_links() {
        let found = good();
        assert_eq!(decide_link(None, Some("ann@example.test"), &[found]), Some(found.user_id));
    }

    #[test]
    fn two_email_matches_give_no_link() {
        let first = good();
        let second = good();
        assert_eq!(decide_link(None, Some("ann@example.test"), &[first, second]), None);
    }

    #[test]
    fn two_staff_company_sign_in_email_matches_give_no_link_even_when_one_is_linked() {
        let linked = candidate(true, true, true);
        let free = candidate(true, true, false);
        assert_eq!(decide_link(None, Some("ann@example.test"), &[linked, free]), None);
    }

    #[test]
    fn an_email_candidate_with_a_confirmed_identity_gives_no_link() {
        let known = with_identity(good());
        assert_eq!(
            decide_link(None, Some("ann@example.test"), &[known]),
            None,
            "that user links only through its identity"
        );
    }

    #[test]
    fn a_password_user_is_never_linked() {
        let password = candidate(true, false, false);
        assert_eq!(decide_link(None, Some("ann@example.test"), &[password]), None);
    }

    #[test]
    fn an_outside_user_is_never_linked() {
        let outside = candidate(false, true, false);
        assert_eq!(decide_link(None, Some("ann@example.test"), &[outside]), None);
    }

    #[test]
    fn a_user_another_row_links_to_is_not_taken_by_email() {
        let taken = candidate(true, true, true);
        assert_eq!(decide_link(None, Some("ann@example.test"), &[taken]), None);
    }

    #[test]
    fn one_eligible_match_wins_over_ineligible_ones() {
        let password = candidate(true, false, false);
        let found = good();
        assert_eq!(decide_link(None, Some("ann@example.test"), &[password, found]), Some(found.user_id));
    }

    #[test]
    fn no_email_links_only_by_identity() {
        let found = good();
        assert_eq!(decide_link(None, None, &[found]), None, "no identity and no email");
    }

    #[test]
    fn the_user_resource_holds_no_pdm_user_id_or_role() {
        let user_id = Uuid::new_v4();
        let row = ScimUser {
            id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            external_id: Some("sub-1".into()),
            user_name: "ann".into(),
            email: Some("ann@example.test".into()),
            active: true,
            linked_user_id: Some(user_id),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let text = user_json(&row, Some("https://pdm.example.test")).to_string();
        assert!(!text.contains(&user_id.to_string()), "no PDM user id");
        assert!(!text.contains("role"), "no role");
        assert!(!text.contains(&row.org_id.to_string()), "no organization id");
        let body = user_json(&row, Some("https://pdm.example.test"));
        assert_eq!(body["externalId"], "sub-1");
        assert_eq!(body["userName"], "ann");
        assert_eq!(body["active"], true);
        assert_eq!(body["emails"][0]["value"], "ann@example.test");
        assert_eq!(body["emails"][0]["primary"], true);
        assert_eq!(body["meta"]["resourceType"], "User");
        assert_eq!(
            body["meta"]["location"],
            format!("https://pdm.example.test/scim/v2/Users/{}", row.id)
        );
        assert_eq!(body["schemas"][0], USER_SCHEMA);
    }

    #[test]
    fn the_user_resource_leaves_out_location_without_a_public_address() {
        let row = ScimUser {
            id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            external_id: None,
            user_name: "svc".into(),
            email: None,
            active: false,
            linked_user_id: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let body = user_json(&row, None);
        assert!(body.get("externalId").is_none());
        assert!(body["meta"].get("location").is_none());
        assert_eq!(body["emails"], json!([]));
    }

    #[test]
    fn the_error_body_has_the_scim_shape() {
        let body = scim_error_body(409, Some("uniqueness"), "A user with this name already exists.");
        assert_eq!(body["schemas"][0], ERROR_SCHEMA);
        assert_eq!(body["status"], "409");
        assert_eq!(body["scimType"], "uniqueness");
        assert_eq!(body["detail"], "A user with this name already exists.");
        let plain = scim_error_body(401, None, "The SCIM token is missing or wrong.");
        assert!(plain.get("scimType").is_none(), "no scimType when there is none");
    }

    #[test]
    fn the_group_resource_holds_the_stored_members() {
        let row = ScimGroup {
            id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            display_name: "Shop".into(),
            members: members_json(&["a".to_string()]),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let body = group_json(&row, None);
        assert_eq!(body["displayName"], "Shop");
        assert_eq!(body["members"][0]["value"], "a");
        assert_eq!(body["schemas"][0], GROUP_SCHEMA);
    }

    #[test]
    fn user_requests_are_read_with_defaults() {
        let input = user_input(&json!({
            "userName": "ann",
            "emails": [
                { "value": "ann.alt@example.test" },
                { "value": "ann@example.test", "primary": true }
            ]
        }))
        .unwrap();
        assert_eq!(input.user_name, "ann");
        assert!(input.active, "active defaults to true");
        assert_eq!(input.email.as_deref(), Some("ann@example.test"), "the primary email wins");
        assert_eq!(input.external_id, None);
        assert!(user_input(&json!({ "active": true })).is_err(), "userName is required");
        assert!(user_input(&json!({ "userName": "ann", "active": "yes" })).is_err());
        let first_only = user_input(&json!({ "userName": "ann", "emails": [{ "value": "a@example.test" }] })).unwrap();
        assert_eq!(first_only.email.as_deref(), Some("a@example.test"), "no primary: the first one");
    }

    #[test]
    fn the_provider_bodies_are_read() {
        // Typical request bodies from an identity provider. The values are made up.
        let service = user_input(&json!({
            "userName": "svc-1",
            "active": true,
            "emails": [],
            "externalId": "ext-1",
            "schemas": ["urn:ietf:params:scim:schemas:core:2.0:User"]
        }))
        .unwrap();
        assert_eq!(service.email, None, "an empty emails list is no email");
        let user = user_input(&json!({
            "userName": "ann",
            "id": "scim-id",
            "active": false,
            "emails": [{ "value": "ann@example.test", "type": "other", "primary": true }],
            "externalId": "ext-2"
        }))
        .unwrap();
        assert!(!user.active);
        assert_eq!(user.email.as_deref(), Some("ann@example.test"));
        assert_eq!(members_from_body(Some(&json!([]))).unwrap(), Vec::<String>::new());
        assert_eq!(members_from_body(Some(&json!([{ "value": "a" }]))).unwrap(), vec!["a".to_string()]);
    }

    #[test]
    fn paging_has_defaults_and_a_cap() {
        let none = HashMap::new();
        assert_eq!(paging(&none), (1, 100));
        let mut params = HashMap::new();
        params.insert("startIndex".to_string(), "0".to_string());
        params.insert("count".to_string(), "500".to_string());
        assert_eq!(paging(&params), (1, 200));
        params.insert("count".to_string(), "-3".to_string());
        assert_eq!(paging(&params), (1, 0));
    }

    #[test]
    fn group_patches_change_members_and_names() {
        let start = GroupState { display_name: "Shop".into(), members: vec!["a".into(), "b".into()] };
        let body = json!({ "Operations": [
            { "op": "add", "path": "members", "value": [{ "value": "c" }, { "value": "a" }] },
            { "op": "remove", "path": "members[value eq \"b\"]" },
            { "op": "replace", "path": "displayName", "value": "Floor" }
        ]});
        let next = apply_group_patch(start, &body).unwrap();
        assert_eq!(next.display_name, "Floor");
        assert_eq!(next.members, vec!["a".to_string(), "c".to_string()]);
    }

    #[test]
    fn group_patches_refuse_what_they_cannot_apply() {
        let start = GroupState { display_name: "Shop".into(), members: vec![] };
        let bad_path = json!({ "Operations": [{ "op": "add", "path": "externalId", "value": "x" }] });
        assert_eq!(apply_group_patch(start.clone(), &bad_path).unwrap_err().0, "invalidPath");
        let bad_op = json!({ "Operations": [{ "op": "move", "path": "members", "value": [] }] });
        assert_eq!(apply_group_patch(start.clone(), &bad_op).unwrap_err().0, "invalidSyntax");
        let no_ops = json!({ "schemas": [] });
        assert_eq!(apply_group_patch(start, &no_ops).unwrap_err().0, "invalidSyntax");
    }

    #[test]
    fn a_member_list_needs_values() {
        assert_eq!(members_from_body(None).unwrap(), Vec::<String>::new());
        assert!(members_from_body(Some(&json!([{ "display": "no value" }]))).is_err());
        assert!(members_from_body(Some(&json!("x"))).is_err());
        assert_eq!(members_from_body(Some(&json!([{ "value": "a" }]))).unwrap(), vec!["a".to_string()]);
    }

    #[test]
    fn settings_are_off_without_a_token_file() {
        let setup = parse(|_| None, |_| Ok(String::new())).unwrap();
        assert!(matches!(setup, Setup::Off));
    }

    fn with_issuer(name: &str) -> Option<String> {
        match name {
            "PDM_SCIM_TOKEN_FILE" => Some("/run/scim".to_string()),
            "PDM_OIDC_ORG" => Some("Example Org".to_string()),
            "PDM_OIDC_ISSUER" => Some(" https://auth.example.test/application/o/pdm/ ".to_string()),
            _ => None,
        }
    }

    #[test]
    fn settings_need_a_long_enough_token() {
        let token = "t".repeat(32);
        let Setup::On(config) = parse(with_issuer, |_| Ok(format!("  {token}\n"))).unwrap() else {
            panic!("the endpoint should be on");
        };
        assert_eq!(config.org_name, "Example Org");
        assert!(config.token_matches(&token));
        assert!(!config.token_matches(&"t".repeat(31)));
        let shown = format!("{config:?}");
        assert!(!shown.contains(&token), "the token never prints");

        let short = parse(with_issuer, |_| Ok("short".to_string())).unwrap_err();
        assert!(short.contains("PDM_SCIM_TOKEN_FILE"), "names the variable");
        assert!(!short.contains("short"), "never shows the token");

        let unreadable = parse(with_issuer, |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound))).unwrap_err();
        assert!(unreadable.contains("PDM_SCIM_TOKEN_FILE"));
    }

    #[test]
    fn the_endpoint_stays_off_without_an_org_or_an_issuer() {
        let token = "t".repeat(40);
        let no_org = parse(
            |name| if name == "PDM_OIDC_ORG" { None } else { with_issuer(name) },
            |_| Ok(token.clone()),
        )
        .unwrap();
        let Setup::Disabled(reason) = no_org else {
            panic!("no organization: the endpoint should stay off");
        };
        assert!(reason.contains("PDM_OIDC_ORG"), "names the variable");
        assert!(!reason.contains(&token), "never holds the token");

        let no_issuer = parse(
            |name| if name == "PDM_OIDC_ISSUER" { None } else { with_issuer(name) },
            |_| Ok(token.clone()),
        )
        .unwrap();
        let Setup::Disabled(reason) = no_issuer else {
            panic!("no issuer: the endpoint should stay off");
        };
        assert!(reason.contains("PDM_OIDC_ISSUER"), "names the variable");
        assert!(!reason.contains("PDM_OIDC_ORG"), "names only what is missing");

        let neither = parse(
            |name| if name.starts_with("PDM_OIDC") { None } else { with_issuer(name) },
            |_| Ok(token.clone()),
        )
        .unwrap();
        let Setup::Disabled(reason) = neither else {
            panic!("neither: the endpoint should stay off");
        };
        assert!(reason.contains("PDM_OIDC_ORG and PDM_OIDC_ISSUER"));
    }

    #[test]
    fn the_issuer_is_trimmed_and_kept() {
        let token = "t".repeat(40);
        let Setup::On(config) = parse(with_issuer, |_| Ok(token.clone())).unwrap() else {
            panic!("the endpoint should be on");
        };
        assert_eq!(config.issuer, "https://auth.example.test/application/o/pdm/");
    }

    #[test]
    fn a_link_that_moves_releases_only_the_old_user() {
        let old = Uuid::new_v4();
        let new = Uuid::new_v4();
        assert_eq!(released_user(Some(old), Some(new)), Some(old), "moved to another user");
        assert_eq!(released_user(Some(old), None), Some(old), "cleared");
        assert_eq!(released_user(Some(old), Some(old)), None, "not moved");
        assert_eq!(released_user(None, Some(new)), None, "no old link");
        assert_eq!(released_user(None, None), None, "no link either way");
    }

    #[test]
    fn a_delete_releases_the_linked_user_and_nothing_else() {
        let linked = Uuid::new_v4();
        assert_eq!(released_on_delete(Some(linked)), Some(linked), "the linked user is released");
        assert_eq!(released_on_delete(None), None, "an unlinked row releases no user");
    }

    #[test]
    fn a_null_active_flag_counts_as_absent() {
        assert!(active_absent(&json!({ "userName": "ann" })), "absent");
        assert!(active_absent(&json!({ "userName": "ann", "active": null })), "null is absent");
        assert!(!active_absent(&json!({ "userName": "ann", "active": false })), "false is a value");
        assert!(!active_absent(&json!({ "userName": "ann", "active": true })), "true is a value");
        let put = user_input(&json!({ "userName": "ann", "active": null })).unwrap();
        assert!(put.active, "the parser default for POST stays true, and PUT replaces it");
    }

    #[test]
    fn the_bearer_scheme_ignores_letter_case() {
        assert_eq!(bearer_token("Bearer abc"), Some("abc"));
        assert_eq!(bearer_token("bearer abc"), Some("abc"));
        assert_eq!(bearer_token("BEARER  abc "), Some("abc"));
        assert_eq!(bearer_token("Basic abc"), None, "another scheme");
        assert_eq!(bearer_token("Bearer"), None, "no token");
        assert_eq!(bearer_token("Bearerabc"), None, "no space");
    }

    #[test]
    fn the_token_compare_matches_only_the_same_text() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "ab"));
        assert!(!same_secret("", "abc"));
    }
}
