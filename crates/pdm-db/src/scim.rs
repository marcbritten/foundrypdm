//! Leaver sync (SCIM): the mirror rows, the link rows and the active rule.
//!
//! Every query is scoped to one organization and binds its values. The link rules, the answers
//! and the audit rows are in pdm-api (`scim`).

use chrono::{DateTime, Utc};
use pdm_core::PdmError;
use sqlx::PgPool;
use uuid::Uuid;

/// SQLSTATE of a unique violation.
const UNIQUE_VIOLATION: &str = "23505";

fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error().and_then(|db| db.code()).is_some_and(|c| c == UNIQUE_VIOLATION)
}

/// A unique violation becomes `None` (the caller answers 409). Every other error stays an error.
fn unique_as_none<T>(result: Result<Option<T>, sqlx::Error>) -> Result<Option<T>, PdmError> {
    match result {
        Ok(row) => Ok(row),
        Err(err) if is_unique_violation(&err) => Ok(None),
        Err(err) => Err(PdmError::Db(err)),
    }
}

/// A user that the provider sent over SCIM. `linked_user_id` is the PDM user it links to.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScimUser {
    pub id: Uuid,
    pub org_id: Uuid,
    pub external_id: Option<String>,
    pub user_name: String,
    /// The primary email, if the provider sent one.
    pub email: Option<String>,
    pub active: bool,
    pub linked_user_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The values of a user row for an insert or a replace.
#[derive(Debug, Clone, Copy)]
pub struct ScimUserValues<'a> {
    pub external_id: Option<&'a str>,
    pub user_name: &'a str,
    pub email: Option<&'a str>,
    pub active: bool,
}

/// A group that the provider sent over SCIM. `members` is a JSON array of
/// `{"value": <SCIM user id>}`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScimGroup {
    pub id: Uuid,
    pub org_id: Uuid,
    pub display_name: String,
    pub members: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A PDM user that a mirror row may link to, with the facts the link rules test.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct ScimLinkCandidate {
    pub user_id: Uuid,
    /// True for a staff user (not an outside account).
    pub staff: bool,
    /// True when the user signs in through the company sign-in.
    pub sso: bool,
    /// True when another mirror row of the organization already links to the user.
    pub linked_elsewhere: bool,
    /// True when the user has a confirmed identity under the configured issuer. An email match
    /// never links such a user. Always false for an identity candidate.
    pub has_identity: bool,
}

/// What the active rule did to a user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScimDeactivation {
    /// True when the user was active and SCIM turned it off now.
    pub changed: bool,
    /// The API tokens of the user that were deleted (web and agent tokens).
    pub tokens_removed: u64,
    /// The unused password links of the user that were deleted.
    pub links_voided: u64,
}

/// An active company sign-in user with no linked mirror row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ScimUncoveredUser {
    pub id: Uuid,
    pub email: String,
    pub display_name: String,
}

/// What a group PATCH did. `Refused` carries the caller's reason.
#[derive(Debug)]
pub enum GroupPatch<E> {
    NotFound,
    Refused(E),
    /// The new displayName is used by another group of the organization.
    Clash,
    Updated(ScimGroup),
}

/// Stores a mirror row. `None` when the organization already has this userName or externalId.
pub async fn insert_scim_user(
    pool: &PgPool,
    org_id: Uuid,
    values: &ScimUserValues<'_>,
) -> Result<Option<ScimUser>, PdmError> {
    let result = sqlx::query_as::<_, ScimUser>(
        "INSERT INTO scim_users (org_id, external_id, user_name, email, active)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id, org_id, external_id, user_name, email, active, linked_user_id, created_at, updated_at",
    )
    .bind(org_id)
    .bind(values.external_id)
    .bind(values.user_name)
    .bind(values.email)
    .bind(values.active)
    .fetch_optional(pool)
    .await;
    unique_as_none(result)
}

