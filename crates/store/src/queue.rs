//! The job queue primitive (workshop 001 R4).
//!
//! The daemon is queue-first: a handler does exactly one cheap statement and
//! everything else becomes a job. So this is the primitive delivery, sidecars,
//! watchdog fan-out and chores all ride on, and it is built before any of them.
//!
//! Three semantics, enforced in SQL rather than process-local state:
//!
//! * **Dedupe** — a partial unique index over LIVE rows. N rapid submits collapse
//!   to one row, and the id every caller gets back is that row's.
//! * **Serialization** — at most one RUNNING job per `serial_key`.
//! * **Scoped claim expiry** — expired body `delivery:*` claims return to pending
//!   because an inbox client can die between read and acknowledgement. Controls
//!   and other kinds fail terminally: a missing ACK cannot prove no execution.

use async_trait::async_trait;
use sqlx::{Pool, Row, Sqlite};

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pij_core::delivery::{CONTROL_KIND_PREFIX, DELIVERY_KIND_PREFIX, HoldExpiry};
use pij_core::error::{PijError, Result};
use pij_core::model::{DeliveryFailure, DeliveryOrigin, Job, JobId, Outcome, SeatId};
use pij_core::ports::{
    BatchEnqueue, DeferNoopReason, DeferOutcome, DeliveryAck, DeliveryEnqueue, Enqueued,
    ExtensionClaim, ExtensionLease, ParkedDelivery, Queue, ReleaseOutcome,
};

use crate::migrate::{begin_write, owned_write, require_current_schema};

/// Default duration of a human seat's event-driven answer wait.
pub const HUMAN_ANSWER_WAIT_MS: u64 = 10 * 60 * 1000;

/// A [`Queue`] backed by the SQLite store.
pub struct SqliteQueue {
    pool: Pool<Sqlite>,
    plugin_dir: Option<std::path::PathBuf>,
    claim_lease_secs: i64,
    delivered_id_capacity: i64,
    /// F260: how long a native-receiver park stays held, from `enqueued_at`.
    native_hold_secs: i64,
}

impl SqliteQueue {
    /// Wrap an open pool with its configured claim age and delivered-id bound.
    ///
    /// # Errors
    /// [`PijError::Adapter`] when either policy is zero or exceeds SQLite's
    /// signed integer range.
    pub fn new(
        pool: Pool<Sqlite>,
        claim_lease_secs: u64,
        delivered_id_capacity: usize,
    ) -> Result<Self> {
        let claim_lease_secs = i64::try_from(claim_lease_secs)
            .ok()
            .filter(|seconds| *seconds > 0)
            .ok_or_else(|| PijError::Adapter {
                adapter: "store/queue".to_string(),
                message: "claim_lease_secs must be between 1 and i64::MAX".to_string(),
            })?;
        let delivered_id_capacity = i64::try_from(delivered_id_capacity)
            .ok()
            .filter(|capacity| *capacity > 0)
            .ok_or_else(|| PijError::Adapter {
                adapter: "store/queue".to_string(),
                message: "delivered_id_capacity must be between 1 and i64::MAX".to_string(),
            })?;
        Ok(SqliteQueue {
            pool,
            plugin_dir: None,
            claim_lease_secs,
            delivered_id_capacity,
            native_hold_secs: 0,
        }
        .with_native_hold_secs(pij_core::delivery::NATIVE_HOLD_SECS))
    }

    /// F260: hold native-receiver parks for `seconds` from when they were sent
    /// instead of [`pij_core::delivery::NATIVE_HOLD_SECS`]. Zero holds nothing:
    /// a park expires as it is made. Clamped to `u32::MAX` seconds, so the
    /// deadline `enqueued_at + seconds` never overflows SQLite's integer.
    #[must_use]
    pub fn with_native_hold_secs(mut self, seconds: u64) -> Self {
        self.native_hold_secs = i64::from(u32::try_from(seconds).unwrap_or(u32::MAX));
        self
    }

    /// Bind plugin cleanup to this daemon's bg directory and retry any
    /// retirements interrupted after the claim committed.
    pub async fn with_plugin_dir(mut self, dir: std::path::PathBuf) -> Self {
        crate::plugins::prune_details(&self.pool, &dir).await;
        self.plugin_dir = Some(dir);
        self
    }

    /// How many rows are live (pending or running) — the dedupe assertion
    /// surface, and the number an operator actually wants when asking "is the
    /// queue backed up?".
    ///
    /// # Errors
    /// [`PijError::Adapter`] when the count cannot be read.
    pub async fn live_len(&self) -> Result<u64> {
        // A public read of the database is a public database operation. Review
        // found this one outside the guard while every other op had it, which is
        // how "every operation checks" quietly becomes "every operation I
        // remembered to check".
        require_current_schema(&self.pool).await?;
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE state IN ('pending', 'running')")
                .fetch_one(&self.pool)
                .await
                .map_err(adapter_error)?;
        Ok(count as u64)
    }
    async fn claim_inner(
        &self,
        kinds: &[String],
        worker: &str,
        extension_lease: Option<ExtensionLease>,
        at: u64,
        recovery_allowed: bool,
        answer: Option<pij_core::ports::AnswerFilter>,
    ) -> Result<ExtensionClaim> {
        require_current_schema(&self.pool).await?;
        if kinds.is_empty() {
            return Ok(ExtensionClaim::default());
        }
        // The kind list is data, not SQL: `json_each` expands it, so a caller can
        // never widen the query by choosing a clever kind name.
        let kinds_json = serde_json::to_string(kinds).map_err(|error| PijError::Adapter {
            adapter: "store/queue".to_string(),
            message: format!("could not encode the claim filter: {error}"),
        })?;
        let lease_secs = match extension_lease {
            Some(ExtensionLease { seconds, .. }) => i64::try_from(seconds)
                .ok()
                .filter(|seconds| *seconds > 0)
                .ok_or_else(|| PijError::Adapter {
                    adapter: "store/queue".into(),
                    message: "extension claim lease must be between 1 and i64::MAX seconds".into(),
                })?,
            None => self.claim_lease_secs,
        };
        // F234: a claim whose kinds have no live row has nothing to expire,
        // recover, park or claim, so it takes no write transaction. Any
        // pending or running row of these kinds, due or not, takes the full
        // path below unchanged: a lapsed running claim must still be
        // recovered, and a delayed or FIFO-blocked pending row still decided
        // there. Uses `jobs_claimable (state, kind, id)`.
        let live: Option<i64> = sqlx::query_scalar(LIVE_OF_KINDS_SQL)
            .bind(&kinds_json)
            .fetch_optional(&self.pool)
            .await
            .map_err(adapter_error)?;
        if live.is_none() {
            return Ok(ExtensionClaim::default());
        }
        let mut result = ExtensionClaim::default();

        let pool = self.pool.clone();
        let claim_lease_secs = self.claim_lease_secs;
        let worker = worker.to_owned();
        owned_write(async move {
        let mut tx = begin_write(&pool).await?;
        if let Some(lease) = extension_lease {
            if lease.renew_working {
                // A live busy recipient is a one-directional safety interlock:
                // age alone cannot revoke its body claim or spend its budget.
                sqlx::query(
                    "UPDATE jobs SET claimed_at = unixepoch() \
                     WHERE state = 'running' AND claimed_at <= unixepoch() - ?1 \
                       AND serial_key = ?3 AND kind = 'delivery:' || serial_key \
                       AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.command') END IS NULL \
                       AND kind IN (SELECT value FROM json_each(?2))",
                )
                .bind(lease_secs)
                .bind(&kinds_json)
                .bind(&worker)
                .execute(&mut *tx)
                .await
                .map_err(adapter_error)?;
            }
            let parked = sqlx::query(
                "UPDATE jobs SET state = 'failed', outcome = 'undelivered:lease-exhausted', \
                    lease_expirations = lease_expirations + 1, acked_at = unixepoch() \
                 WHERE state = 'running' AND claimed_at <= unixepoch() - ?1 \
                   AND lease_expirations >= 2 AND kind = 'delivery:' || serial_key \
                   AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.command') END IS NULL \
                   AND kind IN (SELECT value FROM json_each(?2)) \
                 RETURNING id, kind, serial_key, payload, dedupe_key, dedupe_origin, attempt",
            )
            .bind(lease_secs).bind(&kinds_json)
            .fetch_all(&mut *tx).await.map_err(adapter_error)?;
            for row in parked {
                result.parked.push(ParkedDelivery {
                    job_id: JobId(row.try_get::<i64, _>("id").map_err(adapter_error)? as u64),
                    job: decode_job(&row)?,
                    outcome: DeliveryFailure::LeaseExhausted,
                });
            }
            if !result.parked.is_empty() {
                pij_core::delivery::require_recovery_authority(recovery_allowed)?;
            }
            for parked in &result.parked {
                let evidence = pij_core::ports::ParkingEvidence {
                    outcome: parked.outcome,
                    reason: "three extension claim leases expired",
                    at,
                };
                for mut event in
                    pij_core::delivery::parked_events(parked.job_id, &parked.job, &evidence)?
                {
                    event.seq = Some(crate::spine::append_in_transaction(&mut tx, &event).await?);
                    result.events.push(event);
                }
            }
        }
        // Body delivery may retry a lost read acknowledgement. A control may
        // already have executed before its ACK was lost, so its expired claim
        // must instead fail with an explicitly unknown outcome. After the body
        // retry below, every remaining expired claim is terminal. Keep both
        // transitions scoped to the requested kinds and inside this transaction.
        sqlx::query(
            "UPDATE jobs \
             SET state = 'pending', worker = NULL, claimed_at = NULL, \
                 attempt = attempt + 1, lease_expirations = lease_expirations + ?3, \
                 not_before = unixepoch(), outcome = NULL \
             WHERE state = 'running' \
               AND claimed_at IS NOT NULL \
               AND claimed_at <= unixepoch() - ?1 \
               AND kind LIKE 'delivery:%' \
               AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.command') END IS NULL \
               AND kind IN (SELECT value FROM json_each(?2))",
        )
        .bind(lease_secs)
        .bind(&kinds_json)
        .bind(i64::from(extension_lease.is_some()))
        .execute(&mut *tx)
        .await
        .map_err(adapter_error)?;
        sqlx::query(
            "UPDATE jobs \
             SET state = 'failed', \
                 outcome = printf(CASE WHEN kind LIKE 'delivery:%' OR kind LIKE 'delivery-control:%' \
                                  THEN 'control claim lease expired after %d seconds for worker %s; outcome unknown: acknowledgement missing' \
                                  ELSE 'claim lease expired after %d seconds for worker %s' END, \
                                  ?1, COALESCE(worker, '<unknown>')), \
                 acked_at = unixepoch() \
             WHERE state = 'running' \
               AND claimed_at IS NOT NULL \
               AND claimed_at <= unixepoch() - ?1 \
               AND kind IN (SELECT value FROM json_each(?2))",
        )
        .bind(claim_lease_secs)
        .bind(&kinds_json)
        .execute(&mut *tx)
        .await
        .map_err(adapter_error)?;

        // Telegram rows on one chat keep FIFO even while the head backs off
        // (plan 183): a body retrying in 30 s must not be overtaken by its own
        // files. Scoped to those kinds only; every other kind still claims the
        // lowest-id ELIGIBLE row. Bounded because the worker's attempt cap ends
        // a stuck head terminally, and a failed row no longer blocks.
        let row = match &answer {
            Some(filter) => sqlx::query(
                "SELECT id, kind, serial_key, payload, dedupe_key, dedupe_origin, attempt FROM jobs \
                 WHERE state = 'pending' AND not_before <= unixepoch() AND kind IN (SELECT value FROM json_each(?1)) \
                   AND id > ?2 AND dedupe_sender = ?3 AND dedupe_origin = ?4 \
                   AND serial_key NOT IN (SELECT serial_key FROM jobs WHERE state = 'running') \
                 ORDER BY (json_extract(payload, '$.in_reply_to') IS ?5) DESC, id LIMIT 1",
            )
            .bind(&kinds_json)
            .bind(i64::try_from(filter.after.0).map_err(|_| PijError::Adapter {
                adapter: "store/queue".into(),
                message: "answer boundary exceeds the queue id range".into(),
            })?)
            .bind(filter.sender.seat.as_str())
            .bind(filter.sender.machine.as_deref().unwrap_or_default())
            .bind(&filter.sent_id),
            None => sqlx::query(CLAIM_NEXT_SQL)
                .bind(&kinds_json)
                .bind(FIFO_KIND_PATTERN),
        }
        .fetch_optional(&mut *tx)
        .await
        .map_err(adapter_error)?;

        let Some(row) = row else {
            tx.commit().await.map_err(adapter_error)?;
            return Ok(result);
        };

        let id: i64 = row.try_get("id").map_err(adapter_error)?;
        let job = decode_job(&row)?;

        // The UPDATE re-checks `state = 'pending'`, so two claimers racing on the
        // same row produce one winner and one `None` — never two workers holding
        // the same job.
        let claimed = sqlx::query(
            "UPDATE jobs \
             SET state = 'running', worker = ?2, claimed_at = unixepoch() \
             WHERE id = ?1 AND state = 'pending'",
        )
        .bind(id)
        .bind(&worker)
        .execute(&mut *tx)
        .await
        .map_err(adapter_error)?
        .rows_affected();

        tx.commit().await.map_err(adapter_error)?;

        if claimed != 0 {
            result.claimed = Some((JobId(id as u64), job));
        }
        Ok(result)
        })
        .await
    }
}

