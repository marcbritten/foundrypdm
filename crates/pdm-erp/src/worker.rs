//! The worker: it turns release rows into deliveries, then sends the due deliveries.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::join_all;
use pdm_core::PdmError;
use serde_json::{Value, json};
use sqlx::{Acquire, PgConnection, PgPool};
use uuid::Uuid;

use crate::message::{
    Answer, Outcome, backoff, chat_body, error_text, message_body, message_kind, outcome,
    status_code,
};
use crate::send::{Outgoing, Sender};

/// Release rows dispatched per pass.
const OUTBOX_BATCH: usize = 50;
/// Endpoints with a due delivery that one pass serves.
const LANES: i64 = 32;
/// Tries per endpoint per pass.
const LANE_CAP: usize = 20;
/// The lease of a claimed try, in seconds. It is longer than the 10 s timeout.
const LEASE_SECS: i32 = 60;

/// Dispatches the release rows that wait. The claim matches the partial indexes of migration
/// 0067 (the release kinds), 0071 (the event kinds) and 0075 (the drawings kind).
const CLAIM_OUTBOX_SQL: &str =
    "SELECT id, org_id, kind, payload, created_at FROM integration_outbox
    WHERE status = 'pending'
      AND (kind IN ('item.released', 'release.superseded', 'release.drawings', 'item.checked_in',
                    'checkout.handoff_requested', 'approval.requested')
           OR (kind = 'item.lifecycle_transitioned' AND payload->>'to' = 'obsolete'))
    ORDER BY created_at, id
    LIMIT 50
    FOR UPDATE SKIP LOCKED";

const MARK_DISPATCHED_SQL: &str =
    "UPDATE integration_outbox SET status = 'dispatched', sent_at = now() WHERE id = $1";

const SUPERSEDED_ROW_SQL: &str =
    "INSERT INTO integration_outbox (org_id, kind, payload, created_at)
    VALUES ($1, 'release.superseded', $2, $3)";

/// The endpoints a row goes to, with their chat preset.
const ENDPOINTS_FOR_ROW_SQL: &str = "SELECT id, preset FROM release_message_endpoints
    WHERE org_id = $1 AND enabled AND $2 = ANY(kinds) AND created_at <= $3";

const INSERT_DELIVERIES_SQL: &str =
    "INSERT INTO release_message_deliveries (org_id, outbox_id, endpoint_id, kind, body)
    SELECT $1, $2, e, $3, b FROM unnest($4::uuid[], $5::text[]) AS t(e, b)
    ON CONFLICT (outbox_id, endpoint_id) DO NOTHING";

/// The endpoints with a due delivery, the one that waits longest first, so every endpoint gets its
/// turn when more endpoints wait than one pass serves.
const DUE_ENDPOINTS_SQL: &str = "SELECT d.endpoint_id FROM release_message_deliveries d
    JOIN release_message_endpoints e ON e.id = d.endpoint_id
    WHERE d.status = 'pending' AND d.next_try_at <= now() AND e.enabled
    GROUP BY d.endpoint_id
    ORDER BY min(d.next_try_at)
    LIMIT $1";

/// Claims one due delivery of an endpoint. The claim counts the try and moves the next try forward.
/// The deliveries of one dispatch share their `next_try_at`, so the outbox order sends them in the
/// order of their rows.
const CLAIM_DELIVERY_SQL: &str = "UPDATE release_message_deliveries d
       SET attempts = d.attempts + 1,
           next_try_at = now() + ($2::int * interval '1 second'),
           updated_at = now()
      FROM release_message_endpoints e
     WHERE d.id = (SELECT x.id FROM release_message_deliveries x
                      JOIN integration_outbox o ON o.id = x.outbox_id
                    WHERE x.endpoint_id = $1 AND x.status = 'pending' AND x.next_try_at <= now()
                    ORDER BY x.next_try_at, o.created_at, o.id, x.id
                    LIMIT 1
                    FOR UPDATE OF x SKIP LOCKED)
       AND e.id = d.endpoint_id AND e.enabled
    RETURNING d.id, d.org_id, d.outbox_id, d.kind, d.body, d.attempts, e.url, e.secret";

const DELIVERED_SQL: &str = "UPDATE release_message_deliveries
    SET status = 'delivered', delivered_at = now(), last_status = $2, last_error = '', updated_at = now()
    WHERE id = $1 AND status = 'pending' AND attempts = $3";

