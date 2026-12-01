//! Account link rules for company sign-in (OpenID Connect).
//!
//! This module is pure: it reads no database and no
//! clock. The caller loads the facts (identity row, candidate users) and acts on the decision
//! (stores a link, writes audit rows, makes the hand-off).

use pdm_db::SsoUserFacts;
use uuid::Uuid;

/// The refusal reasons of rule D. They are the exact strings of the `#sso_error=` values.
pub const REASON_LINK_PENDING: &str = "link_pending";
pub const REASON_INACTIVE: &str = "inactive";
pub const REASON_NOT_STAFF: &str = "not_staff";
pub const REASON_PASSWORD_ACCOUNT: &str = "password_account";
pub const REASON_NO_ACCOUNT: &str = "no_account";
pub const REASON_LINK_CONFLICT: &str = "link_conflict";

/// The result of rule D.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkDecision {
    /// The identity is confirmed and the user may sign in.
    SignIn(Uuid),
    /// No identity existed. Store a confirmed identity (`confirmed_at` now, `confirmed_by`
    /// empty), write audit `user.sso_link`, then sign in.
    LinkAndSignIn(Uuid),
    /// No identity existed, and the user is an admin or a host admin. Store an identity with
    /// `confirmed_at` empty, write audit `user.sso_link_pending`, then refuse with `link_pending`.
    LinkPending(Uuid),
    /// Refuse the sign-in with this reason (one of the `REASON_*` constants).
    Refuse(&'static str),
}

/// The identity row for the provider account (issuer and subject), with the facts of its user.
#[derive(Debug, Clone)]
pub struct IdentityFacts {
    /// True when `confirmed_at` is set.
    pub confirmed: bool,
    pub user: SsoUserFacts,
}

/// A user of the organization whose email matches the token email.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub user: SsoUserFacts,
    /// True when this user already has an identity for the same issuer, with another subject
    /// (pending or confirmed).
    pub has_identity_for_issuer: bool,
}

/// Decides the sign-in under rule D.
///
/// `identity` is the row for (issuer, subject), if any. `email` is the email in the token.
/// `candidates` are the users of the organization whose email equals `email` (any kind, any
/// order). The email comparison ignores case.
pub fn decide(
    identity: Option<&IdentityFacts>,
    email: &str,
    candidates: &[Candidate],
) -> LinkDecision {
    if let Some(link) = identity {
        return decide_known_identity(link);
    }
    decide_new_link(email, candidates)
}

/// Rule D.1: an identity for this provider account exists.
fn decide_known_identity(link: &IdentityFacts) -> LinkDecision {
    if !link.confirmed {
        return LinkDecision::Refuse(REASON_LINK_PENDING);
    }
    let user = &link.user;
    if !user.active {
        return LinkDecision::Refuse(REASON_INACTIVE);
    }
    if user.kind != "staff" {
        return LinkDecision::Refuse(REASON_NOT_STAFF);
    }
    if user.sign_in == "password" {
        return LinkDecision::Refuse(REASON_PASSWORD_ACCOUNT);
    }
    LinkDecision::SignIn(user.id)
}