/// Kinds whose rows on one `serial_key` are claimed strictly in id order, even
/// past a head that is not yet due: the Telegram sidecar's text and file jobs,
/// which share a chat's key. A LIKE pattern, bound as data.
pub const FIFO_KIND_PATTERN: &str = "sidecar:telegram:%";

/// The claim's row selection: `?1` the JSON kind list, `?2`
/// [`FIFO_KIND_PATTERN`]. Public so the cost test explains THIS query, not a
/// copy of it.
pub const CLAIM_NEXT_SQL: &str = "SELECT id, kind, serial_key, payload, dedupe_key, dedupe_origin, attempt FROM jobs \
     WHERE state = 'pending' \
       AND not_before <= unixepoch() \
       AND kind IN (SELECT value FROM json_each(?1)) \
       AND serial_key NOT IN (SELECT serial_key FROM jobs WHERE state = 'running') \
       AND (kind NOT LIKE ?2 OR NOT EXISTS (\
           SELECT 1 FROM jobs AS earlier \
           WHERE earlier.serial_key = jobs.serial_key AND earlier.state = 'pending' \
             AND earlier.id < jobs.id AND earlier.kind LIKE ?2)) \
     ORDER BY id LIMIT 1";

/// The claim's preflight (F234): is any row of these kinds live (pending or
/// running, due or not)? `?1` the JSON kind list. Public so the cost test
/// explains THIS query.
pub const LIVE_OF_KINDS_SQL: &str = "SELECT 1 FROM jobs \
     WHERE state IN ('pending', 'running') \
       AND kind IN (SELECT value FROM json_each(?1)) \
     LIMIT 1";

/// The next instant a live row of these kinds becomes claimable on a timer
/// (F258), in epoch seconds: a pending row's `not_before`, or a running row's
/// lapse (`claimed_at + ?2`, the ordinary claim lease), whichever comes first
/// AFTER `?3`, the epoch second the caller's empty claim read the queue. An
/// instant at or before `?3` was claimable to that claim, so a row it left
/// behind (held behind its serial key's running claim) waits for that claim's
/// lapse or ack and never re-polls; one crossed since `?3` is returned, never
/// dropped (review R310-F001). `?1` the JSON kind list. Uses
/// `jobs_claimable (state, kind, id)`. Public so the cost test explains THIS
/// query.
pub const NEXT_CLAIMABLE_SQL: &str = "SELECT MIN(due) FROM (\
     SELECT CASE state WHEN 'pending' THEN not_before ELSE claimed_at + ?2 END AS due \
     FROM jobs \
     WHERE state IN ('pending', 'running') \
       AND kind IN (SELECT value FROM json_each(?1))\
     ) WHERE due > ?3";

/// [`Queue::owed_recipients`] (F259a): the seat of every open row of a
/// `delivery:` kind (`?1` the prefix, `?2` its upper bound) or a
/// `delivery-control:` kind (`?3`, `?4`). Each arm is a range seek on
/// `jobs_claimable (state, kind, id)`, one per open state, so it reads only
/// open delivery rows, never another queue's. `UNION` keeps each seat once.
/// Public so the cost test explains THIS query.
pub const OWED_RECIPIENTS_SQL: &str = "SELECT substr(kind, length(?1) + 1) AS seat \
     FROM jobs INDEXED BY jobs_claimable \
     WHERE state IN ('pending', 'running') AND kind >= ?1 AND kind < ?2 \
     UNION \
     SELECT substr(kind, length(?3) + 1) \
     FROM jobs INDEXED BY jobs_claimable \
     WHERE state IN ('pending', 'running') AND kind >= ?3 AND kind < ?4 \
     ORDER BY seat";

/// The least string above every string that starts with `prefix`: its last
/// character, one higher (the kind prefixes end in `:`, so `;`).
pub fn prefix_bound(prefix: &str) -> String {
    let mut bound = prefix.to_string();
    let last = bound.pop().expect("a kind prefix is never empty");
    bound.push(
        char::from_u32(u32::from(last) + 1).expect("the next character after a prefix's last"),
    );
    bound
}

/// The absolute deadline `delay` from now, in whole epoch seconds rounded UP:
/// the queue compares whole seconds, and truncating released a 100 ms retry
/// at once and a 1 s retry up to a second early (plan 183). Zero stays
/// immediately eligible.
fn not_before_after(delay: Duration, what: &str) -> Result<i64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| PijError::Adapter {
            adapter: "store/queue".to_string(),
            message: format!("cannot schedule a {what} before the Unix epoch: {error}"),
        })?;
    now.checked_add(delay)
        .and_then(|deadline| {
            deadline
                .as_secs()
                .checked_add(u64::from(!delay.is_zero() && deadline.subsec_nanos() != 0))
        })
        .and_then(|seconds| i64::try_from(seconds).ok())
        .ok_or_else(|| PijError::Adapter {
            adapter: "store/queue".to_string(),
            message: format!("{what} deadline exceeds SQLite's integer timestamp range"),
        })
}

fn adapter_error(error: sqlx::Error) -> PijError {
    PijError::Adapter {
        adapter: "store/queue".to_string(),
        message: error.to_string(),
    }
}

fn sql_ms(ms: u64) -> Result<i64> {
    i64::try_from(ms).map_err(|_| PijError::Adapter {
        adapter: "store/queue".into(),
        message: "timestamp exceeds SQLite's integer range".into(),
    })
}

pub(crate) fn decode_fyi(
    row: &sqlx::sqlite::SqliteRow,
    recipient: &SeatId,
) -> Result<pij_core::fyi::HeldFyi> {
    Ok(pij_core::fyi::HeldFyi {
        id: row.try_get("id").map_err(adapter_error)?,
        recipient: recipient.clone(),
        sender: SeatId(row.try_get("sender").map_err(adapter_error)?),
        // '' is a local FYI: the column is part of the primary key, so NOT NULL.
        from_machine: Some(row.try_get::<String, _>("origin").map_err(adapter_error)?)
            .filter(|origin| !origin.is_empty()),
        body: row.try_get("body").map_err(adapter_error)?,
        held_at_ms: row.try_get::<i64, _>("held_at_ms").map_err(adapter_error)? as u64,
    })
}

/// The origin column's '' is a local job or message (plan 164 review F02).
fn origin_column(origin: String) -> Option<String> {
    Some(origin).filter(|origin| !origin.is_empty())
}

/// F270: a job's sender seat, exactly as migration 0050 derives
/// `jobs.dedupe_sender`: a delivery payload's `from`, '' for any other kind.
fn job_sender(job: &Job) -> String {
    payload_sender(&job.kind, &job.payload)
}