const RETRY_SQL: &str = "UPDATE release_message_deliveries
    SET next_try_at = now() + ($4::int * interval '1 second'), last_status = $2, last_error = $5,
        updated_at = now()
    WHERE id = $1 AND status = 'pending' AND attempts = $3";

const FAILED_SQL: &str = "UPDATE release_message_deliveries
    SET status = 'failed', last_status = $2, last_error = $4, updated_at = now()
    WHERE id = $1 AND status = 'pending' AND attempts = $3";

/// The settings of the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub poll_secs: u64,
    pub retry_secs: u64,
    pub max_attempts: i32,
    pub allow_http: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            poll_secs: 5,
            retry_secs: 60,
            max_attempts: 10,
            allow_http: false,
        }
    }
}

impl Settings {
    /// The settings from the environment. See [`Settings::from_lookup`].
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// The settings from a lookup. A value that does not parse gives the default. A value out of
    /// range is clamped.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let number = |key: &str, default: i64, min: i64, max: i64| {
            get(key)
                .and_then(|v| v.trim().parse::<i64>().ok())
                .unwrap_or(default)
                .clamp(min, max)
        };
        let allow_http = get("PDM_RELEASE_MESSAGES_ALLOW_HTTP").is_some_and(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true"
        });
        Self {
            poll_secs: number("PDM_RELEASE_MESSAGES_POLL_SECS", 5, 1, 3600) as u64,
            retry_secs: number("PDM_RELEASE_MESSAGES_RETRY_SECS", 60, 1, 3600) as u64,
            max_attempts: number("PDM_RELEASE_MESSAGES_MAX_ATTEMPTS", 10, 1, 100) as i32,
            allow_http,
        }
    }
}

/// Opens an endpoint's stored secret: (org id, stored value) gives the plain secret, or why not.
pub type SecretOpener = Arc<dyn Fn(Uuid, &str) -> Result<String, String> + Send + Sync>;

/// The worker. It holds the pool, the settings, the sender and the secret opener.
pub struct Worker {
    pool: PgPool,
    settings: Settings,
    sender: Sender,
    open_secret: SecretOpener,
}

#[derive(sqlx::FromRow)]
struct OutboxRow {
    id: Uuid,
    org_id: Uuid,
    kind: String,
    payload: Value,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct ClaimRow {
    id: Uuid,
    org_id: Uuid,
    outbox_id: Uuid,
    kind: String,
    body: String,
    attempts: i32,
    url: String,
    secret: String,
}

impl Worker {
    pub fn new(
        pool: PgPool,
        settings: Settings,
        open_secret: SecretOpener,
    ) -> Result<Self, PdmError> {
        let sender = Sender::new(settings.allow_http)?;
        Ok(Self {
            pool,
            settings,
            sender,
            open_secret,
        })
    }