/// One mirror row of the organization, by its SCIM id.
pub async fn get_scim_user(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Option<ScimUser>, PdmError> {
    sqlx::query_as::<_, ScimUser>(
        "SELECT id, org_id, external_id, user_name, email, active, linked_user_id, created_at, updated_at
           FROM scim_users WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The number of mirror rows of the organization, with an optional userName (letter case does not count).
pub async fn count_scim_users(pool: &PgPool, org_id: Uuid, user_name: Option<&str>) -> Result<i64, PdmError> {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM scim_users
          WHERE org_id = $1 AND ($2::text IS NULL OR lower(user_name) = lower($2::text))",
    )
    .bind(org_id)
    .bind(user_name)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// One page of the organization's mirror rows, with an optional userName filter.
pub async fn list_scim_users(
    pool: &PgPool,
    org_id: Uuid,
    user_name: Option<&str>,
    offset: i64,
    limit: i64,
) -> Result<Vec<ScimUser>, PdmError> {
    sqlx::query_as::<_, ScimUser>(
        "SELECT id, org_id, external_id, user_name, email, active, linked_user_id, created_at, updated_at
           FROM scim_users
          WHERE org_id = $1 AND ($2::text IS NULL OR lower(user_name) = lower($2::text))
          ORDER BY lower(user_name), id
          OFFSET $3 LIMIT $4",
    )
    .bind(org_id)
    .bind(user_name)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Every mirror row of the organization with no linked PDM user, oldest first. The rows carry their
/// email and externalId for the link rules and the admin view.
pub async fn list_unlinked_scim_users(pool: &PgPool, org_id: Uuid) -> Result<Vec<ScimUser>, PdmError> {
    sqlx::query_as::<_, ScimUser>(
        "SELECT id, org_id, external_id, user_name, email, active, linked_user_id, created_at, updated_at
           FROM scim_users
          WHERE org_id = $1 AND linked_user_id IS NULL
          ORDER BY created_at, id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Replaces the userName, externalId, email and active flag of a mirror row. `None` when the row is
/// not in the organization or the new values clash with another row (the caller checks existence first).
pub async fn replace_scim_user(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    values: &ScimUserValues<'_>,
) -> Result<Option<ScimUser>, PdmError> {
    let result = sqlx::query_as::<_, ScimUser>(
        "UPDATE scim_users
            SET external_id = $3, user_name = $4, email = $5, active = $6, updated_at = now()
          WHERE id = $1 AND org_id = $2
         RETURNING id, org_id, external_id, user_name, email, active, linked_user_id, created_at, updated_at",
    )
    .bind(id)
    .bind(org_id)
    .bind(values.external_id)
    .bind(values.user_name)
    .bind(values.email)
    .bind(values.active)
    .fetch_optional(pool)
    .await;
    unique_as_none(result)
}

/// Sets the PDM user a mirror row links to, or clears the link when `user` is None. Returns false
/// when the row is not in the organization, or when another row already links to that user (the
/// partial unique index). A false answer leaves the row as it was.
pub async fn set_scim_user_link(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    user: Option<Uuid>,
) -> Result<bool, PdmError> {
    let result = sqlx::query(
        "UPDATE scim_users SET linked_user_id = $3, updated_at = now()
          WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org_id)
    .bind(user)
    .execute(pool)
    .await;
    match result {
        Ok(done) => Ok(done.rows_affected() > 0),
        Err(err) if is_unique_violation(&err) => Ok(false),
        Err(err) => Err(PdmError::Db(err)),
    }
}

/// Deletes a mirror row. Returns false when the row is not in the organization.
pub async fn delete_scim_user(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<bool, PdmError> {
    let done = sqlx::query("DELETE FROM scim_users WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// The candidate for a confirmed identity of `(issuer, subject)` in the organization.
/// `None` when no confirmed identity exists or its user is outside the organization.
pub async fn find_scim_identity_candidate(
    pool: &PgPool,
    org_id: Uuid,
    issuer: &str,
    subject: &str,
    row_id: Uuid,
) -> Result<Option<ScimLinkCandidate>, PdmError> {
    sqlx::query_as::<_, ScimLinkCandidate>(
        "SELECT u.id AS user_id,
                (u.kind = 'staff') AS staff,
                (u.sign_in = 'sso') AS sso,
                EXISTS (SELECT 1 FROM scim_users s WHERE s.linked_user_id = u.id AND s.id <> $4) AS linked_elsewhere,
                false AS has_identity
           FROM user_identities i
           JOIN users u ON u.id = i.user_id
          WHERE i.issuer = $1 AND i.subject = $2 AND i.confirmed_at IS NOT NULL AND u.org_id = $3",
    )
    .bind(issuer)
    .bind(subject)
    .bind(org_id)
    .bind(row_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The users of the organization whose email equals `email` (case-insensitive), of any kind and
/// sign-in method. `issuer` is the configured issuer, if any: a user with a confirmed identity under
/// it is flagged `has_identity`. Without an issuer, a confirmed identity under any issuer flags the
/// user. An email never links such a user.
pub async fn find_scim_email_candidates(
    pool: &PgPool,
    org_id: Uuid,
    email: &str,
    row_id: Uuid,
    issuer: Option<&str>,
) -> Result<Vec<ScimLinkCandidate>, PdmError> {
    sqlx::query_as::<_, ScimLinkCandidate>(
        "SELECT u.id AS user_id,
                (u.kind = 'staff') AS staff,
                (u.sign_in = 'sso') AS sso,
                EXISTS (SELECT 1 FROM scim_users s WHERE s.linked_user_id = u.id AND s.id <> $3) AS linked_elsewhere,
                EXISTS (
                    SELECT 1 FROM user_identities i
                     WHERE i.user_id = u.id AND i.confirmed_at IS NOT NULL
                       AND ($4::text IS NULL OR i.issuer = $4::text)
                ) AS has_identity
           FROM users u
          WHERE u.org_id = $1 AND lower(u.email) = lower($2)
          ORDER BY u.created_at, u.id",
    )
    .bind(org_id)
    .bind(email)
    .bind(row_id)
    .bind(issuer)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Turns off a company sign-in user of the organization, in one transaction: sets
/// `active = false` and `disabled_by = 'scim'` unless the user is already off. It deletes every
/// API token of the user, and every unused password link of the user. `None` when the user is not a company sign-in user of the organization.
pub async fn scim_deactivate_sso_user(
    pool: &PgPool,
    org_id: Uuid,
    user_id: Uuid,
) -> Result<Option<ScimDeactivation>, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let was_active = sqlx::query_scalar::<_, bool>(
        "SELECT active FROM users WHERE id = $1 AND org_id = $2 AND sign_in = 'sso' AND kind = 'staff' FOR UPDATE",
    )
    .bind(user_id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some(was_active) = was_active else {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(None);
    };
    if was_active {
        sqlx::query("UPDATE users SET active = false, disabled_by = 'scim' WHERE id = $1")
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(PdmError::Db)?;
    }
    let tokens_removed = sqlx::query("DELETE FROM api_tokens WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .rows_affected();
    // A disabled user keeps no unused password link, so a link cannot set a password for it later.
    let links_voided = sqlx::query("DELETE FROM password_links WHERE user_id = $1 AND used_at IS NULL")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(PdmError::Db)?
        .rows_affected();
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(Some(ScimDeactivation { changed: was_active, tokens_removed, links_voided }))
}

/// Drops every mirror-row link to a user, inside the caller's transaction. Used when the user stops
/// being a company sign-in staff account (its kind becomes outside, or its sign-in method changes).
pub(crate) async fn clear_links_to_user(conn: &mut sqlx::PgConnection, user_id: Uuid) -> Result<u64, PdmError> {
    let done = sqlx::query("UPDATE scim_users SET linked_user_id = NULL, updated_at = now() WHERE linked_user_id = $1")
        .bind(user_id)
        .execute(conn)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected())
}

/// Clears the SCIM off flag of a company sign-in user when a link moves off it. The user stays off:
/// only an admin turns it on again. Returns false when the flag was not set. The flag is kept
/// for an admin's turn-off (`disabled_by = 'admin'`).
pub async fn scim_release_user(pool: &PgPool, org_id: Uuid, user_id: Uuid) -> Result<bool, PdmError> {
    let done = sqlx::query(
        "UPDATE users SET disabled_by = NULL
          WHERE id = $1 AND org_id = $2 AND disabled_by = 'scim'",
    )
    .bind(user_id)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// Turns a company sign-in user back on, only when SCIM turned it off. Returns false when
/// nothing changed: the user is on, an admin turned it off, or it is not a company sign-in user.
pub async fn scim_activate_sso_user(pool: &PgPool, org_id: Uuid, user_id: Uuid) -> Result<bool, PdmError> {
    let done = sqlx::query(
        "UPDATE users SET active = true, disabled_by = NULL
          WHERE id = $1 AND org_id = $2 AND sign_in = 'sso' AND kind = 'staff'
            AND active = false AND disabled_by = 'scim'",
    )
    .bind(user_id)
    .bind(org_id)
    .execute(pool)
    .await
    .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

/// The active company sign-in users of the organization with no linked mirror row.
pub async fn list_uncovered_sso_users(pool: &PgPool, org_id: Uuid) -> Result<Vec<ScimUncoveredUser>, PdmError> {
    sqlx::query_as::<_, ScimUncoveredUser>(
        "SELECT u.id, u.email, u.display_name
           FROM users u
          WHERE u.org_id = $1 AND u.sign_in = 'sso' AND u.active
            AND NOT EXISTS (SELECT 1 FROM scim_users s WHERE s.linked_user_id = u.id)
          ORDER BY u.email, u.id",
    )
    .bind(org_id)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Stores a group. `None` when the organization already has this displayName.
pub async fn insert_scim_group(
    pool: &PgPool,
    org_id: Uuid,
    display_name: &str,
    members: &serde_json::Value,
) -> Result<Option<ScimGroup>, PdmError> {
    let result = sqlx::query_as::<_, ScimGroup>(
        "INSERT INTO scim_groups (org_id, display_name, members)
         VALUES ($1, $2, $3)
         RETURNING id, org_id, display_name, members, created_at, updated_at",
    )
    .bind(org_id)
    .bind(display_name)
    .bind(members)
    .fetch_optional(pool)
    .await;
    unique_as_none(result)
}

/// One group of the organization, by its SCIM id.
pub async fn get_scim_group(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<Option<ScimGroup>, PdmError> {
    sqlx::query_as::<_, ScimGroup>(
        "SELECT id, org_id, display_name, members, created_at, updated_at
           FROM scim_groups WHERE id = $1 AND org_id = $2",
    )
    .bind(id)
    .bind(org_id)
    .fetch_optional(pool)
    .await
    .map_err(PdmError::Db)
}

/// The number of groups of the organization, with an optional displayName (letter case does not count).
pub async fn count_scim_groups(pool: &PgPool, org_id: Uuid, display_name: Option<&str>) -> Result<i64, PdmError> {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM scim_groups
          WHERE org_id = $1 AND ($2::text IS NULL OR lower(display_name) = lower($2::text))",
    )
    .bind(org_id)
    .bind(display_name)
    .fetch_one(pool)
    .await
    .map_err(PdmError::Db)
}

/// One page of the organization's groups, with an optional displayName filter.
pub async fn list_scim_groups(
    pool: &PgPool,
    org_id: Uuid,
    display_name: Option<&str>,
    offset: i64,
    limit: i64,
) -> Result<Vec<ScimGroup>, PdmError> {
    sqlx::query_as::<_, ScimGroup>(
        "SELECT id, org_id, display_name, members, created_at, updated_at
           FROM scim_groups
          WHERE org_id = $1 AND ($2::text IS NULL OR lower(display_name) = lower($2::text))
          ORDER BY lower(display_name), id
          OFFSET $3 LIMIT $4",
    )
    .bind(org_id)
    .bind(display_name)
    .bind(offset)
    .bind(limit)
    .fetch_all(pool)
    .await
    .map_err(PdmError::Db)
}

/// Replaces the displayName and the members of a group. `None` when the group is not in the
/// organization or the displayName clashes (the caller checks existence first).
pub async fn replace_scim_group(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    display_name: &str,
    members: &serde_json::Value,
) -> Result<Option<ScimGroup>, PdmError> {
    let result = sqlx::query_as::<_, ScimGroup>(
        "UPDATE scim_groups SET display_name = $3, members = $4, updated_at = now()
          WHERE id = $1 AND org_id = $2
         RETURNING id, org_id, display_name, members, created_at, updated_at",
    )
    .bind(id)
    .bind(org_id)
    .bind(display_name)
    .bind(members)
    .fetch_optional(pool)
    .await;
    unique_as_none(result)
}

/// Applies a group PATCH in one transaction. The group row is locked (`SELECT ... FOR UPDATE`) while
/// `apply` reads it, so two PATCHes cannot lose each other's changes. `apply` returns the new
/// displayName and members, or the reason it refuses. The caller's reason comes back unchanged.
pub async fn patch_scim_group<E, F>(
    pool: &PgPool,
    org_id: Uuid,
    id: Uuid,
    apply: F,
) -> Result<GroupPatch<E>, PdmError>
where
    F: FnOnce(&ScimGroup) -> Result<(String, serde_json::Value), E>,
{
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let current = sqlx::query_as::<_, ScimGroup>(
        "SELECT id, org_id, display_name, members, created_at, updated_at
           FROM scim_groups WHERE id = $1 AND org_id = $2 FOR UPDATE",
    )
    .bind(id)
    .bind(org_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(PdmError::Db)?;
    let Some(current) = current else {
        tx.rollback().await.map_err(PdmError::Db)?;
        return Ok(GroupPatch::NotFound);
    };
    let (display_name, members) = match apply(&current) {
        Ok(next) => next,
        Err(refused) => {
            tx.rollback().await.map_err(PdmError::Db)?;
            return Ok(GroupPatch::Refused(refused));
        }
    };
    let result = sqlx::query_as::<_, ScimGroup>(
        "UPDATE scim_groups SET display_name = $3, members = $4, updated_at = now()
          WHERE id = $1 AND org_id = $2
         RETURNING id, org_id, display_name, members, created_at, updated_at",
    )
    .bind(id)
    .bind(org_id)
    .bind(&display_name)
    .bind(&members)
    .fetch_optional(&mut *tx)
    .await;
    let updated = match result {
        Ok(row) => row,
        Err(err) if is_unique_violation(&err) => {
            tx.rollback().await.map_err(PdmError::Db)?;
            return Ok(GroupPatch::Clash);
        }
        Err(err) => return Err(PdmError::Db(err)),
    };
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(match updated {
        Some(row) => GroupPatch::Updated(row),
        None => GroupPatch::NotFound,
    })
}

/// Deletes a group. Returns false when the group is not in the organization.
pub async fn delete_scim_group(pool: &PgPool, org_id: Uuid, id: Uuid) -> Result<bool, PdmError> {
    let done = sqlx::query("DELETE FROM scim_groups WHERE id = $1 AND org_id = $2")
        .bind(id)
        .bind(org_id)
        .execute(pool)
        .await
        .map_err(PdmError::Db)?;
    Ok(done.rows_affected() > 0)
}

// The database tests need PDM_TEST_DATABASE_URL, like the other ignored tests of this crate.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{create_org, create_user_of_kind, insert_user_identity, update_user_requested};
    use sqlx::postgres::PgPoolOptions;

    async fn fresh_pool() -> Result<PgPool, Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        crate::migrate(&pool).await?;
        Ok(pool)
    }

    /// An organization with one company sign-in staff user (`ann@test.dev`).
    async fn sso_user(pool: &PgPool) -> Result<(Uuid, Uuid), Box<dyn std::error::Error>> {
        let org = create_org(pool, &format!("scim-test-{}", Uuid::new_v4())).await?;
        let user = create_user_of_kind(pool, org.id, "ann@test.dev", "Ann", "viewer", None, "staff", "sso").await?;
        Ok((org.id, user.id))
    }

    async fn disabled_by(pool: &PgPool, user_id: Uuid) -> Result<Option<String>, Box<dyn std::error::Error>> {
        Ok(sqlx::query_scalar::<_, Option<String>>("SELECT disabled_by FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await?)
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn an_old_issuer_identity_flags_the_email_candidate_when_no_issuer_is_set()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = fresh_pool().await?;
        let (org, user) = sso_user(&pool).await?;
        let old_subject = format!("sub-old-{}", Uuid::new_v4());
        insert_user_identity(&pool, user, "https://old.test/", &old_subject, "ann@test.dev", true).await?;
        let row = insert_scim_user(
            &pool,
            org,
            &ScimUserValues {
                external_id: Some("sub-new"),
                user_name: "ann",
                email: Some("ann@test.dev"),
                active: true,
            },
        )
        .await?
        .ok_or("row")?;
        let unset = find_scim_email_candidates(&pool, org, "ann@test.dev", row.id, None).await?;
        assert_eq!(unset.len(), 1);
        assert!(unset[0].has_identity, "an identity under any issuer blocks the email link");
        let other = find_scim_email_candidates(&pool, org, "ann@test.dev", row.id, Some("https://new.test/")).await?;
        assert!(!other[0].has_identity, "a configured issuer compares only its own identities");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn a_disable_voids_unused_links_and_a_release_keeps_the_user_off()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = fresh_pool().await?;
        let (org, user) = sso_user(&pool).await?;
        sqlx::query(
            "INSERT INTO password_links (user_id, org_id, purpose, token_hash, expires_at)
             VALUES ($1, $2, 'reset', $3, now() + interval '1 day')",
        )
        .bind(user)
        .bind(org)
        .bind(format!("hash-{}", Uuid::new_v4()))
        .execute(&pool)
        .await?;
        let done = scim_deactivate_sso_user(&pool, org, user).await?.ok_or("user")?;
        assert!(done.changed);
        assert_eq!(done.links_voided, 1, "the unused link is voided");
        assert_eq!(disabled_by(&pool, user).await?.as_deref(), Some("scim"));
        assert!(scim_release_user(&pool, org, user).await?, "the flag is cleared");
        assert_eq!(disabled_by(&pool, user).await?, None);
        assert!(!scim_activate_sso_user(&pool, org, user).await?, "a released user stays off");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn an_admin_turn_off_wins_over_a_scim_turn_on() -> Result<(), Box<dyn std::error::Error>> {
        let pool = fresh_pool().await?;
        let (org, user) = sso_user(&pool).await?;
        scim_deactivate_sso_user(&pool, org, user).await?;
        update_user_requested(&pool, org, user, "Ann", "viewer", false, false, Some(false)).await?;
        assert_eq!(disabled_by(&pool, user).await?.as_deref(), Some("admin"));
        assert!(!scim_activate_sso_user(&pool, org, user).await?, "SCIM cannot turn an admin's off back on");
        update_user_requested(&pool, org, user, "Ann", "viewer", true, false, Some(true)).await?;
        assert_eq!(disabled_by(&pool, user).await?, None, "an admin's turn-on clears the flag");
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn a_deleted_row_releases_its_user_so_a_new_row_cannot_turn_it_on() -> Result<(), Box<dyn std::error::Error>> {
        let pool = fresh_pool().await?;
        let (org, user) = sso_user(&pool).await?;
        let row = insert_scim_user(
            &pool,
            org,
            &ScimUserValues { external_id: None, user_name: "ann", email: Some("ann@test.dev"), active: false },
        )
        .await?
        .ok_or("row")?;
        assert!(set_scim_user_link(&pool, org, row.id, Some(user)).await?);
        scim_deactivate_sso_user(&pool, org, user).await?;
        assert!(scim_release_user(&pool, org, user).await?);
        assert!(delete_scim_user(&pool, org, row.id).await?);
        assert_eq!(disabled_by(&pool, user).await?, None, "the flag is cleared with the row");
        // A new row for the same person, active, links nothing that turns the account on.
        assert!(!scim_activate_sso_user(&pool, org, user).await?);
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn a_move_to_a_password_drops_the_link() -> Result<(), Box<dyn std::error::Error>> {
        let pool = fresh_pool().await?;
        let (org, user) = sso_user(&pool).await?;
        let row = insert_scim_user(
            &pool,
            org,
            &ScimUserValues { external_id: None, user_name: "ann", email: Some("ann@test.dev"), active: true },
        )
        .await?
        .ok_or("row")?;
        assert!(set_scim_user_link(&pool, org, row.id, Some(user)).await?);
        assert!(crate::set_user_sign_in(&pool, user, "password").await?);
        let linked = list_scim_users(&pool, org, None, 0, 10).await?;
        assert_eq!(linked[0].linked_user_id, None, "the link is dropped with the sign-in change");
        // `set_user_kind` also drops links when a user becomes outside. The database refuses an outside
        // account on the company sign-in, so that path is a second guard only.
        Ok(())
    }
}
