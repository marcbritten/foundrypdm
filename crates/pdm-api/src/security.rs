//! Sign-in throttling and the client's address.
//!
//! Failed password checks are counted in two ways:
//! - **Per account.** Each attempt takes the account's slot before its password is checked. The
//!   slot is taken in one database transaction, so attempts sent at the same time take turns. After
//!   `free_attempts` consecutive failures (5), the next attempt waits `base_wait` (30 s). Each
//!   further failure doubles the wait, up to `max_wait` (1 hour). At `max_failures` consecutive
//!   failures (100), sign-in is held until an administrator clears it or sets a new password. A
//!   successful sign-in clears the count under the key it used. A count left alone for a day
//!   starts again.
//! - **Per client address.** After `ip_failures` failures within `ip_window`, the address waits.
//!   This limits one source that tries many accounts. 0 turns the limit off.
//!
//! An account can be reached by two keys: the one with no organization, and the one for its own
//! organization. A request that names no organization, for an email in two organizations, gets
//! upstream's answer that the email exists in several organizations. That answer comes before the
//! password is checked, and the attempt still uses the no-organization key's slot.
//!
//! The address is the connection's. With `trust_proxy`, it is the last `X-Forwarded-For` entry,
//! the one the proxy in front of the server added. Without `trust_proxy`, every client behind a
//! proxy shares the proxy's address.
//!
//! An unknown account gets the same answer, the same password-hashing work and the same counting
//! as a known one. A username over 320 bytes is refused as a wrong password before any lookup.
//!
//! Settings are read from the environment when the server starts:
//! `PDM_LOGIN_FREE_ATTEMPTS` (5), `PDM_LOGIN_BASE_WAIT_SECS` (30), `PDM_LOGIN_MAX_WAIT_SECS`
//! (3600), `PDM_LOGIN_MAX_FAILURES` (100), `PDM_LOGIN_IP_FAILURES` (100, 0 off),
//! `PDM_LOGIN_IP_WINDOW_SECS` (900) and `PDM_TRUST_PROXY` (off). Failed password-link tries
//! count against the address on their own counter, with the same thresholds. The password links (see
//! `routes`) work for `PDM_INVITE_LINK_HOURS` (72) and `PDM_RESET_LINK_MINUTES` (60). Failed
//! company sign-in collects count on their own address counter too (`sso-ip:`), so they cannot lock
//! password sign-in. A company sign-in clears no counter.
//! The password rules and what a new password ends are read by `pdm_core::PasswordSettings`
//! (`PDM_PASSWORD_MIN_LENGTH`, `PDM_PASSWORD_REFUSE_COMMON` and `PDM_PASSWORD_ENDS_SESSIONS`).

use crate::error::AppError;
use crate::state::AppState;
use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use chrono::{DateTime, Duration, Utc};
use pdm_core::PdmError;
use std::net::SocketAddr;
use std::sync::OnceLock;

/// The longest username looked up. A longer one is a failed sign-in at once.
pub const MAX_USERNAME_BYTES: usize = 320;

/// The longest organization name a sign-in may name. A longer one is refused as an over-long
/// username is.
pub const MAX_ORG_NAME_BYTES: usize = 200;

/// The server's sign-in throttle rules, from its settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthPolicy {
    pub free_attempts: i32,
    pub base_wait_secs: i64,
    pub max_wait_secs: i64,
    pub max_failures: i32,
    pub ip_failures: i32,
    pub ip_window_secs: i64,
    pub trust_proxy: bool,
    /// How long an invitation's password link works, in hours (`PDM_INVITE_LINK_HOURS`).
    pub invite_link_hours: i64,
    /// How long a new-password link that an administrator sends works, in minutes
    /// (`PDM_RESET_LINK_MINUTES`).
    pub reset_link_minutes: i64,
    /// The password rules and the session effect of a new password (`PDM_PASSWORD_*`).
    pub password: pdm_core::PasswordSettings,
}