    /// One pass: the outbox first, then the due deliveries. A failed outbox pass is logged and does
    /// not stop the sends. Returns true when work is left for an immediate next pass.
    pub async fn pass(&self) -> Result<bool, PdmError> {
        let dispatched = match process_outbox(&self.pool).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(error = %e, "release messages: the outbox pass failed");
                0
            }
        };
        let (_, more) = self.send_due().await?;
        Ok(dispatched == OUTBOX_BATCH || more)
    }

    /// Runs passes for ever. After a pass with no work left, or after an error, it sleeps for
    /// `poll_secs`.
    pub async fn run_forever(self) {
        let poll = Duration::from_secs(self.settings.poll_secs);
        loop {
            match self.pass().await {
                Ok(true) => {}
                Ok(false) => tokio::time::sleep(poll).await,
                Err(e) => {
                    tracing::warn!(error = %e, "release messages: pass failed");
                    tokio::time::sleep(poll).await;
                }
            }
        }
    }

    /// Sends the due deliveries, one lane per endpoint, at the same time. Returns the number of
    /// tries, and whether a lane stopped at its cap.
    pub async fn send_due(&self) -> Result<(usize, bool), PdmError> {
        let endpoints: Vec<Uuid> = sqlx::query_scalar(DUE_ENDPOINTS_SQL)
            .bind(LANES)
            .fetch_all(&self.pool)
            .await
            .map_err(PdmError::Db)?;
        let lanes = endpoints
            .into_iter()
            .map(|endpoint| self.run_lane(endpoint));
        let mut tries = 0usize;
        let mut more = false;
        for (lane_tries, lane_more) in join_all(lanes).await {
            tries += lane_tries;
            more |= lane_more;
        }
        Ok((tries, more))
    }

    /// One lane: the tries of one endpoint, one after another. A try that delivers or fails counts,
    /// and the lane goes on to the next due delivery. A try that gives Retry ends the lane, because
    /// the endpoint gave no answer or a 408, 429 or 5xx, so its other deliveries wait for the next
    /// pass. A database error ends the lane and is logged.
    async fn run_lane(&self, endpoint: Uuid) -> (usize, bool) {
        let mut tries = 0usize;
        while tries < LANE_CAP {
            match self.try_once(endpoint).await {
                Ok(None) => return (tries, false),
                Ok(Some(outcome)) => {
                    tries += 1;
                    if outcome == Outcome::Retry {
                        return (tries, false);
                    }
                }
                Err(e) => {
                    tracing::warn!(endpoint = %endpoint, error = %e, "release messages: lane stopped");
                    return (tries, false);
                }
            }
        }
        (tries, true)
    }

    /// Claims one due delivery of the endpoint and tries it. Returns None when nothing is due,
    /// and otherwise the outcome of the try.
    async fn try_once(&self, endpoint: Uuid) -> Result<Option<Outcome>, PdmError> {
        let claimed: Option<ClaimRow> = sqlx::query_as(CLAIM_DELIVERY_SQL)
            .bind(endpoint)
            .bind(LEASE_SECS)
            .fetch_optional(&self.pool)
            .await
            .map_err(PdmError::Db)?;
        let Some(claim) = claimed else {
            return Ok(None);
        };

        let answer = match (self.open_secret)(claim.org_id, &claim.secret) {
            Ok(plain) => {
                let out = Outgoing {
                    message_id: claim.outbox_id,
                    kind: &claim.kind,
                    delivery_id: claim.id,
                    body: &claim.body,
                };
                self.sender.send(&claim.url, &plain, &out).await
            }
            Err(e) => Answer::NoAnswer(format!("the endpoint secret does not open: {e}")),
        };

        let result = outcome(&answer, claim.attempts, self.settings.max_attempts);
        let status = status_code(&answer);
        let error = error_text(&answer);
        match result {
            Outcome::Delivered => {
                sqlx::query(DELIVERED_SQL)
                    .bind(claim.id)
                    .bind(status)
                    .bind(claim.attempts)
                    .execute(&self.pool)
                    .await
                    .map_err(PdmError::Db)?;
            }
            Outcome::Retry => {
                let wait =
                    i32::try_from(backoff(claim.attempts, self.settings.retry_secs).as_secs())
                        .unwrap_or(i32::MAX);
                sqlx::query(RETRY_SQL)
                    .bind(claim.id)
                    .bind(status)
                    .bind(claim.attempts)
                    .bind(wait)
                    .bind(&error)
                    .execute(&self.pool)
                    .await
                    .map_err(PdmError::Db)?;
            }
            Outcome::Failed => {
                sqlx::query(FAILED_SQL)
                    .bind(claim.id)
                    .bind(status)
                    .bind(claim.attempts)
                    .bind(&error)
                    .execute(&self.pool)
                    .await
                    .map_err(PdmError::Db)?;
            }
        }

        match result {
            Outcome::Delivered => tracing::info!(
                delivery = %claim.id,
                endpoint = %endpoint,
                kind = %claim.kind,
                attempts = claim.attempts,
                outcome = ?result,
                status = ?status,
                "release message delivered"
            ),
            _ => tracing::warn!(
                delivery = %claim.id,
                endpoint = %endpoint,
                kind = %claim.kind,
                attempts = claim.attempts,
                outcome = ?result,
                status = ?status,
                error = %error,
                "release message not delivered"
            ),
        }
        Ok(Some(result))
    }
}