/// Rule D.2: no identity exists. Find the staff user with the email, then apply the checks.
fn decide_new_link(email: &str, candidates: &[Candidate]) -> LinkDecision {
    let wanted = email.to_lowercase();
    let matching: Vec<&Candidate> = candidates
        .iter()
        .filter(|candidate| candidate.user.email.to_lowercase() == wanted)
        .collect();
    // Two or more users with the same email (case-insensitive) cannot be told apart, so the
    // sign-in is refused rather than choosing one.
    if matching.len() > 1 {
        return LinkDecision::Refuse(REASON_LINK_CONFLICT);
    }
    let Some(candidate) = matching.first().copied() else {
        return LinkDecision::Refuse(REASON_NO_ACCOUNT);
    };

    let user = &candidate.user;
    if user.kind != "staff" {
        return LinkDecision::Refuse(REASON_NOT_STAFF);
    }
    if !user.active {
        return LinkDecision::Refuse(REASON_INACTIVE);
    }
    if user.sign_in == "password" {
        return LinkDecision::Refuse(REASON_PASSWORD_ACCOUNT);
    }
    if candidate.has_identity_for_issuer {
        return LinkDecision::Refuse(REASON_LINK_CONFLICT);
    }
    if user.role == "admin" || user.is_host_admin {
        return LinkDecision::LinkPending(user.id);
    }
    LinkDecision::LinkAndSignIn(user.id)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn user(kind: &str, role: &str, host_admin: bool, active: bool, sign_in: &str, email: &str) -> SsoUserFacts {
        SsoUserFacts {
            id: Uuid::new_v4(),
            email: email.to_owned(),
            kind: kind.to_owned(),
            role: role.to_owned(),
            is_host_admin: host_admin,
            active,
            sign_in: sign_in.to_owned(),
        }
    }

    fn staff(role: &str) -> SsoUserFacts {
        user("staff", role, false, true, "sso", "pat@example.com")
    }

    fn cand(user: SsoUserFacts) -> Candidate {
        Candidate {
            user,
            has_identity_for_issuer: false,
        }
    }

    fn linked(confirmed: bool, user: SsoUserFacts) -> IdentityFacts {
        IdentityFacts { confirmed, user }
    }

    // ── D.1: an identity for (issuer, subject) exists ──

    #[test]
    fn d1_pending_identity_refuses_link_pending() {
        let u = staff("admin");
        let id = linked(false, u.clone());
        let got = decide(Some(&id), "pat@example.com", &[]);
        assert_eq!(got, LinkDecision::Refuse("link_pending"));
    }

    #[test]
    fn d1_pending_identity_refuses_even_for_a_plain_user() {
        let id = linked(false, staff("editor"));
        assert_eq!(
            decide(Some(&id), "pat@example.com", &[]),
            LinkDecision::Refuse("link_pending")
        );
    }

    #[test]
    fn d1_confirmed_inactive_user_is_refused() {
        let u = user("staff", "editor", false, false, "sso", "pat@example.com");
        let id = linked(true, u);
        assert_eq!(
            decide(Some(&id), "pat@example.com", &[]),
            LinkDecision::Refuse("inactive")
        );
    }

    #[test]
    fn d1_confirmed_outside_user_is_not_staff() {
        let u = user("outside", "viewer", false, true, "password", "pat@example.com");
        let id = linked(true, u);
        assert_eq!(
            decide(Some(&id), "pat@example.com", &[]),
            LinkDecision::Refuse("not_staff")
        );
    }

    #[test]
    fn d1_confirmed_password_user_is_password_account() {
        let u = user("staff", "editor", false, true, "password", "pat@example.com");
        let id = linked(true, u);
        assert_eq!(
            decide(Some(&id), "pat@example.com", &[]),
            LinkDecision::Refuse("password_account")
        );
    }

    #[test]
    fn d1_confirmed_sso_staff_signs_in() {
        let u = staff("viewer");
        let uid = u.id;
        let id = linked(true, u);
        assert_eq!(
            decide(Some(&id), "pat@example.com", &[]),
            LinkDecision::SignIn(uid)
        );
    }

    #[test]
    fn d1_identity_wins_over_a_different_email() {
        // The email in the token does not matter after the link.
        let u = staff("viewer");
        let uid = u.id;
        let id = linked(true, u);
        assert_eq!(
            decide(Some(&id), "someone.else@example.com", &[]),
            LinkDecision::SignIn(uid)
        );
    }

    #[test]
    fn d1_inactive_is_checked_before_outside() {
        let u = user("outside", "viewer", false, false, "password", "pat@example.com");
        let id = linked(true, u);
        assert_eq!(
            decide(Some(&id), "pat@example.com", &[]),
            LinkDecision::Refuse("inactive")
        );
    }

    // ── D.2: no identity; the staff user with the email ──

    #[test]
    fn d2_no_candidate_is_no_account() {
        assert_eq!(
            decide(None, "pat@example.com", &[]),
            LinkDecision::Refuse("no_account")
        );
    }

    #[test]
    fn d2_other_email_is_no_account() {
        let candidates = [cand(staff("editor"))];
        assert_eq!(
            decide(None, "other@example.com", &candidates),
            LinkDecision::Refuse("no_account")
        );
    }

    #[test]
    fn d2_email_match_ignores_case() {
        let u = staff("editor");
        let uid = u.id;
        let candidates = [cand(u)];
        assert_eq!(
            decide(None, "PAT@Example.COM", &candidates),
            LinkDecision::LinkAndSignIn(uid)
        );
    }

    #[test]
    fn d2_candidate_email_case_does_not_matter() {
        let u = user("staff", "editor", false, true, "sso", "Pat@Example.com");
        let uid = u.id;
        let candidates = [cand(u)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::LinkAndSignIn(uid)
        );
    }

    #[test]
    fn d2_outside_candidate_is_not_staff() {
        let u = user("outside", "viewer", false, true, "password", "pat@example.com");
        let candidates = [cand(u)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::Refuse("not_staff")
        );
    }

    #[test]
    fn d2_inactive_candidate_is_inactive() {
        let u = user("staff", "editor", false, false, "sso", "pat@example.com");
        let candidates = [cand(u)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::Refuse("inactive")
        );
    }

    #[test]
    fn d2_password_candidate_is_password_account() {
        let u = user("staff", "editor", false, true, "password", "pat@example.com");
        let candidates = [cand(u)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::Refuse("password_account")
        );
    }

    #[test]
    fn d2_other_identity_for_issuer_is_link_conflict() {
        let u = staff("editor");
        let candidates = [Candidate {
            user: u,
            has_identity_for_issuer: true,
        }];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::Refuse("link_conflict")
        );
    }

    #[test]
    fn d2_pending_link_of_another_subject_is_link_conflict() {
        // A pending link that someone else made blocks the real person until an admin removes it.
        let u = staff("admin");
        let candidates = [Candidate {
            user: u,
            has_identity_for_issuer: true,
        }];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::Refuse("link_conflict")
        );
    }

    #[test]
    fn d2_admin_role_gets_a_pending_link() {
        let u = staff("admin");
        let uid = u.id;
        let candidates = [cand(u)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::LinkPending(uid)
        );
    }

    #[test]
    fn d2_host_admin_flag_gets_a_pending_link() {
        let u = user("staff", "viewer", true, true, "sso", "pat@example.com");
        let uid = u.id;
        let candidates = [cand(u)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::LinkPending(uid)
        );
    }

    #[test]
    fn d2_editor_links_at_once() {
        let u = staff("editor");
        let uid = u.id;
        let candidates = [cand(u)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::LinkAndSignIn(uid)
        );
    }

    #[test]
    fn d2_operator_and_viewer_link_at_once() {
        for role in ["operator", "viewer"] {
            let u = staff(role);
            let uid = u.id;
            let candidates = [cand(u)];
            assert_eq!(
                decide(None, "pat@example.com", &candidates),
                LinkDecision::LinkAndSignIn(uid),
                "role {role}"
            );
        }
    }

    #[test]
    fn d2_link_conflict_is_checked_before_admin() {
        let u = staff("admin");
        let candidates = [Candidate {
            user: u,
            has_identity_for_issuer: true,
        }];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::Refuse("link_conflict")
        );
    }

    #[test]
    fn d2_two_matches_with_one_staff_is_link_conflict() {
        let outside = user("outside", "viewer", false, true, "password", "pat@example.com");
        let inside = staff("editor");
        let candidates = [cand(outside), cand(inside)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::Refuse("link_conflict")
        );
    }

    #[test]
    fn d2_two_staff_matches_differing_in_case_are_link_conflict() {
        let first = user("staff", "editor", false, true, "sso", "Pat@Example.com");
        let second = user("staff", "viewer", false, true, "sso", "pat@example.com");
        let candidates = [cand(first), cand(second)];
        assert_eq!(
            decide(None, "PAT@example.com", &candidates),
            LinkDecision::Refuse("link_conflict")
        );
    }

    #[test]
    fn d2_outside_match_alone_is_not_staff_even_if_listed_second() {
        let other = user("staff", "editor", false, true, "sso", "other@example.com");
        let outside = user("outside", "viewer", false, true, "password", "pat@example.com");
        let candidates = [cand(other), cand(outside)];
        assert_eq!(
            decide(None, "pat@example.com", &candidates),
            LinkDecision::Refuse("not_staff")
        );
    }
}