impl Default for AuthPolicy {
    fn default() -> Self {
        AuthPolicy {
            free_attempts: 5,
            base_wait_secs: 30,
            max_wait_secs: 3600,
            max_failures: 100,
            ip_failures: 100,
            ip_window_secs: 900,
            trust_proxy: false,
            invite_link_hours: 72,
            reset_link_minutes: 60,
            password: pdm_core::PasswordSettings {
                rules: pdm_core::PasswordRules::default(),
                ends_sessions: false,
            },
        }
    }
}

impl AuthPolicy {
    /// Read the settings from the environment.
    pub fn from_env() -> AuthPolicy {
        let (password, warning) = pdm_core::PasswordSettings::from_env();
        if let Some(warning) = warning {
            tracing::warn!("{warning}");
        }
        AuthPolicy {
            password,
            ..Self::from_vars(|k| std::env::var(k).ok())
        }
    }

    /// A value that is missing, not a number, or below its minimum keeps the default. A typo must
    /// not switch the throttle off, except where 0 is a stated choice (`PDM_LOGIN_IP_FAILURES`).
    fn from_vars(get: impl Fn(&str) -> Option<String>) -> AuthPolicy {
        let d = AuthPolicy::default();
        let read = |key: &str, min: i64, default: i64| -> i64 {
            get(key)
                .and_then(|v| v.trim().parse::<i64>().ok())
                .filter(|n| *n >= min)
                .unwrap_or(default)
        };
        let as_i32 = |n: i64, default: i32| i32::try_from(n).unwrap_or(default);
        AuthPolicy {
            free_attempts: as_i32(read("PDM_LOGIN_FREE_ATTEMPTS", 1, i64::from(d.free_attempts)), d.free_attempts),
            base_wait_secs: read("PDM_LOGIN_BASE_WAIT_SECS", 1, d.base_wait_secs),
            max_wait_secs: read("PDM_LOGIN_MAX_WAIT_SECS", 1, d.max_wait_secs),
            max_failures: as_i32(read("PDM_LOGIN_MAX_FAILURES", 1, i64::from(d.max_failures)), d.max_failures),
            ip_failures: as_i32(read("PDM_LOGIN_IP_FAILURES", 0, i64::from(d.ip_failures)), d.ip_failures),
            ip_window_secs: read("PDM_LOGIN_IP_WINDOW_SECS", 1, d.ip_window_secs),
            trust_proxy: get("PDM_TRUST_PROXY").is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes")),
            // The upper bounds keep the link's expiry date inside what chrono can add.
            invite_link_hours: read("PDM_INVITE_LINK_HOURS", 1, d.invite_link_hours).min(24 * 30),
            reset_link_minutes: read("PDM_RESET_LINK_MINUTES", 1, d.reset_link_minutes).min(24 * 60),
            password: pdm_core::PasswordSettings::from_vars(&get).0,
        }
    }

    /// How long an account waits after `failures` consecutive failures. None below the free
    /// attempts. The wait doubles with each failure and stops at `max_wait_secs`.
    pub fn account_wait_secs(&self, failures: i32) -> Option<i64> {
        if failures < self.free_attempts {
            return None;
        }
        let doublings = u32::try_from(failures - self.free_attempts).unwrap_or(u32::MAX).min(32);
        Some(self.base_wait_secs.saturating_mul(1_i64 << doublings.min(40)).min(self.max_wait_secs))
    }
}

/// The client's address, set on every request (see [`client_ip_layer`]).
#[derive(Clone, Debug, Default)]
pub struct ClientIp(pub Option<String>);

/// The `X-Forwarded-For` header lines joined with commas, as one list. None when there is no
/// usable value.
pub fn forwarded_for_value<'a>(lines: impl Iterator<Item = &'a str>) -> Option<String> {
    let joined = lines.collect::<Vec<_>>().join(",");
    (!joined.trim().is_empty()).then_some(joined)
}

/// The address a request is counted against. With `trust_proxy`, the last `X-Forwarded-For` entry
/// wins when it is a usable address (earlier entries came from the client). Otherwise the peer's
/// address is used.
pub fn client_address(peer: Option<&str>, forwarded_for: Option<&str>, trust_proxy: bool) -> Option<String> {
    let forwarded = trust_proxy
        .then(|| forwarded_for?.rsplit(',').next())
        .flatten()
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 64)
        .map(str::to_string);
    forwarded.or_else(|| peer.map(str::to_string))
}