fn payload_sender(kind: &str, payload: &str) -> String {
    if !(kind.starts_with("delivery:") || kind.starts_with("delivery-control:")) {
        return String::new();
    }
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()
        .and_then(|payload| payload.get("from")?.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// F270: the delivered ledger's origin for one message: (recipient, sender
/// machine, msg_id) and its sender seat, or a row from before 0050 (sender
/// '', any sender: a brake, so a retry across the upgrade is still one
/// message). Binds: ?1 recipient, ?2 msg_id, ?3 sender machine, ?4 sender.
const LEDGER_ORIGIN_SQL: &str = "SELECT origin FROM delivered_messages \
     WHERE recipient = ?1 AND sender_machine = ?3 AND msg_id = ?2 AND sender_seat IN (?4, '')";

/// F270 (b): what an ended native hold's message still has: a delivery, a live
/// copy, an unexpired held copy. Each is one seek: the ledger's unique key,
/// the live unique index, and the unexpired range of `jobs_native_held`, so
/// the message's expired or finished history is never visited. Binds: ?1
/// kind, ?2 recipient, ?3 msg_id, ?4 sender machine, ?5 sender, ?6 this job.
const HOLD_EXPIRY_PROBE_SQL: &str = "SELECT EXISTS (SELECT 1 FROM delivered_messages \
         WHERE recipient = ?2 AND sender_machine = ?4 AND msg_id = ?3 \
           AND sender_seat IN (?5, '')), \
       EXISTS (SELECT 1 FROM jobs INDEXED BY jobs_dedupe_live \
         WHERE kind = ?1 AND dedupe_origin = ?4 AND dedupe_key = ?3 \
           AND dedupe_sender = ?5 AND state IN ('pending', 'running')), \
       EXISTS (SELECT 1 FROM jobs INDEXED BY jobs_native_held \
         WHERE kind = ?1 AND dedupe_origin = ?4 AND dedupe_key = ?3 \
           AND dedupe_sender = ?5 AND not_before > unixepoch() AND id != ?6 \
           AND state = 'failed' \
           AND outcome = 'undelivered:native-receiver-unavailable')";

/// F276: the open delivery jobs of the given recipients that are still
/// tombstoned before the cutoff, oldest first. Each recipient is one seats
/// primary-key seek and one equality seek of its open jobs (`jobs_claimable
/// (state, kind)` or `jobs_serial (serial_key, state)`), so the cost follows
/// the chosen seats and their open jobs, never the queue's history.
/// Binds: ?1 recipients (JSON array), ?2 tombstoned-before (Unix ms), ?3 limit.
const RETIRABLE_JOBS_SQL: &str = "SELECT j.id, j.kind, j.serial_key, j.payload, j.dedupe_key, \
            j.dedupe_origin, j.attempt \
     FROM jobs j JOIN seats s ON s.id = j.serial_key \
     WHERE s.id IN (SELECT value FROM json_each(?1)) \
       AND s.tombstoned_at IS NOT NULL AND s.tombstoned_at < ?2 \
       AND j.state IN ('pending', 'running') \
       AND j.kind IN ('delivery:' || s.id, 'delivery-control:' || s.id) \
     ORDER BY j.id LIMIT ?3";

fn decode_job(row: &sqlx::sqlite::SqliteRow) -> Result<Job> {
    Ok(Job {
        kind: row.try_get("kind").map_err(adapter_error)?,
        serial_key: row.try_get("serial_key").map_err(adapter_error)?,
        payload: row.try_get("payload").map_err(adapter_error)?,
        dedupe_key: row.try_get("dedupe_key").map_err(adapter_error)?,
        dedupe_origin: origin_column(row.try_get("dedupe_origin").map_err(adapter_error)?),
        attempt: row
            .try_get::<i64, _>("attempt")
            .map_err(adapter_error)?
            .max(0) as u32,
    })
}

impl SqliteQueue {
    /// One transaction: the carrier row, the FYI transition and its receipt
    /// commit together or not at all (plan 158 review HIGH-1). With
    /// `require_fyis` (a plan 159 flush), claiming nothing rolls back and
    /// returns `None`: the carrier exists only for what it carries.
    async fn carrying_enqueue(
        &self,
        job: Job,
        via: &str,
        at: u64,
        attach: pij_core::ports::AttachFyis,
        require_fyis: bool,
    ) -> Result<(Option<DeliveryEnqueue>, Vec<pij_core::model::Event>)> {
        require_current_schema(&self.pool).await?;
        require_delivery_job(&job)?;
        let pool = self.pool.clone();
        let plugin_dir = self.plugin_dir.clone();
        let via = via.to_owned();
        owned_write(async move {
            // One transaction: the carrier row, the FYI transition and its receipt
            // commit together or not at all (plan 158 review HIGH-1).
            let mut tx = begin_write(&pool).await?;
            let sender = job_sender(&job);
            require_sender(&sender)?;
            let delivered_origin: Option<String> = sqlx::query_scalar(LEDGER_ORIGIN_SQL)
            .bind(&job.serial_key)
            .bind(&job.dedupe_key)
            .bind(job.dedupe_origin.as_deref().unwrap_or_default())
            .bind(&sender)
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?;
            if let Some(origin) = delivered_origin {
                let origin = decode_origin(&origin)?;
                tx.commit().await.map_err(adapter_error)?;
                return Ok((Some(DeliveryEnqueue::AlreadyDelivered(origin)), Vec::new()));
            }
            // A retry of a message that is still queued keeps the queued body, so
            // it must not claim anything that body will never carry.
            let live: Option<(i64, i64)> = sqlx::query_as(
                "SELECT id, not_before FROM jobs WHERE kind = ?1 AND dedupe_key = ?2 \
               AND dedupe_origin = ?3 AND dedupe_sender = ?4 AND state IN ('pending', 'running') \
               ORDER BY id LIMIT 1",
            )
            .bind(&job.kind)
            .bind(&job.dedupe_key)
            .bind(job.dedupe_origin.as_deref().unwrap_or_default())
            .bind(&sender)
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?;
            if let Some((id, not_before)) = live {
                tx.commit().await.map_err(adapter_error)?;
                return Ok((
                    Some(DeliveryEnqueue::Queued {
                        job_id: JobId(id as u64),
                        not_before_ms: (not_before.max(0) as u64).saturating_mul(1_000),
                    }),
                    Vec::new(),
                ));
            }
            let recipient = SeatId(job.serial_key.clone());
            let rows = sqlx::query(
                "UPDATE fyis SET state = 'delivered', settled_at_ms = ?2, settled_via = ?3 \
                 WHERE recipient = ?1 AND state = 'pending' \
                 RETURNING id, origin, sender, body, held_at_ms, plugin_events IS NOT NULL AS details",
            )
            .bind(recipient.as_str())
            .bind(sql_ms(at)?)
            .bind(&via)
            .fetch_all(&mut *tx)
            .await
            .map_err(adapter_error)?;
            let mut fyis = rows
                .iter()
                .map(|row| decode_fyi(row, &recipient))
                .collect::<Result<Vec<_>>>()?;
            fyis.sort_by(|a, b| a.held_at_ms.cmp(&b.held_at_ms).then(a.id.cmp(&b.id)));
            if require_fyis && fyis.is_empty() {
                // Dropping the transaction rolls it back: nothing to carry.
                return Ok((None, Vec::new()));
            }
            let payload = if fyis.is_empty() {
                job.payload.clone()
            } else {
                attach(&job.payload, &fyis)?
            };
            // The row's identity is derived from what is stored (F270): the
            // carried payload must still name the same sender, or a retry of
            // this message would no longer find it.
            if payload_sender(&job.kind, &payload) != sender {
                return Err(PijError::Adapter {
                    adapter: "store/queue".to_string(),
                    message: "attaching FYIs must keep the message's sender".to_string(),
                });
            }
            let (id, not_before): (i64, i64) = sqlx::query_as(
                "INSERT INTO jobs (kind, serial_key, payload, dedupe_key, dedupe_origin, enqueued_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, unixepoch()) RETURNING id, not_before",
            )
            .bind(&job.kind)
            .bind(&job.serial_key)
            .bind(&payload)
            .bind(&job.dedupe_key)
            .bind(job.dedupe_origin.as_deref().unwrap_or_default())
            .fetch_one(&mut *tx)
            .await
            .map_err(adapter_error)?;
            let mut events = Vec::new();
            if !fyis.is_empty() {
                let ids: Vec<String> = fyis.iter().map(|fyi| fyi.id.clone()).collect();
                let mut event = pij_core::fyi::delivered_event(&recipient, &ids, &via, at);
                event.seq = Some(crate::spine::append_in_transaction(&mut tx, &event).await?);
                events.push(event);
            }
            tx.commit().await.map_err(adapter_error)?;
            if let Some(dir)=plugin_dir && rows.iter().any(|row|row.get::<bool,_>("details")){
                crate::plugins::prune_details(&pool,&dir).await;
            }
            Ok((
                Some(DeliveryEnqueue::Queued {
                    job_id: JobId(id as u64),
                    not_before_ms: (not_before.max(0) as u64).saturating_mul(1_000),
                }),
                events,
            ))
        })
        .await
    }
}

#[async_trait]
impl Queue for SqliteQueue {
    async fn enqueue(&self, job: Job) -> Result<JobId> {
        require_current_schema(&self.pool).await?;
        // `ON CONFLICT ... DO NOTHING` against the partial index, then read the
        // live row back. Both statements run in ONE transaction so a concurrent
        // enqueue cannot slip between them and leave this caller with no id.
        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;

            sqlx::query(
                "INSERT INTO jobs (kind, serial_key, payload, dedupe_key, dedupe_origin, enqueued_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, unixepoch()) ON CONFLICT DO NOTHING",
            )
            .bind(&job.kind)
            .bind(&job.serial_key)
            .bind(&job.payload)
            .bind(&job.dedupe_key)
            .bind(job.dedupe_origin.as_deref().unwrap_or_default())
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?;

            let id: i64 = sqlx::query_scalar(
                // Scoped by KIND and sender as well as key, matching the index:
                // the read-back must find the row this insert collapsed onto, and
                // a global lookup would hand back a live row for a DIFFERENT
                // recipient (review F5) or sender (F270) that shares a
                // caller-chosen msg_id.
                "SELECT id FROM jobs WHERE kind = ?1 AND dedupe_key = ?2 \
               AND dedupe_origin = ?3 AND dedupe_sender = ?4 AND state IN ('pending', 'running') \
             ORDER BY id LIMIT 1",
            )
            .bind(&job.kind)
            .bind(&job.dedupe_key)
            .bind(job.dedupe_origin.as_deref().unwrap_or_default())
            .bind(job_sender(&job))
            .fetch_one(&mut *tx)
            .await
            .map_err(adapter_error)?;

            tx.commit().await.map_err(adapter_error)?;
            Ok(JobId(id as u64))
        })
        .await
    }

    /// One transaction for the whole batch: an error or a conflict on any row
    /// rolls back every row before it (plan 183 N1/N3).
    async fn enqueue_all(&self, jobs: Vec<Job>) -> Result<BatchEnqueue> {
        require_current_schema(&self.pool).await?;
        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let mut queued = Vec::with_capacity(jobs.len());
            for (index, job) in jobs.iter().enumerate() {
                let inserted: Option<i64> = sqlx::query_scalar(
                    "INSERT INTO jobs (kind, serial_key, payload, dedupe_key, dedupe_origin, enqueued_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, unixepoch()) ON CONFLICT DO NOTHING RETURNING id",
                )
                .bind(&job.kind)
                .bind(&job.serial_key)
                .bind(&job.payload)
                .bind(&job.dedupe_key)
                .bind(job.dedupe_origin.as_deref().unwrap_or_default())
                .fetch_optional(&mut *tx)
                .await
                .map_err(adapter_error)?;
                if let Some(id) = inserted {
                    queued.push(Enqueued {
                        id: JobId(id as u64),
                        fresh: true,
                    });
                    continue;
                }
                // The same scoped read-back as `enqueue`, so a collapse lands
                // on exactly the row `enqueue` would have answered with.
                let (id, live_payload): (i64, String) = sqlx::query_as(
                    "SELECT id, payload FROM jobs WHERE kind = ?1 AND dedupe_key = ?2 \
                     AND dedupe_origin = ?3 AND dedupe_sender = ?4 \
                     AND state IN ('pending', 'running') ORDER BY id LIMIT 1",
                )
                .bind(&job.kind)
                .bind(&job.dedupe_key)
                .bind(job.dedupe_origin.as_deref().unwrap_or_default())
                .bind(job_sender(job))
                .fetch_one(&mut *tx)
                .await
                .map_err(adapter_error)?;
                if live_payload != job.payload {
                    tx.rollback().await.map_err(adapter_error)?;
                    return Ok(BatchEnqueue::Conflict {
                        index,
                        id: JobId(id as u64),
                        live_payload,
                    });
                }
                queued.push(Enqueued {
                    id: JobId(id as u64),
                    fresh: false,
                });
            }
            tx.commit().await.map_err(adapter_error)?;
            Ok(BatchEnqueue::Queued(queued))
        })
        .await
    }

    async fn enqueue_delivery(&self, job: Job) -> Result<DeliveryEnqueue> {
        require_current_schema(&self.pool).await?;
        require_delivery_job(&job)?;
        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let sender = job_sender(&job);
            require_sender(&sender)?;

            let delivered_origin: Option<String> = sqlx::query_scalar(LEDGER_ORIGIN_SQL)
            .bind(&job.serial_key)
            .bind(&job.dedupe_key)
            .bind(job.dedupe_origin.as_deref().unwrap_or_default())
            .bind(&sender)
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?;
            if let Some(origin) = delivered_origin {
                let origin = decode_origin(&origin)?;
                tx.commit().await.map_err(adapter_error)?;
                return Ok(DeliveryEnqueue::AlreadyDelivered(origin));
            }

            sqlx::query(
                "INSERT INTO jobs (kind, serial_key, payload, dedupe_key, dedupe_origin, enqueued_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, unixepoch()) ON CONFLICT DO NOTHING",
            )
            .bind(&job.kind)
            .bind(&job.serial_key)
            .bind(&job.payload)
            .bind(&job.dedupe_key)
            .bind(job.dedupe_origin.as_deref().unwrap_or_default())
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?;

            let (id, not_before): (i64, i64) = sqlx::query_as(
                "SELECT id, not_before FROM jobs WHERE kind = ?1 AND dedupe_key = ?2 \
               AND dedupe_origin = ?3 AND dedupe_sender = ?4 AND state IN ('pending', 'running') \
               ORDER BY id LIMIT 1",
            )
            .bind(&job.kind)
            .bind(&job.dedupe_key)
            .bind(job.dedupe_origin.as_deref().unwrap_or_default())
            .bind(&sender)
            .fetch_one(&mut *tx)
            .await
            .map_err(adapter_error)?;

            tx.commit().await.map_err(adapter_error)?;
            Ok(DeliveryEnqueue::Queued {
                job_id: JobId(id as u64),
                not_before_ms: (not_before.max(0) as u64).saturating_mul(1_000),
            })
        })
        .await
    }

    async fn claim(&self, kinds: &[String], worker: &str) -> Result<Option<(JobId, Job)>> {
        Ok(self
            .claim_inner(kinds, worker, None, 0, true, None)
            .await?
            .claimed)
    }

    async fn answer_boundary(&self) -> Result<JobId> {
        require_current_schema(&self.pool).await?;
        let id: i64 = sqlx::query_scalar("SELECT coalesce(max(id), 0) FROM jobs")
            .fetch_one(&self.pool)
            .await
            .map_err(adapter_error)?;
        Ok(JobId(id as u64))
    }

    async fn claim_answer(
        &self,
        seat: &SeatId,
        filter: &pij_core::ports::AnswerFilter,
    ) -> Result<Option<(JobId, Job)>> {
        let kinds = [pij_core::delivery::delivery_kind(seat)];
        Ok(self
            .claim_inner(&kinds, seat.as_str(), None, 0, true, Some(filter.clone()))
            .await?
            .claimed)
    }

    async fn claim_extension(
        &self,
        kinds: &[String],
        worker: &str,
        lease: ExtensionLease,
        at: u64,
        _spine: &dyn pij_core::ports::Spine,
        recovery_allowed: bool,
    ) -> Result<ExtensionClaim> {
        self.claim_inner(kinds, worker, Some(lease), at, recovery_allowed, None)
            .await
    }

    async fn peek_parked(&self, kinds: &[String]) -> Result<Vec<ParkedDelivery>> {
        require_current_schema(&self.pool).await?;
        let kinds = serde_json::to_string(kinds).map_err(|error| PijError::Adapter {
            adapter: "store/queue".into(),
            message: error.to_string(),
        })?;
        let rows = sqlx::query(
            "SELECT id, kind, serial_key, payload, dedupe_key, dedupe_origin, attempt, outcome FROM jobs \
             WHERE state = 'failed' AND kind IN (SELECT value FROM json_each(?1)) \
               AND outcome IN ('undelivered:lease-exhausted', 'undelivered:harness-swallowed', \
                               'undelivered:operator-released', 'undelivered:native-receiver-unavailable') ORDER BY id",
        )
        .bind(kinds)
        .fetch_all(&self.pool)
        .await
        .map_err(adapter_error)?;
        rows.iter()
            .map(|row| {
                let outcome = match row.try_get::<&str, _>("outcome").map_err(adapter_error)? {
                    "undelivered:lease-exhausted" => DeliveryFailure::LeaseExhausted,
                    "undelivered:harness-swallowed" => DeliveryFailure::HarnessSwallowed,
                    "undelivered:native-receiver-unavailable" => {
                        DeliveryFailure::NativeReceiverUnavailable
                    }
                    _ => DeliveryFailure::OperatorReleased,
                };
                Ok(ParkedDelivery {
                    job_id: JobId(row.try_get::<i64, _>("id").map_err(adapter_error)? as u64),
                    job: decode_job(row)?,
                    outcome,
                })
            })
            .collect()
    }

    async fn recover_native_delivery(&self, job: JobId, recipient: &SeatId) -> Result<bool> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok(false);
        };
        let pool = self.pool.clone();
        let recipient = recipient.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let changed = sqlx::query(
                "UPDATE jobs SET state = 'pending', worker = NULL, claimed_at = NULL, \
                 acked_at = NULL, outcome = NULL, attempt = attempt + 1, not_before = unixepoch() \
             WHERE id = ?1 AND serial_key = ?2 AND kind = 'delivery:' || serial_key \
               AND state = 'failed' AND outcome = 'undelivered:native-receiver-unavailable' \
               AND NOT EXISTS (SELECT 1 FROM jobs live WHERE live.id != jobs.id \
                   AND live.kind = jobs.kind AND live.state IN ('pending', 'running') \
                   AND live.dedupe_key = jobs.dedupe_key AND live.dedupe_origin = jobs.dedupe_origin \
                   AND live.dedupe_sender = jobs.dedupe_sender) \
               AND NOT EXISTS (SELECT 1 FROM delivered_messages \
                   WHERE recipient = jobs.serial_key AND msg_id = jobs.dedupe_key \
                   AND sender_machine = jobs.dedupe_origin \
                   AND sender_seat IN (jobs.dedupe_sender, ''))",
            )
            .bind(id)
            .bind(recipient.as_str())
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?
            .rows_affected();
            tx.commit().await.map_err(adapter_error)?;
            Ok(changed == 1)
        })
        .await
    }

    async fn recover_held_native_deliveries(
        &self,
        recipient: &SeatId,
    ) -> Result<Vec<(JobId, Job)>> {
        require_current_schema(&self.pool).await?;
        let pool = self.pool.clone();
        let recipient = recipient.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            // `jobs_serial (serial_key, state)`: this recipient's failed rows only.
            let held: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM jobs WHERE serial_key = ?1 AND state = 'failed' \
                   AND kind = 'delivery:' || serial_key \
                   AND outcome = 'undelivered:native-receiver-unavailable' \
                   AND not_before > unixepoch() ORDER BY id",
            )
            .bind(recipient.as_str())
            .fetch_all(&mut *tx)
            .await
            .map_err(adapter_error)?;
            let mut recovered = Vec::with_capacity(held.len());
            // One statement per row, in order, in one transaction: a later row
            // sees an earlier one's live copy of the same message and stays.
            for id in held {
                let row = sqlx::query(
                    "UPDATE jobs SET state = 'pending', worker = NULL, claimed_at = NULL, \
                     acked_at = NULL, outcome = NULL, attempt = attempt + 1, not_before = unixepoch() \
                 WHERE id = ?1 AND state = 'failed' \
                   AND outcome = 'undelivered:native-receiver-unavailable' \
                   AND not_before > unixepoch() \
                   AND NOT EXISTS (SELECT 1 FROM jobs live WHERE live.id != jobs.id \
                       AND live.kind = jobs.kind \
                       AND live.state IN ('pending', 'running') AND live.dedupe_key = jobs.dedupe_key \
                       AND live.dedupe_origin = jobs.dedupe_origin \
                       AND live.dedupe_sender = jobs.dedupe_sender) \
                   AND NOT EXISTS (SELECT 1 FROM delivered_messages \
                       WHERE recipient = jobs.serial_key AND msg_id = jobs.dedupe_key \
                       AND sender_machine = jobs.dedupe_origin \
                       AND sender_seat IN (jobs.dedupe_sender, '')) \
                 RETURNING kind, serial_key, payload, dedupe_key, dedupe_origin, attempt",
                )
                .bind(id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(adapter_error)?;
                if let Some(row) = row {
                    recovered.push((JobId(id as u64), decode_job(&row)?));
                }
            }
            tx.commit().await.map_err(adapter_error)?;
            Ok(recovered)
        })
        .await
    }

    async fn held_native_count(&self, recipient: &SeatId) -> Result<u64> {
        require_current_schema(&self.pool).await?;
        // A held copy of a message already delivered (a same-id resend) will
        // never be recovered, so it does not count against the limit.
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM jobs WHERE serial_key = ?1 AND state = 'failed' \
               AND kind = 'delivery:' || serial_key \
               AND outcome = 'undelivered:native-receiver-unavailable' \
               AND not_before > unixepoch() \
               AND NOT EXISTS (SELECT 1 FROM delivered_messages \
                   WHERE recipient = jobs.serial_key AND msg_id = jobs.dedupe_key \
                   AND sender_machine = jobs.dedupe_origin \
                   AND sender_seat IN (jobs.dedupe_sender, ''))",
        )
        .bind(recipient.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(adapter_error)?;
        Ok(u64::try_from(count).unwrap_or_default())
    }

    async fn expire_native_hold(&self, job: JobId, recipient: &SeatId) -> Result<HoldExpiry> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok(HoldExpiry::Settled);
        };
        let pool = self.pool.clone();
        let recipient = recipient.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            // Ending the hold and deciding the notice share one transaction: a
            // body recovered first is pending (settled, no notice); one expired
            // first is never recovered (`not_before > unixepoch()` fails from now on).
            let Some(row) = sqlx::query(
                "UPDATE jobs SET not_before = min(not_before, unixepoch()) \
                 WHERE id = ?1 AND serial_key = ?2 AND kind = 'delivery:' || serial_key \
                   AND state = 'failed' AND outcome = 'undelivered:native-receiver-unavailable' \
                 RETURNING kind, serial_key, dedupe_key, dedupe_origin, dedupe_sender",
            )
            .bind(id)
            .bind(recipient.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?
            else {
                tx.commit().await.map_err(adapter_error)?;
                return Ok(HoldExpiry::Settled);
            };
            let column = |name| row.try_get::<&str, _>(name).map_err(adapter_error);
            let (kind, serial_key) = (column("kind")?, column("serial_key")?);
            let (key, origin, sender) = (
                column("dedupe_key")?,
                column("dedupe_origin")?,
                column("dedupe_sender")?,
            );
            let (delivered, live, held): (bool, bool, bool) = sqlx::query_as(HOLD_EXPIRY_PROBE_SQL)
                .bind(kind)
                .bind(serial_key)
                .bind(key)
                .bind(origin)
                .bind(sender)
                .bind(id)
                .fetch_one(&mut *tx)
                .await
                .map_err(adapter_error)?;
            tx.commit().await.map_err(adapter_error)?;
            // Another copy (a same-id resend) still on its way may arrive, and
            // is told on its own: decide again once it settles.
            Ok(if delivered {
                HoldExpiry::Settled
            } else if live || held {
                HoldExpiry::Deferred
            } else {
                HoldExpiry::Owed
            })
        })
        .await
    }

    async fn park_delivery(
        &self,
        job: JobId,
        recipient: &SeatId,
        attempt: u32,
        evidence: &pij_core::ports::ParkingEvidence<'_>,
        _spine: &dyn pij_core::ports::Spine,
    ) -> Result<(Option<Job>, Vec<pij_core::model::Event>)> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok((None, Vec::new()));
        };
        let pool = self.pool.clone();
        let claim_lease_secs = self.claim_lease_secs;
        let native_hold_secs = self.native_hold_secs;
        let recipient = recipient.clone();
        let outcome = evidence.outcome;
        let reason = evidence.reason.to_owned();
        let at = evidence.at;
        owned_write(async move {
        let evidence = pij_core::ports::ParkingEvidence {
            outcome,
            reason: &reason,
            at,
        };
        let mut tx = begin_write(&pool).await?;
        // F260: a native-receiver park is held until `enqueued_at` plus the
        // hold, in `not_before` (0 on every other parked row, and on rows
        // parked before F260, which are therefore never held).
        let row = sqlx::query(
            "UPDATE jobs SET state = 'failed', outcome = ?4, acked_at = unixepoch(), \
                 not_before = CASE WHEN ?4 = 'undelivered:native-receiver-unavailable' \
                     THEN enqueued_at + ?6 ELSE not_before END \
             WHERE id = ?1 AND serial_key = ?2 \
               AND (state = 'running' OR (state = 'pending' AND ?4 = 'undelivered:native-receiver-unavailable')) \
               AND kind = 'delivery:' || serial_key AND attempt = ?3 \
               AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.command') END IS NULL \
               AND (?4 != 'undelivered:native-receiver-unavailable' OR state != 'running' \
                   OR worker != 'native-cli:' || serial_key OR claimed_at <= unixepoch() - ?5) \
               AND NOT EXISTS (SELECT 1 FROM jobs earlier \
                   WHERE earlier.serial_key = jobs.serial_key AND earlier.id < jobs.id \
                     AND earlier.kind != 'delivery-control:' || jobs.serial_key \
                     AND earlier.state IN ('pending', 'running')) \
             RETURNING kind, serial_key, payload, dedupe_key, dedupe_origin, attempt, not_before",
        ).bind(id).bind(recipient.as_str()).bind(i64::from(attempt)).bind(evidence.outcome.as_str())
            .bind(claim_lease_secs).bind(native_hold_secs)
            .fetch_optional(&mut *tx).await.map_err(adapter_error)?;
        let job = row.as_ref().map(decode_job).transpose()?;
        let mut events = Vec::new();
        if let (Some(parked), Some(row)) = (&job, &row) {
            let parked_events = if outcome == DeliveryFailure::NativeReceiverUnavailable {
                let held_until: i64 = row.try_get("not_before").map_err(adapter_error)?;
                pij_core::delivery::held_parked_events(
                    JobId(id as u64),
                    parked,
                    &evidence,
                    u64::try_from(held_until).unwrap_or_default().saturating_mul(1_000),
                )?
            } else {
                pij_core::delivery::parked_events(JobId(id as u64), parked, &evidence)?
            };
            for mut event in parked_events {
                event.seq = Some(crate::spine::append_in_transaction(&mut tx, &event).await?);
                events.push(event);
            }
        }
        tx.commit().await.map_err(adapter_error)?;
        Ok((job, events))
        })
        .await
    }

    async fn live_payloads(&self, kinds: &[String]) -> Result<Vec<String>> {
        require_current_schema(&self.pool).await?;
        let kinds_json = serde_json::to_string(kinds).map_err(|error| PijError::Adapter {
            adapter: "store/queue".to_string(),
            message: format!("could not encode the live-payload filter: {error}"),
        })?;
        // `jobs_claimable (state, kind, id)` serves both states.
        sqlx::query_scalar(
            "SELECT payload FROM jobs WHERE state IN ('pending', 'running') \
             AND kind IN (SELECT value FROM json_each(?1))",
        )
        .bind(&kinds_json)
        .fetch_all(&self.pool)
        .await
        .map_err(adapter_error)
    }

    async fn peek(&self, kinds: &[String]) -> Result<Option<(JobId, Job)>> {
        require_current_schema(&self.pool).await?;
        if kinds.is_empty() {
            return Ok(None);
        }
        let kinds_json = serde_json::to_string(kinds).map_err(|error| PijError::Adapter {
            adapter: "store/queue".to_string(),
            message: format!("could not encode the peek filter: {error}"),
        })?;
        let row = sqlx::query(
            "SELECT id, kind, serial_key, payload, dedupe_key, dedupe_origin, attempt FROM jobs \
             WHERE state IN ('pending', 'running') \
               AND kind IN (SELECT value FROM json_each(?1)) \
             ORDER BY id LIMIT 1",
        )
        .bind(&kinds_json)
        .fetch_optional(&self.pool)
        .await
        .map_err(adapter_error)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let id = row.try_get::<i64, _>("id").map_err(adapter_error)?;
        let job = Job {
            kind: row.try_get("kind").map_err(adapter_error)?,
            serial_key: row.try_get("serial_key").map_err(adapter_error)?,
            payload: row.try_get("payload").map_err(adapter_error)?,
            dedupe_key: row.try_get("dedupe_key").map_err(adapter_error)?,
            dedupe_origin: origin_column(row.try_get("dedupe_origin").map_err(adapter_error)?),
            attempt: row
                .try_get::<i64, _>("attempt")
                .map_err(adapter_error)?
                .max(0) as u32,
        };
        Ok(Some((JobId(id as u64), job)))
    }

    async fn owed_recipients(&self) -> Result<Option<Vec<SeatId>>> {
        require_current_schema(&self.pool).await?;
        let seats: Vec<String> = sqlx::query_scalar(OWED_RECIPIENTS_SQL)
            .bind(DELIVERY_KIND_PREFIX)
            .bind(prefix_bound(DELIVERY_KIND_PREFIX))
            .bind(CONTROL_KIND_PREFIX)
            .bind(prefix_bound(CONTROL_KIND_PREFIX))
            .fetch_all(&self.pool)
            .await
            .map_err(adapter_error)?;
        Ok(Some(seats.into_iter().map(SeatId::from).collect()))
    }

    async fn next_claimable_in(
        &self,
        kinds: &[String],
        since: SystemTime,
    ) -> Result<Option<Duration>> {
        require_current_schema(&self.pool).await?;
        if kinds.is_empty() {
            return Ok(None);
        }
        let kinds_json = serde_json::to_string(kinds).map_err(|error| PijError::Adapter {
            adapter: "store/queue".to_string(),
            message: format!("could not encode the next-claimable filter: {error}"),
        })?;
        // Whole seconds, floored as `unixepoch()` floors: the claim that read
        // the queue at or after `since` saw every row due by this second.
        let since = since
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_secs()).ok())
            .unwrap_or(0);
        let due: Option<i64> = sqlx::query_scalar(NEXT_CLAIMABLE_SQL)
            .bind(&kinds_json)
            .bind(self.claim_lease_secs)
            .bind(since)
            .fetch_one(&self.pool)
            .await
            .map_err(adapter_error)?;
        // The queue compares whole epoch seconds: a row due at `due` is
        // claimable from the start of that second. Read the clock the way
        // `not_before_after` does; an instant already passed is due now.
        Ok(due.map(|due| {
            let at = UNIX_EPOCH + Duration::from_secs(u64::try_from(due).unwrap_or(0));
            at.duration_since(SystemTime::now())
                .unwrap_or(Duration::ZERO)
        }))
    }

    async fn claimed_delivery(&self, job: JobId) -> Result<Option<Job>> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok(None);
        };
        let row = sqlx::query(
            "SELECT kind, serial_key, payload, dedupe_key, dedupe_origin, attempt FROM jobs \
             WHERE id = ?1 AND state = 'running' AND kind = 'delivery:' || serial_key",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(adapter_error)?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(Job {
            kind: row.try_get("kind").map_err(adapter_error)?,
            serial_key: row.try_get("serial_key").map_err(adapter_error)?,
            payload: row.try_get("payload").map_err(adapter_error)?,
            dedupe_key: row.try_get("dedupe_key").map_err(adapter_error)?,
            dedupe_origin: origin_column(row.try_get("dedupe_origin").map_err(adapter_error)?),
            attempt: row
                .try_get::<i64, _>("attempt")
                .map_err(adapter_error)?
                .max(0) as u32,
        }))
    }

    async fn terminal_delivery_state(
        &self,
        job: JobId,
        recipient: &SeatId,
    ) -> Result<Option<&'static str>> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok(None);
        };
        let row = sqlx::query(
            "SELECT state FROM jobs WHERE id = ?1 AND serial_key = ?2 \
             AND state IN ('done', 'failed') AND kind = 'delivery:' || serial_key \
             AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.to') END = ?2 \
             AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.command') END IS NULL",
        )
        .bind(id)
        .bind(recipient.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(adapter_error)?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(
            match row.try_get::<&str, _>("state").map_err(adapter_error)? {
                "done" => Some("done"),
                "failed" => Some("failed"),
                _ => None,
            },
        )
    }

    async fn heartbeat_delivery(
        &self,
        job: JobId,
        recipient: &SeatId,
        attempt: u32,
    ) -> Result<bool> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok(false);
        };
        let changed = sqlx::query(
            "UPDATE jobs SET claimed_at = unixepoch() \
             WHERE id = ?1 AND state = 'running' AND serial_key = ?2 AND attempt = ?3 \
               AND kind = 'delivery:' || serial_key \
               AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.to') END = ?2 \
               AND CASE WHEN json_valid(payload) THEN json_extract(payload, '$.command') END IS NULL",
        )
        .bind(id)
        .bind(recipient.as_str())
        .bind(i64::from(attempt))
        .execute(&self.pool)
        .await
        .map_err(adapter_error)?
        .rows_affected();
        Ok(changed != 0)
    }

    /// R4-AMEND-1: pending again, counted, and not before `delay` has passed —
    /// all in ONE transaction, because the whole point is that no crash window
    /// exists between "this attempt failed" and "it will be tried again".
    async fn retry(&self, job: JobId, delay: Duration) -> Result<()> {
        require_current_schema(&self.pool).await?;
        // Zero keeps the database clock, exactly as before; a positive delay is
        // never released early.
        let not_before = if delay.is_zero() {
            None
        } else {
            Some(not_before_after(delay, "retry")?)
        };

        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let affected = sqlx::query(
                "UPDATE jobs \
             SET state = 'pending', worker = NULL, claimed_at = NULL, \
                 attempt = attempt + 1, not_before = COALESCE(?2, unixepoch()) \
             WHERE id = ?1 AND state = 'running'",
            )
            .bind(job.0 as i64)
            .bind(not_before)
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?
            .rows_affected();

            tx.commit().await.map_err(adapter_error)?;
            if affected == 0 {
                // Same reasoning as `ack`: retrying a job nobody claimed means a
                // worker believes it holds work the queue does not think is running,
                // which is exactly what a lost claim leaves behind. Reported, never
                // silently ignored — a retry that quietly does nothing is a message
                // that stops moving and says so to no one.
                return Err(PijError::Adapter {
                    adapter: "store/queue".to_string(),
                    message: format!("job {} is not running, so it cannot be retried", job.0),
                });
            }
            Ok(())
        })
        .await
    }

    async fn retire_recipient_jobs(
        &self,
        recipients: &[SeatId],
        tombstoned_before_ms: u64,
        limit: usize,
        at: u64,
        _spine: &dyn pij_core::ports::Spine,
    ) -> Result<Vec<pij_core::model::Event>> {
        require_current_schema(&self.pool).await?;
        if recipients.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let recipients = serde_json::to_string(recipients).map_err(|error| PijError::Adapter {
            adapter: "store/queue".into(),
            message: error.to_string(),
        })?;
        let too_large = |what: &str| PijError::Adapter {
            adapter: "store/queue".into(),
            message: format!("{what} exceeds SQLite's integer range"),
        };
        let before =
            i64::try_from(tombstoned_before_ms).map_err(|_| too_large("retirement cutoff"))?;
        let limit = i64::try_from(limit).map_err(|_| too_large("retirement limit"))?;
        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            // The tombstone is read again here, in the write transaction: a
            // revive that lifted it (or a later death that renewed it) since
            // the caller's roster spares every job of that seat.
            let rows = sqlx::query(RETIRABLE_JOBS_SQL)
                .bind(&recipients)
                .bind(before)
                .bind(limit)
                .fetch_all(&mut *tx)
                .await
                .map_err(adapter_error)?;
            let mut events = Vec::new();
            for row in &rows {
                let id: i64 = row.try_get("id").map_err(adapter_error)?;
                let affected = sqlx::query(
                    "UPDATE jobs SET state = 'failed', outcome = ?2, acked_at = unixepoch() \
                     WHERE id = ?1 AND state IN ('pending', 'running')",
                )
                .bind(id)
                .bind(DeliveryFailure::RecipientRetired.as_str())
                .execute(&mut *tx)
                .await
                .map_err(adapter_error)?
                .rows_affected();
                if affected == 0 {
                    continue;
                }
                let evidence = pij_core::ports::ParkingEvidence {
                    outcome: DeliveryFailure::RecipientRetired,
                    reason: pij_core::delivery::RECIPIENT_RETIRED_REASON,
                    at,
                };
                // A payload that is not a message names no sender to tell.
                let Ok(parked) = pij_core::delivery::parked_events_via(
                    JobId(id as u64),
                    &decode_job(row)?,
                    &evidence,
                    "queue",
                ) else {
                    continue;
                };
                for mut event in parked {
                    event.seq = Some(crate::spine::append_in_transaction(&mut tx, &event).await?);
                    events.push(event);
                }
            }
            tx.commit().await.map_err(adapter_error)?;
            Ok(events)
        })
        .await
    }

    async fn record_delivery_deferral(
        &self,
        job: JobId,
        reason: &str,
        draft_sha: Option<&str>,
        at: u64,
        _spine: &dyn pij_core::ports::Spine,
    ) -> Result<Vec<pij_core::model::Event>> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok(Vec::new());
        };
        let at = i64::try_from(at).map_err(|_| PijError::Adapter {
            adapter: "store/queue".into(),
            message: "deferral timestamp exceeds SQLite's integer range".into(),
        })?;
        let pool = self.pool.clone();
        let reason = reason.to_owned();
        let draft_sha = draft_sha.map(str::to_owned);
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let row = sqlx::query(
                "SELECT serial_key, dedupe_key, deferral_reason, deferral_event_at_ms, deferral_reason_changes \
             FROM jobs WHERE id = ?1 AND state IN ('pending', 'running') \
               AND kind IN ('delivery:' || serial_key, 'delivery-control:' || serial_key)",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?;
            let Some(row) = row else {
                tx.commit().await.map_err(adapter_error)?;
                return Ok(Vec::new());
            };
            let previous: Option<String> = row.try_get("deferral_reason").map_err(adapter_error)?;
            let last_event: Option<i64> =
                row.try_get("deferral_event_at_ms").map_err(adapter_error)?;
            let reason_changes = row
                .try_get::<i64, _>("deferral_reason_changes")
                .map_err(adapter_error)?
                + i64::from(previous.as_deref().is_some_and(|previous| previous != reason));
            let publish = last_event.is_none_or(|last| {
                at.saturating_sub(last) >= pij_core::delivery::DEFERRAL_EVENT_INTERVAL_MS as i64
            });
            let updated = sqlx::query(
                "UPDATE jobs SET deferral_reason = ?2, deferral_count = deferral_count + 1, \
                 deferral_since_ms = COALESCE(deferral_since_ms, ?3), \
                 deferral_event_at_ms = CASE WHEN ?4 THEN ?3 ELSE deferral_event_at_ms END, \
                 deferral_reason_changes = CASE WHEN ?4 THEN 0 ELSE ?5 END \
             WHERE id = ?1 RETURNING deferral_count, deferral_since_ms",
            )
            .bind(id)
            .bind(&reason)
            .bind(at)
            .bind(publish)
            .bind(reason_changes)
            .fetch_one(&mut *tx)
            .await
            .map_err(adapter_error)?;
            let mut events = Vec::new();
            if publish {
                let deferral = pij_core::model::DeliveryDeferral {
                    job_id: job,
                    msg_id: row.try_get("dedupe_key").map_err(adapter_error)?,
                    reason,
                    count: updated
                        .try_get::<i64, _>("deferral_count")
                        .map_err(adapter_error)? as u64,
                    since_ms: updated
                        .try_get::<i64, _>("deferral_since_ms")
                        .map_err(adapter_error)? as u64,
                };
                let seat = SeatId(row.try_get("serial_key").map_err(adapter_error)?);
                let mut event = pij_core::delivery::delivery_deferral_event(
                    &deferral,
                    &seat,
                    draft_sha.as_deref(),
                    at as u64,
                    reason_changes as u64,
                );
                event.seq = Some(crate::spine::append_in_transaction(&mut tx, &event).await?);
                events.push(event);
            }
            tx.commit().await.map_err(adapter_error)?;
            Ok(events)
        })
        .await
    }

    async fn delivery_deferrals(
        &self,
        recipient: &SeatId,
    ) -> Result<Vec<pij_core::model::DeliveryDeferral>> {
        require_current_schema(&self.pool).await?;
        let rows = sqlx::query(
            "SELECT id, dedupe_key, deferral_reason, deferral_count, deferral_since_ms \
             FROM jobs WHERE serial_key = ?1 \
               AND kind IN ('delivery:' || serial_key, 'delivery-control:' || serial_key) \
               AND state IN ('pending', 'running') AND deferral_reason IS NOT NULL ORDER BY id",
        )
        .bind(recipient.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(adapter_error)?;
        rows.iter()
            .map(|row| {
                Ok(pij_core::model::DeliveryDeferral {
                    job_id: JobId(row.try_get::<i64, _>("id").map_err(adapter_error)? as u64),
                    msg_id: row.try_get("dedupe_key").map_err(adapter_error)?,
                    reason: row.try_get("deferral_reason").map_err(adapter_error)?,
                    count: row
                        .try_get::<i64, _>("deferral_count")
                        .map_err(adapter_error)? as u64,
                    since_ms: row
                        .try_get::<i64, _>("deferral_since_ms")
                        .map_err(adapter_error)? as u64,
                })
            })
            .collect()
    }

    async fn defer(&self, job: JobId, delay: Duration) -> Result<DeferOutcome> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok(DeferOutcome::NotLive {
                reason: DeferNoopReason::Absent,
            });
        };
        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let row = sqlx::query(
                "SELECT kind, serial_key, dedupe_key, dedupe_origin, state FROM jobs WHERE id = ?1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?;
            let Some(row) = row else {
                tx.commit().await.map_err(adapter_error)?;
                return Ok(DeferOutcome::NotLive {
                    reason: DeferNoopReason::Absent,
                });
            };
            let state: String = row.try_get("state").map_err(adapter_error)?;
            if !matches!(state.as_str(), "pending" | "running") {
                tx.commit().await.map_err(adapter_error)?;
                return Ok(DeferOutcome::NotLive {
                    reason: DeferNoopReason::Terminal,
                });
            }
            let delivery = Job {
                kind: row.try_get("kind").map_err(adapter_error)?,
                serial_key: row.try_get("serial_key").map_err(adapter_error)?,
                payload: String::new(),
                dedupe_key: row.try_get("dedupe_key").map_err(adapter_error)?,
                dedupe_origin: origin_column(row.try_get("dedupe_origin").map_err(adapter_error)?),
                attempt: 0,
            };
            require_delivery_job(&delivery)?;

            // Eligibility compares whole epoch seconds. Round the absolute positive
            // deadline UP, not just the delay: truncating now can release even a
            // whole-second delay early. Zero must remain immediately eligible.
            let not_before = not_before_after(delay, "deferral")?;
            sqlx::query(
                "UPDATE jobs \
             SET state = 'pending', worker = NULL, claimed_at = NULL, not_before = ?2 \
             WHERE id = ?1 AND state IN ('pending', 'running')",
            )
            .bind(id)
            .bind(not_before)
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?;
            tx.commit().await.map_err(adapter_error)?;
            Ok(DeferOutcome::Deferred {
                recipient: SeatId(delivery.serial_key),
                msg_id: delivery.dedupe_key,
            })
        })
        .await
    }

    async fn release_deferred(&self, job: JobId) -> Result<ReleaseOutcome> {
        require_current_schema(&self.pool).await?;
        let Ok(id) = i64::try_from(job.0) else {
            return Ok(ReleaseOutcome::NotLive {
                reason: DeferNoopReason::Absent,
            });
        };
        // Hold the write lock across classification and release: a reader must
        // not claim the row between our state check and the deadline update.
        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let row = sqlx::query(
                "SELECT kind, serial_key, dedupe_key, dedupe_origin, state FROM jobs WHERE id = ?1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?;
            let Some(row) = row else {
                tx.commit().await.map_err(adapter_error)?;
                return Ok(ReleaseOutcome::NotLive {
                    reason: DeferNoopReason::Absent,
                });
            };
            let state: String = row.try_get("state").map_err(adapter_error)?;
            if !matches!(state.as_str(), "pending" | "running") {
                tx.commit().await.map_err(adapter_error)?;
                return Ok(ReleaseOutcome::NotLive {
                    reason: DeferNoopReason::Terminal,
                });
            }
            let delivery = Job {
                kind: row.try_get("kind").map_err(adapter_error)?,
                serial_key: row.try_get("serial_key").map_err(adapter_error)?,
                payload: String::new(),
                dedupe_key: row.try_get("dedupe_key").map_err(adapter_error)?,
                dedupe_origin: origin_column(row.try_get("dedupe_origin").map_err(adapter_error)?),
                attempt: 0,
            };
            require_delivery_job(&delivery)?;
            if state == "running" {
                tx.commit().await.map_err(adapter_error)?;
                return Ok(ReleaseOutcome::NotDeferred);
            }
            sqlx::query(
                "UPDATE jobs SET not_before = unixepoch() WHERE id = ?1 AND state = 'pending'",
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?;
            tx.commit().await.map_err(adapter_error)?;
            Ok(ReleaseOutcome::Released {
                recipient: SeatId(delivery.serial_key),
                msg_id: delivery.dedupe_key,
            })
        })
        .await
    }

    async fn hold_fyi(
        &self,
        fyi: &pij_core::fyi::HeldFyi,
        _spine: &dyn pij_core::ports::Spine,
    ) -> Result<Vec<pij_core::model::Event>> {
        require_current_schema(&self.pool).await?;
        let pool = self.pool.clone();
        let fyi = fyi.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            // A retried send with the same msg_id FROM THE SAME MACHINE is the
            // same FYI, held once; another machine's msg_id is another FYI.
            let inserted = sqlx::query(
                "INSERT OR IGNORE INTO fyis (origin, id, recipient, sender, body, held_at_ms, state) \
                 VALUES (?6, ?1, ?2, ?3, ?4, ?5, 'pending')",
            )
            .bind(&fyi.id)
            .bind(fyi.recipient.as_str())
            .bind(fyi.sender.as_str())
            .bind(&fyi.body)
            .bind(sql_ms(fyi.held_at_ms)?)
            .bind(fyi.from_machine.as_deref().unwrap_or_default())
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?
            .rows_affected();
            let mut events = Vec::new();
            if inserted == 1 {
                let mut event = pij_core::fyi::held_event(&fyi);
                event.seq = Some(crate::spine::append_in_transaction(&mut tx, &event).await?);
                events.push(event);
            } else {
                // The same sender's retry to the same seat is the same FYI.
                // An id already held for another sender or recipient is
                // refused and audited, never reported held (S189-001).
                let held = sqlx::query(
                    "SELECT recipient, sender FROM fyis WHERE origin = ?1 AND id = ?2",
                )
                .bind(fyi.from_machine.as_deref().unwrap_or_default())
                .bind(&fyi.id)
                .fetch_one(&mut *tx)
                .await
                .map_err(adapter_error)?;
                let recipient: String = held.try_get("recipient").map_err(adapter_error)?;
                let sender: String = held.try_get("sender").map_err(adapter_error)?;
                if recipient != fyi.recipient.as_str() || sender != fyi.sender.as_str() {
                    let mut event = pij_core::fyi::refused_event(&fyi, &recipient, &sender);
                    event.seq =
                        Some(crate::spine::append_in_transaction(&mut tx, &event).await?);
                    events.push(event);
                }
            }
            tx.commit().await.map_err(adapter_error)?;
            Ok(events)
        })
        .await
    }

    async fn claim_fyis(
        &self,
        recipient: &SeatId,
        via: &str,
        at: u64,
        _spine: &dyn pij_core::ports::Spine,
    ) -> Result<(Vec<pij_core::fyi::HeldFyi>, Vec<pij_core::model::Event>)> {
        require_current_schema(&self.pool).await?;
        let pool = self.pool.clone();
        let recipient = recipient.clone();
        let via = via.to_owned();
        let plugin_dir = self.plugin_dir.clone();
        owned_write(async move {
            // One write transaction: select, transition and receipt together, so
            // a racing claimer sees these rows already delivered.
            let mut tx = begin_write(&pool).await?;
            let rows = sqlx::query(
                "UPDATE fyis SET state = 'delivered', settled_at_ms = ?2, settled_via = ?3 \
                 WHERE recipient = ?1 AND state = 'pending' \
                 RETURNING id, origin, sender, body, held_at_ms, plugin_events IS NOT NULL AS details",
            )
            .bind(recipient.as_str())
            .bind(sql_ms(at)?)
            .bind(&via)
            .fetch_all(&mut *tx)
            .await
            .map_err(adapter_error)?;
            let mut fyis = rows
                .iter()
                .map(|row| decode_fyi(row, &recipient))
                .collect::<Result<Vec<_>>>()?;
            fyis.sort_by(|a, b| a.held_at_ms.cmp(&b.held_at_ms).then(a.id.cmp(&b.id)));
            let mut events = Vec::new();
            if !fyis.is_empty() {
                let ids: Vec<String> = fyis.iter().map(|fyi| fyi.id.clone()).collect();
                let mut event = pij_core::fyi::delivered_event(&recipient, &ids, &via, at);
                event.seq = Some(crate::spine::append_in_transaction(&mut tx, &event).await?);
                events.push(event);
            }
            tx.commit().await.map_err(adapter_error)?;
            if let Some(dir)=plugin_dir && rows.iter().any(|row|row.get::<bool,_>("details")){
                crate::plugins::prune_details(&pool,&dir).await;
            }
            Ok((fyis, events))
        })
        .await
    }

    async fn enqueue_delivery_carrying_fyis(
        &self,
        job: Job,
        via: &str,
        at: u64,
        attach: pij_core::ports::AttachFyis,
        _spine: &dyn pij_core::ports::Spine,
    ) -> Result<(DeliveryEnqueue, Vec<pij_core::model::Event>)> {
        match self.carrying_enqueue(job, via, at, attach, false).await? {
            (Some(enqueued), events) => Ok((enqueued, events)),
            (None, _) => Err(PijError::Adapter {
                adapter: "store/queue".to_string(),
                message: "an optional carrier always enqueues".to_string(),
            }),
        }
    }

    async fn enqueue_fyi_flush(
        &self,
        job: Job,
        via: &str,
        at: u64,
        attach: pij_core::ports::AttachFyis,
        _spine: &dyn pij_core::ports::Spine,
    ) -> Result<(Option<DeliveryEnqueue>, Vec<pij_core::model::Event>)> {
        self.carrying_enqueue(job, via, at, attach, true).await
    }

    async fn flushable_fyi_count(&self, recipient: &SeatId) -> Result<u64> {
        require_current_schema(&self.pool).await?;
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM fyis WHERE recipient=?1 AND state='pending' AND plugin_project IS NULL",
        ).bind(recipient.as_str()).fetch_one(&self.pool).await.map(|n| n as u64).map_err(adapter_error)
    }

    async fn pending_fyi_count(&self, recipient: &SeatId) -> Result<u64> {
        require_current_schema(&self.pool).await?;
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM fyis WHERE recipient = ?1 AND state = 'pending'",
        )
        .bind(recipient.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(adapter_error)?;
        Ok(count as u64)
    }

    async fn read_claimed_fyis(
        &self,
        recipient: &SeatId,
        claimed_at_ms: u64,
    ) -> Result<Vec<pij_core::fyi::HeldFyi>> {
        require_current_schema(&self.pool).await?;
        let rows = sqlx::query(
            "SELECT id, origin, sender, body, held_at_ms FROM fyis \
             WHERE recipient = ?1 AND state = 'delivered' AND settled_at_ms = ?2 \
             ORDER BY held_at_ms, id",
        )
        .bind(recipient.as_str())
        .bind(sql_ms(claimed_at_ms)?)
        .fetch_all(&self.pool)
        .await
        .map_err(adapter_error)?;
        rows.iter().map(|row| decode_fyi(row, recipient)).collect()
    }

    async fn ack(&self, job: JobId, outcome: Outcome) -> Result<()> {
        require_current_schema(&self.pool).await?;
        let (state, detail) = match outcome {
            Outcome::Done => ("done", None),
            Outcome::Failed { reason } => ("failed", Some(reason)),
        };

        let pool = self.pool.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let affected = sqlx::query(
                "UPDATE jobs \
             SET state = ?2, outcome = ?3, acked_at = unixepoch() \
             WHERE id = ?1 AND state = 'running'",
            )
            .bind(job.0 as i64)
            .bind(state)
            .bind(detail)
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?
            .rows_affected();

            tx.commit().await.map_err(adapter_error)?;
            if affected == 0 {
                // Acking a job nobody claimed is a fact worth reporting: it means a
                // worker believes it holds work the queue does not think is running,
                // which is exactly the state a lost claim leaves behind.
                return Err(PijError::Adapter {
                    adapter: "store/queue".to_string(),
                    message: format!(
                        "job {} is not running — it was already acked, or never claimed",
                        job.0
                    ),
                });
            }
            Ok(())
        })
        .await
    }

    /// R4-AMEND-4: claim-or-report, in ONE transaction. See the port docs for why
    /// the caller must compensate on a synchronous injection failure.
    async fn note_delivered(
        &self,
        recipient: &SeatId,
        msg_id: &str,
        sender_machine: Option<&str>,
        sender: &SeatId,
        origin: DeliveryOrigin,
    ) -> Result<Option<DeliveryOrigin>> {
        require_current_schema(&self.pool).await?;
        require_sender(sender.as_str())?;
        let pool = self.pool.clone();
        let delivered_id_capacity = self.delivered_id_capacity;
        let recipient = recipient.clone();
        let msg_id = msg_id.to_owned();
        let sender_machine = sender_machine.unwrap_or_default().to_owned();
        let sender = sender.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;

            let existing: Option<String> = sqlx::query_scalar(LEDGER_ORIGIN_SQL)
                .bind(recipient.as_str())
                .bind(&msg_id)
                .bind(&sender_machine)
                .bind(sender.as_str())
                .fetch_optional(&mut *tx)
                .await
                .map_err(adapter_error)?;
            if let Some(existing) = existing {
                tx.commit().await.map_err(adapter_error)?;
                return Ok(Some(decode_origin(&existing)?));
            }

            sqlx::query(
                "INSERT INTO delivered_messages (recipient, msg_id, origin, sender_machine, sender_seat) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .bind(recipient.as_str())
            .bind(&msg_id)
            .bind(encode_origin(origin))
            .bind(&sender_machine)
            .bind(sender.as_str())
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?;
            sqlx::query(
                "DELETE FROM delivered_messages WHERE recipient = ?1 AND seq NOT IN (\
                 SELECT seq FROM delivered_messages WHERE recipient = ?1 \
                 ORDER BY seq DESC LIMIT ?2\
             )",
            )
            .bind(recipient.as_str())
            .bind(delivered_id_capacity)
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?;

            tx.commit().await.map_err(adapter_error)?;
            Ok(None)
        })
        .await
    }

    async fn admitted(
        &self,
        recipient: &SeatId,
        msg_id: &str,
        sender_machine: Option<&str>,
        sender: &SeatId,
    ) -> Result<bool> {
        require_current_schema(&self.pool).await?;
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM delivered_messages \
               WHERE recipient = ?1 AND sender_machine = ?3 AND msg_id = ?2 \
               AND sender_seat IN (?4, '') \
             UNION ALL \
             SELECT 1 FROM jobs WHERE kind IN ('delivery:' || ?1, 'delivery-control:' || ?1) \
               AND dedupe_origin = ?3 AND dedupe_key = ?2 AND dedupe_sender = ?4 \
             LIMIT 1",
        )
        .bind(recipient.as_str())
        .bind(msg_id)
        .bind(sender_machine.unwrap_or_default())
        .bind(sender.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(adapter_error)?;
        Ok(found.is_some())
    }

    async fn forget_delivered(
        &self,
        recipient: &SeatId,
        msg_id: &str,
        sender_machine: Option<&str>,
        sender: &SeatId,
    ) -> Result<()> {
        require_current_schema(&self.pool).await?;
        let pool = self.pool.clone();
        let recipient = recipient.clone();
        let msg_id = msg_id.to_owned();
        let sender_machine = sender_machine.unwrap_or_default().to_owned();
        let sender = sender.clone();
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            // Only this sender's claim: a row from before F270 (sender '') was
            // never a claim this caller took.
            sqlx::query(
                "DELETE FROM delivered_messages \
                 WHERE recipient = ?1 AND sender_machine = ?3 AND msg_id = ?2 AND sender_seat = ?4",
            )
            .bind(recipient.as_str())
            .bind(msg_id)
            .bind(sender_machine)
            .bind(sender.as_str())
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?;
            tx.commit().await.map_err(adapter_error)?;
            Ok(())
        })
        .await
    }

    async fn ack_delivery(&self, job: JobId, origin: DeliveryOrigin) -> Result<DeliveryAck> {
        require_current_schema(&self.pool).await?;

        let pool = self.pool.clone();
        let delivered_id_capacity = self.delivered_id_capacity;
        owned_write(async move {
            let mut tx = begin_write(&pool).await?;
            let row = sqlx::query(
                "SELECT kind, serial_key, dedupe_key, dedupe_origin, dedupe_sender FROM jobs \
                 WHERE id = ?1 AND state = 'running'",
            )
            .bind(job.0 as i64)
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?
            .ok_or_else(|| PijError::Adapter {
                adapter: "store/queue".to_string(),
                message: format!(
                    "job {} is not running — it was already acked, or never claimed",
                    job.0
                ),
            })?;
            let claimed = Job {
                kind: row.try_get("kind").map_err(adapter_error)?,
                serial_key: row.try_get("serial_key").map_err(adapter_error)?,
                payload: String::new(),
                dedupe_key: row.try_get("dedupe_key").map_err(adapter_error)?,
                dedupe_origin: origin_column(row.try_get("dedupe_origin").map_err(adapter_error)?),
                attempt: 0,
            };
            require_delivery_job(&claimed)?;

            let sender: String = row.try_get("dedupe_sender").map_err(adapter_error)?;
            if sender.is_empty() {
                // F275: a delivery that names no sender can never be recorded
                // (F270), so its refused ack ends it here, in this transaction:
                // left running, it would be re-claimed after every lease and
                // block its recipient's serial key indefinitely.
                sqlx::query(
                    "UPDATE jobs SET state = 'failed', outcome = ?2, acked_at = unixepoch() \
                     WHERE id = ?1 AND state = 'running'",
                )
                .bind(job.0 as i64)
                .bind(pij_core::delivery::NO_SENDER_OUTCOME)
                .execute(&mut *tx)
                .await
                .map_err(adapter_error)?;
                tx.commit().await.map_err(adapter_error)?;
                return Err(PijError::Adapter {
                    adapter: "store/queue".to_string(),
                    message: format!(
                        "a delivery must name its sender seat; job {} failed as {}",
                        job.0,
                        pij_core::delivery::NO_SENDER_OUTCOME
                    ),
                });
            }
            sqlx::query(
                "UPDATE jobs SET state = 'done', outcome = NULL, acked_at = unixepoch() \
             WHERE id = ?1 AND state = 'running'",
            )
            .bind(job.0 as i64)
            .execute(&mut *tx)
            .await
            .map_err(adapter_error)?;
            record_delivered(
                &mut tx,
                job,
                &claimed,
                &sender,
                origin,
                delivered_id_capacity,
            )
            .await?;
            tx.commit().await.map_err(adapter_error)?;
            Ok(DeliveryAck {
                recipient: SeatId(claimed.serial_key),
                msg_id: claimed.dedupe_key,
                origin,
            })
        })
        .await
    }
}