/// Dispatches up to 50 release rows of the outbox, in one transaction. Each row runs in a savepoint
/// of that transaction. A row that fails is rolled back alone, stays pending and is tried again on
/// the next pass. Returns how many rows it dispatched. A batch with a failed row is never full, so
/// the worker waits `poll_secs` before it tries that row again.
pub async fn process_outbox(pool: &PgPool) -> Result<usize, PdmError> {
    let mut tx = pool.begin().await.map_err(PdmError::Db)?;
    let rows: Vec<OutboxRow> = sqlx::query_as(CLAIM_OUTBOX_SQL)
        .fetch_all(&mut *tx)
        .await
        .map_err(PdmError::Db)?;
    let mut dispatched = 0usize;
    for row in &rows {
        let mut sp = (&mut tx).begin().await.map_err(PdmError::Db)?;
        let done = match dispatch_row(&mut sp, row).await {
            Ok(()) => sqlx::query(MARK_DISPATCHED_SQL)
                .bind(row.id)
                .execute(&mut *sp)
                .await
                .map(|_| ())
                .map_err(PdmError::Db),
            Err(e) => Err(e),
        };
        match done {
            Ok(()) => {
                sp.commit().await.map_err(PdmError::Db)?;
                dispatched += 1;
            }
            Err(e) => {
                sp.rollback().await.map_err(PdmError::Db)?;
                tracing::warn!(row = %row.id, error = %e, "release messages: a row was not dispatched");
            }
        }
    }
    tx.commit().await.map_err(PdmError::Db)?;
    Ok(dispatched)
}

fn payload_uuid(payload: &Value, key: &str) -> Option<Uuid> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// An endpoint and its chat preset.
#[derive(sqlx::FromRow)]
struct EndpointPreset {
    id: Uuid,
    preset: String,
}

/// Adds the item's part number to the message data, when the data names an item of the
/// organization and does not hold one already. A message never fails over a missing part number.
async fn with_part_number(
    conn: &mut PgConnection,
    org_id: Uuid,
    mut data: Value,
) -> Result<Value, PdmError> {
    if data.get("part_number").and_then(Value::as_str).is_some() {
        return Ok(data);
    }
    if let Some(item) = payload_uuid(&data, "item_id")
        && let Ok(Some(part)) = pdm_db::item_part_number_in(conn, org_id, item).await
    {
        data["part_number"] = json!(part);
    }
    Ok(data)
}