/// Record the client's address on the request (see [`client_address`]). Every
/// `X-Forwarded-For` header line counts, so a proxy that adds its own line still works.
pub async fn client_ip_layer(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string());
    let forwarded = forwarded_for_value(
        req.headers()
            .get_all("x-forwarded-for")
            .iter()
            .filter_map(|v| v.to_str().ok()),
    );
    let ip = client_address(peer.as_deref(), forwarded.as_deref(), state.auth.trust_proxy);
    req.extensions_mut().insert(ClientIp(ip));
    next.run(req).await
}

pub fn ip_key(ip: &ClientIp) -> Option<String> {
    ip.0.as_ref().map(|a| format!("ip:{a}"))
}

/// The key for failed password-link tries from an address. It has its own counter, apart from the
/// sign-in counter ([`ip_key`]), so bad links can't lock sign-in for others behind the address.
/// The thresholds are the same.
pub fn link_ip_key(ip: &ClientIp) -> Option<String> {
    ip.0.as_ref().map(|a| format!("link-ip:{a}"))
}

/// The key for failed company sign-in collects from an address. It has its own counter, apart
/// from the sign-in counter ([`ip_key`]), so failed company sign-ins can't lock password sign-in
/// for others behind the address. The thresholds are the same.
pub fn sso_ip_key(ip: &ClientIp) -> Option<String> {
    ip.0.as_ref().map(|a| format!("sso-ip:{a}"))
}

/// The key for failed leaver-sync (SCIM) token checks from an address. It has its own counter, so
/// a misconfigured provider cannot lock password sign-in for others behind the address.
pub fn scim_ip_key(ip: &ClientIp) -> Option<String> {
    ip.0.as_ref().map(|a| format!("scim-ip:{a}"))
}

/// The key for failed mailbox connect callbacks and collects from an address. It has its own
/// counter, so a bad connect cannot lock sign-in for others behind the address.
pub fn mail_oauth_ip_key(ip: &ClientIp) -> Option<String> {
    ip.0.as_ref().map(|a| format!("mailauth-ip:{a}"))
}

/// The key for device sign-in starts from an address. Every start counts on this counter, with the
/// same limits as failed sign-ins from one address. It has its own counter, so starts from a
/// desktop client cannot lock password sign-in for others behind the address.
pub fn device_ip_key(ip: &ClientIp) -> Option<String> {
    ip.0.as_ref().map(|a| format!("device-ip:{a}"))
}

/// A hash to check a password against when there is no usable account, so the work and the time
/// are the same as for a real account.
pub fn dummy_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| pdm_db::hash_password("no account has this password, it is only for timing").unwrap_or_default())
}

fn wait_text(secs: i64) -> String {
    match secs {
        ..=1 => "1 second".to_string(),
        2..90 => format!("{secs} seconds"),
        _ => format!("{} minutes", (secs + 59) / 60),
    }
}

/// The answer for an account that must wait or is held.
fn held_error() -> AppError {
    AppError(PdmError::TooManyRequests {
        retry_after_secs: 3600,
        message: "sign-in is held after too many failed attempts. An administrator can clear the hold, or set a new password.".into(),
    })
}

fn waiting_error(secs: i64) -> AppError {
    AppError(PdmError::TooManyRequests {
        retry_after_secs: secs,
        message: format!("too many failed sign-ins. Try again in {}.", wait_text(secs)),
    })
}

/// Refuse when the address is waiting now (a read only, no count).
pub async fn check_ip_locked(state: &AppState, ip: Option<&str>) -> Result<(), AppError> {
    let Some(key) = ip else { return Ok(()) };
    let now = Utc::now();
    if let Some(row) = pdm_db::sign_in_failures(&state.pool, key).await?
        && let Some(until) = row.locked_until.filter(|u| *u > now)
    {
        return Err(waiting_error((until - now).num_seconds().max(1)));
    }
    Ok(())
}