/// F270: every new ledger row and delivery names its sender seat; '' is
/// reserved for rows from before migration 0050, which match any sender.
fn require_sender(sender: &str) -> Result<()> {
    if sender.is_empty() {
        return Err(PijError::Adapter {
            adapter: "store/queue".to_string(),
            message: "a delivery must name its sender seat".to_string(),
        });
    }
    Ok(())
}

fn require_delivery_job(job: &Job) -> Result<()> {
    let expected = format!("delivery:{}", job.serial_key);
    if job.kind == expected || job.kind == format!("delivery-control:{}", job.serial_key) {
        return Ok(());
    }
    Err(PijError::Adapter {
        adapter: "store/queue".to_string(),
        message: format!(
            "delivery operation requires kind {expected}, got {}",
            job.kind
        ),
    })
}

const fn encode_origin(origin: DeliveryOrigin) -> &'static str {
    match origin {
        DeliveryOrigin::TypedToPane => "typed-to-pane",
        DeliveryOrigin::CodexSocket => "codex-socket",
        DeliveryOrigin::InjectedToTransport => "injected-to-transport",
        DeliveryOrigin::VerifiedArrival => "verified-arrival",
        DeliveryOrigin::ReaderRead => "reader-read",
    }
}

fn decode_origin(origin: &str) -> Result<DeliveryOrigin> {
    match origin {
        "typed-to-pane" => Ok(DeliveryOrigin::TypedToPane),
        "codex-socket" => Ok(DeliveryOrigin::CodexSocket),
        "injected-to-transport" => Ok(DeliveryOrigin::InjectedToTransport),
        "verified-arrival" => Ok(DeliveryOrigin::VerifiedArrival),
        "reader-read" => Ok(DeliveryOrigin::ReaderRead),
        other => Err(PijError::Adapter {
            adapter: "store/queue".to_string(),
            message: format!("delivered message has unknown origin {other:?}"),
        }),
    }
}