/// Makes the deliveries of one release row. Every query runs on the row's transaction.
async fn dispatch_row(conn: &mut PgConnection, row: &OutboxRow) -> Result<(), PdmError> {
    let Some(kind) = message_kind(&row.kind, &row.payload) else {
        return Ok(());
    };

    // A new release supersedes the one before it. The worker writes that as its own row, which
    // sorts right after this one. It is written even when no endpoint matches.
    if row.kind == "item.released"
        && let Some(rev) = payload_uuid(&row.payload, "revision_id")
        && let Some(prev) = pdm_db::superseded_release_in(&mut *conn, row.org_id, rev).await?
    {
        let payload = json!({
            "revision_id": prev,
            "superseded_by": rev,
            "item_id": row.payload.get("item_id").cloned().unwrap_or(Value::Null),
            "kind": row.payload.get("kind").cloned().unwrap_or(Value::Null),
        });
        sqlx::query(SUPERSEDED_ROW_SQL)
            .bind(row.org_id)
            .bind(payload)
            .bind(row.created_at)
            .execute(&mut *conn)
            .await
            .map_err(PdmError::Db)?;
    }

    let endpoints: Vec<EndpointPreset> = sqlx::query_as(ENDPOINTS_FOR_ROW_SQL)
        .bind(row.org_id)
        .bind(kind)
        .bind(row.created_at)
        .fetch_all(&mut *conn)
        .await
        .map_err(PdmError::Db)?;
    if endpoints.is_empty() {
        return Ok(());
    }

    let data = match kind {
        "release.published" => {
            let Some(rev) = payload_uuid(&row.payload, "revision_id") else {
                return Ok(());
            };
            let Some(entry) = pdm_db::get_release_feed_in(&mut *conn, row.org_id, rev).await?
            else {
                return Ok(());
            };
            json!({ "release_id": rev, "release": pdm_db::feed_entry_json(&entry) })
        }
        "release.superseded" => {
            let Some(rev) = payload_uuid(&row.payload, "revision_id") else {
                return Ok(());
            };
            let by = payload_uuid(&row.payload, "superseded_by");
            let Some(entry) = pdm_db::get_release_feed_in(&mut *conn, row.org_id, rev).await?
            else {
                return Ok(());
            };
            json!({
                "release_id": rev,
                "superseded_by": by,
                "release": pdm_db::feed_entry_json(&entry),
            })
        }
        "release.drawings" => {
            let Some(rev) = payload_uuid(&row.payload, "revision_id") else {
                return Ok(());
            };
            let Some(entry) = pdm_db::get_release_feed_in(&mut *conn, row.org_id, rev).await?
            else {
                return Ok(());
            };
            // The state and the error are the job's at its end. The list is read now, so it holds
            // the PDFs made by then.
            let drawings = pdm_db::release_drawings_json_in(&mut *conn, row.org_id, rev).await?;
            let state = row.payload.get("state").cloned().unwrap_or(Value::Null);
            // The job can still read as running when this row goes out, so the embedded entry
            // takes the state and the count of this message.
            let mut release = pdm_db::feed_entry_json(&entry);
            if let Some(summary) = release.get_mut("drawings") {
                summary["state"] = state.clone();
                summary["count"] = json!(drawings.len());
            }
            json!({
                "release_id": rev,
                // The job id lets a receiver drop a second message of the same run.
                "job_id": row.payload.get("job_id").cloned().unwrap_or(Value::Null),
                "state": state,
                "error": row.payload.get("error").cloned().unwrap_or(Value::Null),
                "drawings": drawings,
                "part_number": entry.part_number,
                "release": release,
            })
        }
        "item.obsoleted" => {
            let Some(item) = payload_uuid(&row.payload, "item_id") else {
                return Ok(());
            };
            let entries = pdm_db::list_item_release_feed_in(&mut *conn, row.org_id, item).await?;
            if entries.is_empty() {
                return Ok(());
            }
            let releases: Vec<Value> = entries.iter().map(pdm_db::feed_entry_json).collect();
            json!({ "item_id": item, "releases": releases })
        }
        // The check-in row carries what the message needs; the part number is added below.
        "item.checked_in" => row.payload.clone(),
        "checkout.handoff_requested" => {
            // The request row holds the names and the message; the payload only points at it.
            let Some(req_id) = payload_uuid(&row.payload, "request_id") else {
                return Ok(());
            };
            let Some(request) = pdm_db::get_handoff_request_in(conn, row.org_id, req_id).await?
            else {
                return Ok(());
            };
            json!({
                "request_id": request.id,
                "item_id": request.item_id,
                "part_number": request.part_number,
                "requested_by": request.requested_by,
                "requested_by_name": request.requested_by_name,
                "holder_id": request.holder_id,
                "holder_name": request.holder_name,
                "message": request.message,
                "created_at": request.created_at,
            })
        }
        "approval.requested" => json!({
            "request_id": row.payload.get("request_id").cloned().unwrap_or(Value::Null),
            "item_id": row.payload.get("item_id").cloned().unwrap_or(Value::Null),
            "requested_by": row.payload.get("requested_by").cloned().unwrap_or(Value::Null),
            "assignees": row.payload.get("assignees").cloned().unwrap_or(Value::Null),
        }),
        _ => return Ok(()),
    };
    let data = with_part_number(conn, row.org_id, data).await?;

    // One delivery per endpoint. An endpoint with a chat preset gets the chat service's own
    // message; the others get the signed JSON envelope. Every try sends the stored bytes.
    let mut ids: Vec<Uuid> = Vec::with_capacity(endpoints.len());
    let mut bodies: Vec<String> = Vec::with_capacity(endpoints.len());
    for ep in &endpoints {
        ids.push(ep.id);
        bodies.push(match chat_body(&ep.preset, kind, &data) {
            Some(body) => body,
            None => message_body(row.id, kind, row.created_at, data.clone()),
        });
    }
    sqlx::query(INSERT_DELIVERIES_SQL)
        .bind(row.org_id)
        .bind(row.id)
        .bind(kind)
        .bind(&ids)
        .bind(&bodies)
        .execute(&mut *conn)
        .await
        .map_err(PdmError::Db)?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::MESSAGE_KINDS;
    use base64::Engine;
    use pdm_core::revision::ReleaseKind;
    use sqlx::postgres::PgPoolOptions;

    #[test]
    fn settings_from_an_empty_lookup_are_the_defaults() {
        assert_eq!(Settings::from_lookup(|_| None), Settings::default());
        assert_eq!(Settings::default().poll_secs, 5);
        assert_eq!(Settings::default().retry_secs, 60);
        assert_eq!(Settings::default().max_attempts, 10);
        assert!(!Settings::default().allow_http);
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |key: &str| owned.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn settings_clamp_and_parse() {
        let poll = Settings::from_lookup(env(&[("PDM_RELEASE_MESSAGES_POLL_SECS", "0")]));
        assert_eq!(poll.poll_secs, 1);
        let retry = Settings::from_lookup(env(&[("PDM_RELEASE_MESSAGES_RETRY_SECS", "99999")]));
        assert_eq!(retry.retry_secs, 3600);
        let max = Settings::from_lookup(env(&[("PDM_RELEASE_MESSAGES_MAX_ATTEMPTS", "abc")]));
        assert_eq!(max.max_attempts, 10);
        for on in ["TRUE", "1", "true"] {
            let s = Settings::from_lookup(env(&[("PDM_RELEASE_MESSAGES_ALLOW_HTTP", on)]));
            assert!(s.allow_http, "{on}");
        }
        for off in ["yes", "0"] {
            let s = Settings::from_lookup(env(&[("PDM_RELEASE_MESSAGES_ALLOW_HTTP", off)]));
            assert!(!s.allow_http, "{off}");
        }
    }

    async fn endpoint(pool: &PgPool, org: Uuid, kinds: &[&str]) -> Result<Uuid, sqlx::Error> {
        let kinds: Vec<String> = kinds.iter().map(|k| (*k).to_string()).collect();
        let mut secret_bytes = Vec::new();
        secret_bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        secret_bytes.extend_from_slice(Uuid::new_v4().as_bytes());
        let secret = format!(
            "whsec_{}",
            base64::engine::general_purpose::STANDARD.encode(&secret_bytes)
        );
        sqlx::query_scalar(
            "INSERT INTO release_message_endpoints (org_id, url, kinds, secret)
             VALUES ($1, 'https://erp.example.test/hook', $2, $3) RETURNING id",
        )
        .bind(org)
        .bind(kinds)
        .bind(secret)
        .fetch_one(pool)
        .await
    }

    /// The message bodies one endpoint holds for one kind, read from the table on each call.
    async fn bodies(
        pool: &PgPool,
        endpoint: Uuid,
        kind: &str,
    ) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM release_message_deliveries
              WHERE endpoint_id = $1 AND kind = $2
              ORDER BY created_at, id",
        )
        .bind(endpoint)
        .bind(kind)
        .fetch_all(pool)
        .await?;
        rows.iter()
            .map(|body| serde_json::from_str(body).map_err(|e| e.into()))
            .collect()
    }

    async fn count_for_endpoint(pool: &PgPool, endpoint: Uuid) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT count(*) FROM release_message_deliveries WHERE endpoint_id = $1")
            .bind(endpoint)
            .fetch_one(pool)
            .await
    }

    async fn drain(pool: &PgPool) -> Result<(), Box<dyn std::error::Error>> {
        for _ in 0..5 {
            if process_outbox(pool).await? == 0 {
                return Ok(());
            }
        }
        panic!("the outbox did not drain in five passes");
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn release_rows_fan_out_by_kind_and_time() -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        pdm_db::migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = pdm_db::create_org(&pool, &format!("erp-{stamp}")).await?;
        let other = pdm_db::create_org(&pool, &format!("erp-other-{stamp}")).await?;
        let user =
            pdm_db::create_user(&pool, org.id, "erp@test.invalid", "E", "editor", None).await?;
        let project = pdm_db::create_project(&pool, org.id, "E", "").await?;
        let item = pdm_db::create_item(&pool, org.id, project.id, None, "ERP-1", "Erp", "BE", None)
            .await?;
        let file =
            pdm_db::ensure_file(&pool, item.id, "e.scdesign", "application/octet-stream").await?;

        let e1 = endpoint(&pool, org.id, &["release.published"]).await?;
        let e2 = endpoint(&pool, org.id, &["release.superseded", "item.obsoleted"]).await?;
        let e3 = endpoint(&pool, other.id, &MESSAGE_KINDS).await?;

        let v1_sha = format!("{}{:032}", stamp.simple(), 1);
        let blob1 = pdm_db::upload_blob(&pool, org.id, &v1_sha, 1, &v1_sha).await?;
        let v1 =
            pdm_db::create_version(&pool, file.id, blob1.id, user.id, "", None, "", false).await?;
        let a = pdm_db::release_revision(
            &pool,
            org.id,
            item.id,
            None,
            v1.id,
            Some(user.id),
            "",
            "alpha",
            ReleaseKind::Production,
        )
        .await?;
        let v2_sha = format!("{}{:032}", stamp.simple(), 2);
        let blob2 = pdm_db::upload_blob(&pool, org.id, &v2_sha, 1, &v2_sha).await?;
        let v2 =
            pdm_db::create_version(&pool, file.id, blob2.id, user.id, "", None, "", true).await?;
        let b = pdm_db::release_revision(
            &pool,
            org.id,
            item.id,
            None,
            v2.id,
            Some(user.id),
            "",
            "alpha",
            ReleaseKind::Production,
        )
        .await?;

        pdm_db::enqueue_outbox(
            &pool,
            org.id,
            "item.released",
            &json!({ "item_id": item.id, "kind": "production", "revision_id": a.id }),
        )
        .await?;
        pdm_db::enqueue_outbox(
            &pool,
            org.id,
            "item.released",
            &json!({ "item_id": item.id, "kind": "production", "revision_id": b.id }),
        )
        .await?;
        let approval = pdm_db::enqueue_outbox(
            &pool,
            org.id,
            "approval.requested",
            &json!({ "item_id": item.id }),
        )
        .await?;
        let no_rev = pdm_db::enqueue_outbox(
            &pool,
            org.id,
            "item.released",
            &json!({ "item_id": item.id, "kind": "production" }),
        )
        .await?;

        drain(&pool).await?;

        let published = bodies(&pool, e1, "release.published").await?;
        assert_eq!(published.len(), 2, "{published:?}");
        let ids: Vec<&Value> = published
            .iter()
            .map(|m| &m["data"]["release"]["id"])
            .collect();
        assert!(ids.contains(&&json!(a.id.to_string())));
        assert!(ids.contains(&&json!(b.id.to_string())));

        let superseded = bodies(&pool, e2, "release.superseded").await?;
        assert_eq!(superseded.len(), 1, "{superseded:?}");
        assert_eq!(superseded[0]["data"]["release_id"], json!(a.id.to_string()));
        assert_eq!(
            superseded[0]["data"]["superseded_by"],
            json!(b.id.to_string())
        );
        assert!(bodies(&pool, e2, "release.published").await?.is_empty());
        assert_eq!(count_for_endpoint(&pool, e3).await?, 0);

        let approval_status: String =
            sqlx::query_scalar("SELECT status FROM integration_outbox WHERE id = $1")
                .bind(approval.id)
                .fetch_one(&pool)
                .await?;
        // The approval row is dispatched now (issue #189), but no endpoint of this organization
        // selects its kind, so it leaves no delivery.
        assert_eq!(approval_status, "dispatched");
        let no_rev_status: String =
            sqlx::query_scalar("SELECT status FROM integration_outbox WHERE id = $1")
                .bind(no_rev.id)
                .fetch_one(&pool)
                .await?;
        assert_eq!(no_rev_status, "dispatched");
        let no_rev_deliveries: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM release_message_deliveries WHERE outbox_id = $1",
        )
        .bind(no_rev.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(no_rev_deliveries, 0);
        let open_release_rows: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM integration_outbox
              WHERE org_id = $1 AND kind IN ('item.released', 'release.superseded') AND status <> 'dispatched'",
        )
        .bind(org.id)
        .fetch_one(&pool)
        .await?;
        assert_eq!(open_release_rows, 0);

        // An endpoint made after the rows gets none of them.
        let e4 = endpoint(&pool, org.id, &MESSAGE_KINDS).await?;
        drain(&pool).await?;
        let e4_count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM release_message_deliveries WHERE endpoint_id = $1",
        )
        .bind(e4)
        .fetch_one(&pool)
        .await?;
        assert_eq!(e4_count, 0);

        // Obsolete the item: E2 gets one item.obsoleted message with both releases.
        sqlx::query("UPDATE items SET lifecycle_state = 'obsolete' WHERE id = $1")
            .bind(item.id)
            .execute(&pool)
            .await?;
        pdm_db::enqueue_outbox(
            &pool,
            org.id,
            "item.lifecycle_transitioned",
            &json!({ "item_id": item.id, "from": "released", "to": "obsolete" }),
        )
        .await?;
        drain(&pool).await?;
        let obsoleted = bodies(&pool, e2, "item.obsoleted").await?;
        assert_eq!(obsoleted.len(), 1, "{obsoleted:?}");
        let releases = obsoleted[0]["data"]["releases"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(releases.len(), 2, "{releases:?}");
        assert!(
            releases.iter().all(|r| r["state"] == "obsolete"),
            "{releases:?}"
        );
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires PDM_TEST_DATABASE_URL pointing to an isolated Postgres database"]
    async fn release_drawings_rows_carry_the_state_and_the_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&std::env::var("PDM_TEST_DATABASE_URL")?)
            .await?;
        pdm_db::migrate(&pool).await?;
        let stamp = Uuid::new_v4();
        let org = pdm_db::create_org(&pool, &format!("erp-drw-{stamp}")).await?;
        let user =
            pdm_db::create_user(&pool, org.id, "erp-drw@test.invalid", "E", "editor", None).await?;
        let project = pdm_db::create_project(&pool, org.id, "D", "").await?;
        let item = pdm_db::create_item(&pool, org.id, project.id, None, "ERP-2", "Erp", "BE", None)
            .await?;
        let file =
            pdm_db::ensure_file(&pool, item.id, "d.scdesign", "application/octet-stream").await?;
        let endpoint_id = endpoint(&pool, org.id, &["release.drawings"]).await?;

        let sha = format!("{}{:032}", stamp.simple(), 3);
        let blob = pdm_db::upload_blob(&pool, org.id, &sha, 1, &sha).await?;
        let version =
            pdm_db::create_version(&pool, file.id, blob.id, user.id, "", None, "", false).await?;
        let rev = pdm_db::release_revision(
            &pool,
            org.id,
            item.id,
            None,
            version.id,
            Some(user.id),
            "",
            "alpha",
            ReleaseKind::Production,
        )
        .await?;

        // A run that made no PDF ends with `none`. The list is empty and the error is null.
        pdm_db::enqueue_outbox(
            &pool,
            org.id,
            "release.drawings",
            &json!({ "revision_id": rev.id, "item_id": item.id, "state": "none", "job_id": Uuid::new_v4() }),
        )
        .await?;
        // The last try of a failed job ends with `failed` and the error text.
        pdm_db::enqueue_outbox(
            &pool,
            org.id,
            "release.drawings",
            &json!({ "revision_id": rev.id, "item_id": item.id, "state": "failed", "error": "boom", "job_id": Uuid::new_v4() }),
        )
        .await?;
        drain(&pool).await?;

        let messages = bodies(&pool, endpoint_id, "release.drawings").await?;
        assert_eq!(messages.len(), 2, "{messages:?}");
        let none = messages
            .iter()
            .find(|m| m["data"]["state"] == "none")
            .expect("a none message");
        assert_eq!(none["data"]["release_id"], json!(rev.id.to_string()));
        assert_eq!(none["data"]["error"], Value::Null);
        assert_eq!(none["data"]["drawings"], json!([]));
        assert!(none["data"]["job_id"].is_string(), "the body names the job");
        assert_eq!(none["data"]["part_number"], json!("ERP-2"));
        assert_eq!(none["data"]["release"]["id"], json!(rev.id.to_string()));
        // The embedded entry takes the message's state, whatever the job reads at dispatch.
        assert_eq!(none["data"]["release"]["drawings"]["state"], json!("none"));
        assert_eq!(none["data"]["release"]["drawings"]["count"], json!(0));
        let failed = messages
            .iter()
            .find(|m| m["data"]["state"] == "failed")
            .expect("a failed message");
        assert_eq!(failed["data"]["error"], json!("boom"));
        assert_eq!(failed["data"]["release"]["drawings"]["state"], json!("failed"));
        assert_eq!(failed["type"], json!("release.drawings"));
        Ok(())
    }
}