/// What a failed password check led to.
#[derive(Debug, PartialEq, Eq)]
pub enum FailureOutcome {
    Counted,
    Locked { secs: i64, failures: i32 },
    Held { failures: i32 },
}

/// Count a failed attempt against the address only (no account to count it on).
pub async fn note_ip_failure(state: &AppState, ip: Option<&str>) -> Result<(), AppError> {
    let p = &state.auth;
    if let Some(ip) = ip
        && p.ip_failures > 0
    {
        let now = Utc::now();
        let (count, first) =
            pdm_db::bump_sign_in_failures(&state.pool, ip, None, Some(now - Duration::seconds(p.ip_window_secs))).await?;
        let until = (count >= p.ip_failures).then(|| first + Duration::seconds(p.ip_window_secs));
        pdm_db::set_sign_in_lock(&state.pool, ip, until, false).await?;
    }
    Ok(())
}

/// The wait and the hold that a failure starts, when it is the `failures`th consecutive failure.
/// The wait counts from `now`.
pub fn plan_failure(policy: &AuthPolicy, now: DateTime<Utc>, failures: i32) -> (Option<DateTime<Utc>>, bool) {
    let wait = policy.account_wait_secs(failures);
    (wait.map(|s| now + Duration::seconds(s)), failures >= policy.max_failures)
}