/// The record every delivery ack writes, in its transaction: the held flag
/// (plan 214, AC2), the delivered-id ledger row and its per-recipient
/// retention.
async fn record_delivered(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    job: JobId,
    claimed: &Job,
    sender: &str,
    origin: DeliveryOrigin,
    delivered_id_capacity: i64,
) -> Result<()> {
    // F270 (B322-01): the final ledger writer refuses a new '' row itself, so
    // no path, generic or specialised, can mint a match-any-sender message.
    require_sender(sender)?;
    // A hold past the threshold is remembered for the PA digest: a
    // primary-key insert on the row just written; a message the digest
    // already showed while queued keeps its flag.
    sqlx::query(
        "INSERT INTO held_deliveries (job_id, recipient) SELECT id, serial_key FROM jobs \
         WHERE id = ?1 AND acked_at - enqueued_at > ?2 \
     ON CONFLICT (job_id) DO NOTHING",
    )
    .bind(job.0 as i64)
    .bind(crate::held::HELD_FLAG_SECS)
    .execute(&mut **tx)
    .await
    .map_err(adapter_error)?;
    sqlx::query(
        "INSERT INTO delivered_messages (recipient, msg_id, origin, sender_machine, sender_seat) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
     ON CONFLICT (recipient, sender_machine, msg_id, sender_seat) DO NOTHING",
    )
    .bind(&claimed.serial_key)
    .bind(&claimed.dedupe_key)
    .bind(encode_origin(origin))
    .bind(claimed.dedupe_origin.as_deref().unwrap_or_default())
    .bind(sender)
    .execute(&mut **tx)
    .await
    .map_err(adapter_error)?;
    sqlx::query(
        "DELETE FROM delivered_messages WHERE recipient = ?1 AND seq NOT IN (\
         SELECT seq FROM delivered_messages WHERE recipient = ?1 \
         ORDER BY seq DESC LIMIT ?2\
     )",
    )
    .bind(&claimed.serial_key)
    .bind(delivered_id_capacity)
    .execute(&mut **tx)
    .await
    .map_err(adapter_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use sqlx::Row;

    /// F270 (b), performance note on #314: an ended hold's probe for other
    /// copies seeks only UNEXPIRED holds (a range on `not_before`) and the
    /// live index, never the message's failed or finished history.
    #[tokio::test]
    async fn the_hold_expiry_probe_seeks_only_unexpired_holds() {
        let pool = crate::open("").await.expect("memory");
        let plan: Vec<String> = sqlx::query(&format!(
            "EXPLAIN QUERY PLAN {}",
            super::HOLD_EXPIRY_PROBE_SQL
        ))
        .fetch_all(&pool)
        .await
        .expect("plan")
        .iter()
        .map(|row| row.get::<String, _>("detail"))
        .collect();
        let text = plan.join("\n");
        for probe in [
            "SEARCH delivered_messages USING COVERING INDEX sqlite_autoindex_delivered_messages_1 \
             (recipient=? AND sender_machine=? AND msg_id=? AND sender_seat=?)",
            "SEARCH jobs USING INDEX jobs_dedupe_live (kind=? AND dedupe_origin=? AND \
             dedupe_key=? AND dedupe_sender=?)",
            "SEARCH jobs USING INDEX jobs_native_held (kind=? AND dedupe_origin=? AND \
             dedupe_key=? AND dedupe_sender=? AND not_before>?)",
        ] {
            assert!(
                plan.iter().any(|line| line.starts_with(probe)),
                "no `{probe}`:\n{text}"
            );
        }
    }

    /// F276: the retirement read seeks each chosen recipient by primary key,
    /// then that recipient's open jobs by an equality seek (state and kind, or
    /// serial key and state), on a queue shaped like the live one (thousands
    /// of retired seats, a long finished history, a few hundred open rows):
    /// never a walk of `jobs`.
    #[tokio::test]
    async fn the_retirement_read_seeks_by_recipient() {
        let pool = crate::open("").await.expect("memory");
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000) \
             INSERT INTO seats (id, harness, folder, state, seq, tombstoned_at) \
             SELECT 'pij-seat-' || i, 'copilot', '/abs', 'idle', i, 1000 + i FROM n",
        )
        .execute(&pool)
        .await
        .expect("seats");
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40000) \
             INSERT INTO jobs (kind, serial_key, payload, dedupe_key, dedupe_origin, \
                               enqueued_at, state) \
             SELECT 'delivery:pij-seat-' || (i % 3000), 'pij-seat-' || (i % 3000), \
                    '{\"from\":\"pij-sender\"}', 'm-' || i, '', 1, \
                    CASE WHEN i % 100 = 0 THEN 'pending' ELSE 'done' END FROM n",
        )
        .execute(&pool)
        .await
        .expect("jobs");
        sqlx::query("ANALYZE")
            .execute(&pool)
            .await
            .expect("analyze");
        let plan: Vec<String> =
            sqlx::query(&format!("EXPLAIN QUERY PLAN {}", super::RETIRABLE_JOBS_SQL))
                .fetch_all(&pool)
                .await
                .expect("plan")
                .iter()
                .map(|row| row.get::<String, _>("detail"))
                .collect();
        let text = plan.join("\n");
        assert!(
            plan.iter().any(
                |line| line.starts_with("SEARCH s USING INDEX sqlite_autoindex_seats_1 (id=?)")
            ),
            "no recipient seek:\n{text}"
        );
        assert!(
            plan.iter().any(|line| line
                .starts_with("SEARCH j USING INDEX jobs_claimable (state=? AND kind=?)")
                || line.starts_with("SEARCH j USING INDEX jobs_serial (serial_key=? AND state=?)")),
            "no open-job seek per recipient:\n{text}"
        );
        // `SCAN json_each` is the recipient list itself, not a table.
        assert!(
            !plan.iter().any(|line| {
                let mut words = line.split_whitespace();
                words.next() == Some("SCAN") && matches!(words.next(), Some("j" | "s"))
            }),
            "walks a table:\n{text}"
        );
    }
}