/// Take the account's slot before its password is checked. The answer is refused with 429 when
/// the account waits or is held. Otherwise it describes what this attempt sets if it fails: the
/// count, and any wait or hold that the failure starts.
pub async fn take_slot(state: &AppState, key: &str) -> Result<FailureOutcome, AppError> {
    let policy = state.auth.clone();
    let now = Utc::now();
    let slot = pdm_db::take_sign_in_slot(&state.pool, key, now - Duration::days(1), move |failures| {
        plan_failure(&policy, now, failures)
    })
    .await?;
    match slot {
        pdm_db::SignInSlot::Waiting { until } => Err(waiting_error((until - Utc::now()).num_seconds().max(1))),
        pdm_db::SignInSlot::Held => Err(held_error()),
        pdm_db::SignInSlot::Granted { failures, held: true, .. } => Ok(FailureOutcome::Held { failures }),
        pdm_db::SignInSlot::Granted { failures, locked_until: Some(until), .. } => Ok(FailureOutcome::Locked {
            secs: (until - Utc::now()).num_seconds().max(1),
            failures,
        }),
        pdm_db::SignInSlot::Granted { .. } => Ok(FailureOutcome::Counted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(vars: &[(&str, &str)]) -> AuthPolicy {
        AuthPolicy::from_vars(|k| vars.iter().find(|(name, _)| *name == k).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn the_account_wait_doubles_from_the_first_lock_up_to_the_most() {
        let p = AuthPolicy::default();
        let waits: Vec<Option<i64>> = (1..=13).map(|f| p.account_wait_secs(f)).collect();
        assert_eq!(&waits[..4], &[None, None, None, None], "4 failures cost nothing");
        assert_eq!(waits[4], Some(30), "after 5, the next attempt waits 30 s");
        assert_eq!(waits[5], Some(60));
        assert_eq!(waits[6], Some(120));
        assert_eq!(waits[11], Some(3600), "capped at an hour");
        assert_eq!(p.account_wait_secs(99), Some(3600));
        assert_eq!(p.account_wait_secs(i32::MAX), Some(3600), "no overflow");
    }

    #[test]
    fn the_settings_default_and_take_valid_values() {
        assert_eq!(policy(&[]), AuthPolicy::default());
        let p = policy(&[
            ("PDM_LOGIN_FREE_ATTEMPTS", "3"),
            ("PDM_LOGIN_BASE_WAIT_SECS", "10"),
            ("PDM_LOGIN_MAX_WAIT_SECS", "600"),
            ("PDM_LOGIN_MAX_FAILURES", "20"),
            ("PDM_LOGIN_IP_FAILURES", "0"),
            ("PDM_LOGIN_IP_WINDOW_SECS", "60"),
            ("PDM_TRUST_PROXY", " yes "),
        ]);
        assert_eq!(p.free_attempts, 3);
        assert_eq!(p.base_wait_secs, 10);
        assert_eq!(p.max_wait_secs, 600);
        assert_eq!(p.max_failures, 20);
        assert_eq!(p.ip_failures, 0, "0 turns the address limit off");
        assert_eq!(p.ip_window_secs, 60);
        assert!(p.trust_proxy);
    }

    #[test]
    fn link_tries_have_their_own_address_key() {
        let ip = ClientIp(Some("203.0.113.7".into()));
        assert_eq!(ip_key(&ip).as_deref(), Some("ip:203.0.113.7"));
        assert_eq!(link_ip_key(&ip).as_deref(), Some("link-ip:203.0.113.7"));
        assert_ne!(ip_key(&ip), link_ip_key(&ip));
        assert_eq!(link_ip_key(&ClientIp(None)), None);
    }

    #[test]
    fn leaver_sync_tries_have_their_own_address_key() {
        let ip = ClientIp(Some("203.0.113.7".into()));
        assert_eq!(scim_ip_key(&ip).as_deref(), Some("scim-ip:203.0.113.7"));
        assert_ne!(ip_key(&ip), scim_ip_key(&ip));
        assert_ne!(sso_ip_key(&ip), scim_ip_key(&ip));
        assert_eq!(scim_ip_key(&ClientIp(None)), None);
    }

    #[test]
    fn company_sign_in_collects_have_their_own_address_key() {
        let ip = ClientIp(Some("203.0.113.7".into()));
        assert_eq!(sso_ip_key(&ip).as_deref(), Some("sso-ip:203.0.113.7"));
        assert_ne!(sso_ip_key(&ip), ip_key(&ip));
        assert_ne!(sso_ip_key(&ip), link_ip_key(&ip));
        assert_eq!(sso_ip_key(&ClientIp(None)), None);
    }

    #[test]
    fn the_link_lifetimes_default_and_take_valid_values() {
        let d = AuthPolicy::default();
        assert_eq!((d.invite_link_hours, d.reset_link_minutes), (72, 60));
        let p = policy(&[("PDM_INVITE_LINK_HOURS", " 24 "), ("PDM_RESET_LINK_MINUTES", "15")]);
        assert_eq!((p.invite_link_hours, p.reset_link_minutes), (24, 15));
    }

    #[test]
    fn a_typo_in_a_link_lifetime_keeps_the_default_and_a_huge_one_is_capped() {
        let p = policy(&[("PDM_INVITE_LINK_HOURS", "soon"), ("PDM_RESET_LINK_MINUTES", "0")]);
        assert_eq!((p.invite_link_hours, p.reset_link_minutes), (72, 60));
        let p = policy(&[("PDM_INVITE_LINK_HOURS", "9999999999999999"), ("PDM_RESET_LINK_MINUTES", "99999")]);
        assert_eq!((p.invite_link_hours, p.reset_link_minutes), (24 * 30, 24 * 60));
    }

    #[test]
    fn a_typo_keeps_the_default_and_never_switches_the_throttle_off() {
        let d = AuthPolicy::default();
        let p = policy(&[
            ("PDM_LOGIN_FREE_ATTEMPTS", "0"),
            ("PDM_LOGIN_MAX_FAILURES", "many"),
            ("PDM_LOGIN_IP_FAILURES", "-1"),
            ("PDM_LOGIN_MAX_WAIT_SECS", "0"),
            ("PDM_TRUST_PROXY", "on"),
        ]);
        assert_eq!(p.free_attempts, d.free_attempts);
        assert_eq!(p.max_failures, d.max_failures);
        assert_eq!(p.ip_failures, d.ip_failures);
        assert_eq!(p.max_wait_secs, d.max_wait_secs);
        assert!(!p.trust_proxy, "only 1, true or yes turn the proxy rule on");
    }

    #[test]
    fn the_address_is_the_peer_unless_a_proxy_is_trusted() {
        let spoofed = Some("198.51.100.9, 203.0.113.7");
        assert_eq!(client_address(Some("10.0.0.5"), spoofed, false).as_deref(), Some("10.0.0.5"));
        assert_eq!(client_address(Some("10.0.0.5"), spoofed, true).as_deref(), Some("203.0.113.7"), "last entry");
        assert_eq!(client_address(Some("10.0.0.5"), None, true).as_deref(), Some("10.0.0.5"), "no header");
        assert_eq!(client_address(Some("10.0.0.5"), Some("203.0.113.7,  "), true).as_deref(), Some("10.0.0.5"), "blank last entry");
        assert_eq!(client_address(Some("10.0.0.5"), Some(&"x".repeat(65)), true).as_deref(), Some("10.0.0.5"), "over 64 bytes");
        assert_eq!(client_address(None, None, true), None, "no peer and no header");
    }

    #[test]
    fn ip_keys_carry_the_address() {
        assert_eq!(ip_key(&ClientIp(Some("10.0.0.7".into()))).as_deref(), Some("ip:10.0.0.7"));
        assert_eq!(mail_oauth_ip_key(&ClientIp(Some("10.0.0.7".into()))).as_deref(), Some("mailauth-ip:10.0.0.7"));
        assert_eq!(ip_key(&ClientIp(None)), None);
    }

    #[test]
    fn device_sign_in_starts_have_their_own_address_key() {
        let ip = ClientIp(Some("203.0.113.7".into()));
        assert_eq!(device_ip_key(&ip).as_deref(), Some("device-ip:203.0.113.7"));
        assert_ne!(device_ip_key(&ip), ip_key(&ip));
        assert_ne!(device_ip_key(&ip), sso_ip_key(&ip));
        assert_eq!(device_ip_key(&ClientIp(None)), None);
    }

    #[test]
    fn the_account_keys_use_only_what_the_request_states() {
        use pdm_db::{sign_in_key, sign_in_key_org_name};
        let org = uuid::Uuid::nil();
        assert_eq!(sign_in_key(" Floor@Scratch.test ", None), "account:floor@scratch.test");
        assert_eq!(
            sign_in_key(" Floor@Scratch.test ", Some(org)),
            "account:00000000-0000-0000-0000-000000000000:floor@scratch.test"
        );
        assert_eq!(sign_in_key_org_name(" Floor@Scratch.test ", "Acme Shop"), "account:name:Acme Shop:floor@scratch.test");
    }

    #[test]
    fn a_failure_plan_waits_and_holds_by_count() {
        let p = AuthPolicy::default();
        let now = Utc::now();
        assert_eq!(plan_failure(&p, now, 4), (None, false), "the free attempts wait for nothing");
        assert_eq!(plan_failure(&p, now, 5).0, Some(now + Duration::seconds(30)), "the fifth failure waits 30 s");
        assert_eq!(plan_failure(&p, now, 6).0, Some(now + Duration::seconds(60)));
        assert_eq!(plan_failure(&p, now, 99), (Some(now + Duration::seconds(3600)), false));
        assert!(!plan_failure(&p, now, 99).1, "under the hold line");
        assert!(plan_failure(&p, now, 100).1, "the hundredth failure holds");
    }

    #[test]
    fn the_forwarded_lines_join_into_one_list_and_the_last_entry_counts() {
        assert_eq!(forwarded_for_value(std::iter::empty()), None);
        assert_eq!(forwarded_for_value(["  "].into_iter()), None);
        let joined = forwarded_for_value(["198.51.100.9, 203.0.113.7", "192.0.2.4"].into_iter());
        assert_eq!(joined.as_deref(), Some("198.51.100.9, 203.0.113.7,192.0.2.4"));
        assert_eq!(client_address(Some("10.0.0.5"), joined.as_deref(), true).as_deref(), Some("192.0.2.4"));
        let one_line = forwarded_for_value(["203.0.113.7"].into_iter());
        assert_eq!(client_address(Some("10.0.0.5"), one_line.as_deref(), true).as_deref(), Some("203.0.113.7"));
    }
}
