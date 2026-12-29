//! The seat registry, on SQLite.
//!
//! The whole point of this crate existing separately: the Registry CONTRACT is
//! `pij_testkit::contract::registry_contract`, and this implementation runs it
//! unchanged. Nothing below is allowed to have its own idea of what `get` means.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use sqlx::{Pool, Row, Sqlite};

use pij_core::error::{PijError, Result};
use pij_core::model::{
    Event, Harness, ProcIdentity, SeatDescriptor, SeatId, SemanticState, Seq, SystemState,
};
use pij_core::ports::{PutBinding, Registry, RelatedSeats, SeatFilter};

use crate::migrate::{begin_write, owned_write, require_current_schema};
use crate::spine::{RegistryPublisher, append_in_transaction};

/// A [`Registry`] backed by the SQLite store.
pub struct SqliteRegistry {
    pool: Pool<Sqlite>,
    publisher: Arc<dyn RegistryPublisher>,
}

impl SqliteRegistry {
    /// The store this registry actually reads, for absence messages.
    ///
    /// sqlx does not hand back the opened path, so this names the connection
    /// rather than inventing a filename — the honest form of "where I looked"
    /// when the exact file is not available to us.
    fn store_description(&self) -> String {
        format!(
            "the SQLite store this daemon opened ({} connections)",
            self.pool.size()
        )
    }
}

impl SqliteRegistry {
    /// Wrap an open pool and its daemon-owned ordered publication boundary.
    pub fn new(pool: Pool<Sqlite>, publisher: Arc<dyn RegistryPublisher>) -> Self {
        SqliteRegistry { pool, publisher }
    }

    async fn publish_tombstone(
        &self,
        seat: SeatId,
        reason: String,
        expected: Option<SeatDescriptor>,
    ) -> Result<Seq> {
        let pool = self.pool.clone();
        let store = self.store_description();
        self.publisher
            .publish_registry(Box::pin(async move {
                owned_write(async move {
                    require_current_schema(&pool).await?;
                    let mut tx = begin_write(&pool).await?;
                    let Some(event) =
                        tombstone_in_transaction(&mut tx, &seat, &reason, expected.as_ref())
                            .await?
                    else {
                        // Unconditional intent keeps its original absence refusal. The
                        // guarded path already checked presence under this transaction.
                        tx.rollback().await.map_err(adapter_error)?;
                        return Err(PijError::NoRegistryEntry { seat, store });
                    };
                    tx.commit().await.map_err(adapter_error)?;
                    Ok((event, None))
                })
                .await
            }))
            .await
            .map(|(seq, _)| seq)
    }
}

/// Tombstone `seat` inside the caller's transaction, returning its committed-
/// sequence `seat.tombstone` event, or `None` when no row was there. With
/// `expected`, the current row must equal it, else `E-RS-INCARNATION-CHANGED`
/// before anything is written. Shared by every tombstone and F282's prime
/// close, which appends its audit fact in the same transaction. On an error
/// the caller drops (rolls back) the transaction.
pub(crate) async fn tombstone_in_transaction(
    tx: &mut sqlx::SqliteConnection,
    seat: &SeatId,
    reason: &str,
    expected: Option<&SeatDescriptor>,
) -> Result<Option<Event>> {
    if let Some(expected) = expected {
        let row = sqlx::query("SELECT * FROM seats WHERE id = ?1")
            .bind(seat.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(adapter_error)?;
        let current = row.as_ref().map(row_to_descriptor).transpose()?;
        if current.as_ref() != Some(expected) {
            return Err(PijError::GovernanceRefused {
                code: "E-RS-INCARNATION-CHANGED".to_string(),
                record: seat.to_string(),
            });
        }
    }
    let mut event = tombstone_event(seat, reason, expected)?;
    // Plan 158: a retired seat's held FYIs can never ride along, so
    // they are dropped in the same transaction and the tombstone
    // records how many. Close, reap and revive all pass through here.
    let dropped = sqlx::query(
        "UPDATE fyis SET state = 'dropped', settled_at_ms = ?2, \
         settled_via = 'tombstone' WHERE recipient = ?1 AND state = 'pending' AND plugin_project IS NULL",
    )
    .bind(seat.as_str())
    .bind(event.at as i64)
    .execute(&mut *tx)
    .await
    .map_err(adapter_error)?
    .rows_affected();
    record_dropped_fyis(&mut event, dropped)?;
    // Plan 196: a retired seat's open number claims are released
    // in the same transaction; the numbers stay burned.
    crate::claims::release_for_seat(&mut *tx, seat.as_str(), event.at as i64).await?;
    let seq = append_in_transaction(&mut *tx, &event).await?;
    // A retired seat's turn is over: `working` must not outlive it.
    let affected = sqlx::query(
        "UPDATE seats SET tombstoned_at = ?2, tombstone_reason = ?3, \
         native_extension_delivery = 0, seq = ?4, \
         state = CASE WHEN state = 'working' THEN 'idle' ELSE state END WHERE id = ?1",
    )
    .bind(seat.as_str())
    .bind(event.at as i64)
    .bind(reason)
    .bind(seq.0 as i64)
    .execute(&mut *tx)
    .await
    .map_err(adapter_error)?
    .rows_affected();
    if affected == 0 {
        return Ok(None);
    }
    event.seq = Some(seq);
    Ok(Some(event))
}

fn adapter_error(error: sqlx::Error) -> PijError {
    PijError::Adapter {
        adapter: "store/registry".to_string(),
        message: error.to_string(),
    }
}

fn row_proc(row: &sqlx::sqlite::SqliteRow) -> Result<Option<ProcIdentity>> {
    // A half identity cannot truthfully distinguish a rebind from a refresh.
    let pid: Option<i64> = row.try_get("pid").map_err(adapter_error)?;
    let proc_start: Option<i64> = row.try_get("proc_start").map_err(adapter_error)?;
    match (pid, proc_start) {
        (Some(pid), Some(proc_start)) => Ok(Some(ProcIdentity {
            pid: pid as u32,
            proc_start: proc_start as u64,
        })),
        (None, None) => Ok(None),
        _ => Err(PijError::Adapter {
            adapter: "store/registry".to_string(),
            message: "seat row has half a process identity (pid without proc_start, or \
                      the reverse) — liveness cannot be judged from it"
                .to_string(),
        }),
    }
}

pub(crate) fn row_to_descriptor(row: &sqlx::sqlite::SqliteRow) -> Result<SeatDescriptor> {
    let harness_text: String = row.try_get("harness").map_err(adapter_error)?;
    // An unrecognised harness is refused, never coerced to a default: guessing
    // here is how a seat gets bound to the wrong readiness anchor.
    let harness = Harness::parse(&harness_text).ok_or_else(|| PijError::Adapter {
        adapter: "store/registry".to_string(),
        message: format!("unknown harness `{harness_text}` in the seats table"),
    })?;

    let state_text: String = row.try_get("state").map_err(adapter_error)?;
    let state = SystemState::parse(&state_text).ok_or_else(|| PijError::Adapter {
        adapter: "store/registry".to_string(),
        message: format!("unknown system state `{state_text}` in the seats table"),
    })?;

    let semantic_text: Option<String> = row.try_get("semantic_state").map_err(adapter_error)?;
    let semantic_state = semantic_text
        .as_deref()
        .map(|word| {
            SemanticState::parse(word).ok_or_else(|| PijError::Adapter {
                adapter: "store/registry".to_string(),
                message: format!("unknown semantic state `{word}` in the seats table"),
            })
        })
        .transpose()?;

    let proc = row_proc(row)?;
    // Keep native attestation's raw bounds checks before relying on the
    // descriptor conversion used by the binding-report path.
    let pid: Option<i64> = row.try_get("pid").map_err(adapter_error)?;
    let proc_start: Option<i64> = row.try_get("proc_start").map_err(adapter_error)?;

    let relay: i64 = row.try_get("relay").map_err(adapter_error)?;
    let parent: Option<String> = row.try_get("parent").map_err(adapter_error)?;
    let native_flag: i64 = row
        .try_get("native_extension_delivery")
        .map_err(adapter_error)?;
    let native_extension_delivery = match native_flag {
        0 => false,
        1 => true,
        other => {
            return Err(PijError::Adapter {
                adapter: "store/registry".to_string(),
                message: format!(
                    "seat row has invalid native_extension_delivery {other}; expected 0 or 1"
                ),
            });
        }
    };
    let harness_session: Option<String> = row.try_get("harness_session").map_err(adapter_error)?;
    let cache_proxy = row
        .try_get::<Option<String>, _>("cache_proxy")
        .map_err(adapter_error)?
        .map(|text| {
            serde_json::from_str(&text).map_err(|error| PijError::Adapter {
                adapter: "store/registry".to_string(),
                message: format!("unreadable cache_proxy in the seats table: {error}"),
            })
        })
        .transpose()?;
    let alt = row
        .try_get::<Option<String>, _>("alt")
        .map_err(adapter_error)?
        .map(|text| {
            serde_json::from_str(&text).map_err(|error| PijError::Adapter {
                adapter: "store/registry".to_string(),
                message: format!("unreadable alt in the seats table: {error}"),
            })
        })
        .transpose()?;
    let tombstoned_at: Option<i64> = row.try_get("tombstoned_at").map_err(adapter_error)?;
    if native_extension_delivery
        && (harness != Harness::Copilot
            || !pid.is_some_and(|pid| (1..=i64::from(u32::MAX)).contains(&pid))
            || !proc_start.is_some_and(|start| start > 0)
            || !harness_session
                .as_deref()
                .is_some_and(|session| !session.is_empty())
            || tombstoned_at.is_some())
    {
        return Err(PijError::Adapter {
            adapter: "store/registry".to_string(),
            message: "native_extension_delivery requires a live Copilot process and native session"
                .to_string(),
        });
    }

    Ok(SeatDescriptor {
        id: SeatId(row.try_get::<String, _>("id").map_err(adapter_error)?),
        // Machine identity belongs to the federated view, not durable local
        // registry state. The HTTP boundary stamps the daemon's current alias.
        machine: None,
        badge: None,
        last_event_at: None,
        harness,
        harness_session,
        extension_build: row.try_get("extension_build").map_err(adapter_error)?,
        extension_path: row.try_get("extension_path").map_err(adapter_error)?,
        pane: row.try_get("pane").map_err(adapter_error)?,
        proc,
        folder: row.try_get("folder").map_err(adapter_error)?,
        state,
        semantic_state,
        role: row.try_get("role").map_err(adapter_error)?,
        parent: parent.map(SeatId),
        relay: relay != 0,
        tombstoned_at: tombstoned_at.map(|at| at as u64),
        tombstone_reason: row.try_get("tombstone_reason").map_err(adapter_error)?,
        spawn_id: row.try_get("spawn_id").map_err(adapter_error)?,
        model: row.try_get("model").map_err(adapter_error)?,
        provider: row.try_get("provider").map_err(adapter_error)?,
        effort: row.try_get("effort").map_err(adapter_error)?,
        cross_session_inbound_accept: row
            .try_get::<Option<i64>, _>("cross_session_inbound_accept")
            .map_err(adapter_error)?
            .map(|flag| flag != 0),
        native_extension_delivery,
        codex_socket: row.try_get("codex_socket").map_err(adapter_error)?,
        cache_proxy,
        alt,
    })
}

/// Construct a stamped registry fact without assigning its durable sequence.
/// Fake and SQLite registry publication use the same payload/clock encoding.
pub fn registry_event(kind: &str, seat: &SeatId, payload: String) -> Result<Event> {
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| PijError::Adapter {
            adapter: "store/registry".to_string(),
            message: format!("cannot publish registry event before the Unix epoch: {error}"),
        })?
        .as_millis();
    let at = u64::try_from(at).map_err(|error| PijError::Adapter {
        adapter: "store/registry".to_string(),
        message: format!("registry timestamp exceeds epoch-millisecond range: {error}"),
    })?;
    Ok(Event {
        seq: None,
        v: 1,
        at,
        kind: kind.to_string(),
        seat: Some(seat.clone()),
        payload,
    })
}

/// Encode a seat's own busy/idle observation as a `seat.activity` fact (plan 158).
pub fn activity_event(
    seat: &SeatId,
    state: pij_core::model::SystemState,
    reason: Option<&str>,
) -> Result<Event> {
    let mut payload = serde_json::json!({ "state": state.as_str() });
    if let Some(reason) = reason {
        payload["reason"] = reason.into();
    }
    registry_event("seat.activity", seat, payload.to_string())
}

/// Stamp `pending_fyis_dropped` onto a `seat.tombstone` payload (plan 158).
///
/// Only when something was dropped: a seat with nothing held keeps the canonical
/// payload, identical to the fake registry's.
fn record_dropped_fyis(event: &mut Event, dropped: u64) -> Result<()> {
    if dropped == 0 {
        return Ok(());
    }
    let mut payload: serde_json::Value =
        serde_json::from_str(&event.payload).map_err(|error| PijError::Adapter {
            adapter: "store/registry".to_string(),
            message: format!("could not re-encode the tombstone payload: {error}"),
        })?;
    payload["pending_fyis_dropped"] = dropped.into();
    event.payload = payload.to_string();
    Ok(())
}

/// Encode a retirement fact; observed-dead reasons carry the compared binding.
/// The caller owns the two-witness observation; the store owns its atomic commit.
pub fn tombstone_event(
    seat: &SeatId,
    reason: &str,
    expected: Option<&SeatDescriptor>,
) -> Result<Event> {
    let mut payload = serde_json::json!({ "reason": reason });
    if matches!(
        reason,
        "observed-dead" | "revive-observed-dead" | "revive-assumed-dead"
    ) && let Some(expected) = expected
    {
        payload["observation"] = serde_json::json!({
            "pid": expected.proc.map(|proc| proc.pid),
            "proc_start": expected.proc.map(|proc| proc.proc_start),
            "pane": expected.pane,
            "pane_present": false,
        });
    }
    registry_event("seat.tombstone", seat, payload.to_string())
}

/// Encode the exact descriptor in a stamped `seat.put` fact.
pub fn descriptor_event(descriptor: &SeatDescriptor) -> Result<Event> {
    let payload = serde_json::to_string(descriptor).map_err(|error| PijError::Adapter {
        adapter: "store/registry".to_string(),
        message: format!("could not encode registry descriptor: {error}"),
    })?;
    registry_event("seat.put", &descriptor.id, payload)
}

impl SqliteRegistry {
    /// The sole descriptor commit. `keep_parent` re-reads the row's parent in
    /// the same transaction so a stale snapshot cannot revert a placement.
    async fn put_committed(
        &self,
        descriptor: SeatDescriptor,
        keep_parent: bool,
        lift_owner_close: bool,
    ) -> Result<(Seq, PutBinding)> {
        let pool = self.pool.clone();
        let (seq, binding) = self
            .publisher
            .publish_registry(Box::pin(async move {
                owned_write(async move {
                    require_current_schema(&pool).await?;

                    // The future is first polled under EventBus's publication lock. Acquire
                    // SQLite only afterwards, so ordinary and registry writers cannot invert
                    // their locks. Failure rolls back both the descriptor and its event.
                    let mut descriptor = descriptor;
                    descriptor.machine = None;
                    let mut tx = begin_write(&pool).await?;
                    let previous =
                        sqlx::query("SELECT pid, proc_start, parent FROM seats WHERE id = ?1")
                            .bind(descriptor.id.as_str())
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(adapter_error)?;
                    if keep_parent && let Some(row) = previous.as_ref() {
                        let parent: Option<String> =
                            row.try_get("parent").map_err(adapter_error)?;
                        descriptor.parent = parent.map(SeatId::from);
                    }
                    let mut event = descriptor_event(&descriptor)?;
                    let binding = PutBinding {
                        inserted: previous.is_none(),
                        previous_proc: previous.as_ref().map(row_proc).transpose()?.flatten(),
                        parent: descriptor.parent.clone(),
                    };

                    let seq = append_in_transaction(&mut tx, &event).await?;

                    // An owner-close the put would clear refuses here, and the
                    // dropped transaction takes the event with it (F149).
                    upsert_seat(&mut tx, &descriptor, seq, lift_owner_close).await?;

                    tx.commit().await.map_err(adapter_error)?;
                    event.seq = Some(seq);
                    Ok((event, Some(binding)))
                })
                .await
            }))
            .await?;
        let binding = binding.ok_or_else(|| PijError::Adapter {
            adapter: "store/registry".to_string(),
            message: "registry publisher lost the committed put binding".to_string(),
        })?;
        Ok((seq, binding))
    }
}

#[async_trait]
impl Registry for SqliteRegistry {
    async fn get(&self, seat: &SeatId) -> Result<Option<SeatDescriptor>> {
        require_current_schema(&self.pool).await?;
        let row = sqlx::query("SELECT * FROM seats WHERE id = ?1")
            .bind(seat.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(adapter_error)?;
        row.as_ref().map(row_to_descriptor).transpose()
    }

    async fn put(&self, descriptor: SeatDescriptor) -> Result<Seq> {
        self.put_reporting(descriptor).await.map(|(seq, _)| seq)
    }

    async fn put_reporting(&self, descriptor: SeatDescriptor) -> Result<(Seq, PutBinding)> {
        self.put_committed(descriptor, false, false).await
    }

    async fn put_reporting_keeping_parent(
        &self,
        descriptor: SeatDescriptor,
    ) -> Result<(Seq, PutBinding)> {
        self.put_committed(descriptor, true, false).await
    }

    async fn put_lifting_owner_close(
        &self,
        descriptor: SeatDescriptor,
        keep_parent: bool,
    ) -> Result<(Seq, PutBinding)> {
        self.put_committed(descriptor, keep_parent, true).await
    }

    async fn list(&self, filter: SeatFilter) -> Result<Vec<SeatDescriptor>> {
        require_current_schema(&self.pool).await?;
        // Absent filter fields mean "do not filter" — expressed as an IS NULL
        // guard per field rather than by building SQL strings, so an empty
        // string can never be mistaken for "no filter". A pane filter, else a
        // live-only one, takes its own branch: the guard form cannot use an
        // index (F258).
        let sql = if filter.pane.is_some() {
            LIST_BY_PANE_SQL
        } else if filter.live_only {
            LIST_LIVE_SQL
        } else {
            LIST_SQL
        };
        let rows = sqlx::query(sql)
            .bind(filter.harness.map(Harness::as_str))
            .bind(filter.folder.as_deref())
            .bind(filter.parent.as_ref().map(SeatId::as_str))
            .bind(filter.pane.as_deref())
            .bind(i64::from(filter.live_only))
            .fetch_all(&self.pool)
            .await
            .map_err(adapter_error)?;

        rows.iter().map(row_to_descriptor).collect()
    }

    async fn list_related(&self, related: &RelatedSeats) -> Result<Vec<SeatDescriptor>> {
        require_current_schema(&self.pool).await?;
        // The same rows `RelatedSeats::matches` keeps, decoded only for them.
        let ids =
            serde_json::to_string(&related.ids.iter().map(SeatId::as_str).collect::<Vec<_>>())
                .map_err(|error| PijError::Adapter {
                    adapter: "store/registry".to_string(),
                    message: format!("could not encode related ids: {error}"),
                })?;
        let rows = sqlx::query(
            "SELECT * FROM seats \
             WHERE id IN (SELECT value FROM json_each(?1)) \
                OR (?2 IS NOT NULL AND harness_session = ?2) \
                OR (?3 IS NOT NULL AND pane = ?3) \
                OR (?4 IS NOT NULL AND pid = ?4) \
             ORDER BY id",
        )
        .bind(ids)
        .bind(related.harness_session.as_deref())
        .bind(related.pane.as_deref())
        .bind(related.pid.map(i64::from))
        .fetch_all(&self.pool)
        .await
        .map_err(adapter_error)?;

        rows.iter().map(row_to_descriptor).collect()
    }

    async fn list_launched(&self, spawn_id: &str) -> Result<Vec<SeatDescriptor>> {
        require_current_schema(&self.pool).await?;
        // `seats_by_spawn` (migration 0003) answers this.
        let rows = sqlx::query("SELECT * FROM seats WHERE spawn_id = ?1 ORDER BY id")
            .bind(spawn_id)
            .fetch_all(&self.pool)
            .await
            .map_err(adapter_error)?;
        rows.iter().map(row_to_descriptor).collect()
    }

    async fn list_live_with(&self, also: &[SeatId]) -> Result<Vec<SeatDescriptor>> {
        require_current_schema(&self.pool).await?;
        let also = serde_json::to_string(&also.iter().map(SeatId::as_str).collect::<Vec<_>>())
            .map_err(|error| PijError::Adapter {
                adapter: "store/registry".to_string(),
                message: format!("could not encode the named seats: {error}"),
            })?;
        let rows = sqlx::query(LIST_LIVE_WITH_SQL)
            .bind(also)
            .fetch_all(&self.pool)
            .await
            .map_err(adapter_error)?;
        rows.iter().map(row_to_descriptor).collect()
    }

    async fn tombstone(&self, seat: &SeatId, reason: &str) -> Result<Seq> {
        self.publish_tombstone(seat.clone(), reason.to_string(), None)
            .await
    }

    async fn tombstone_if_unchanged(
        &self,
        expected: SeatDescriptor,
        reason: String,
    ) -> Result<Seq> {
        self.publish_tombstone(expected.id.clone(), reason, Some(expected))
            .await
    }

    async fn set_activity(
        &self,
        seat: &SeatId,
        state: pij_core::model::SystemState,
        reason: Option<&str>,
    ) -> Result<Option<Seq>> {
        // An unchanged or retired seat publishes nothing.
        match self.get(seat).await? {
            Some(current) if current.tombstoned_at.is_none() && current.state != state => {}
            _ => return Ok(None),
        }
        let pool = self.pool.clone();
        let seat = seat.clone();
        let reason = reason.map(str::to_string);
        let published = self
            .publisher
            .publish_registry(Box::pin(async move {
                owned_write(async move {
                    require_current_schema(&pool).await?;
                    let mut tx = begin_write(&pool).await?;
                    let mut event = activity_event(&seat, state, reason.as_deref())?;
                    let seq = append_in_transaction(&mut tx, &event).await?;
                    // Only the mechanical state, and only on a live row: a
                    // concurrent tombstone, role or declaration is never overwritten.
                    let affected = sqlx::query(
                        "UPDATE seats SET state = ?2, seq = ?3 \
                         WHERE id = ?1 AND tombstoned_at IS NULL AND state != ?2",
                    )
                    .bind(seat.as_str())
                    .bind(state.as_str())
                    .bind(seq.0 as i64)
                    .execute(&mut *tx)
                    .await
                    .map_err(adapter_error)?
                    .rows_affected();
                    if affected == 0 {
                        tx.rollback().await.map_err(adapter_error)?;
                        return Err(PijError::SeatIsGone {
                            seat,
                            tombstone_reason: None,
                        });
                    }
                    tx.commit().await.map_err(adapter_error)?;
                    event.seq = Some(seq);
                    Ok((event, None))
                })
                .await
            }))
            .await;
        match published {
            Ok((seq, _)) => Ok(Some(seq)),
            Err(PijError::SeatIsGone { .. }) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// The registry's list: `?1` harness, `?2` folder, `?3` parent, `?4` pane,
/// each NULL for "any", and `?5` non-zero for live rows only.
pub const LIST_SQL: &str = "SELECT * FROM seats \
     WHERE (?1 IS NULL OR harness = ?1) \
       AND (?2 IS NULL OR folder = ?2) \
       AND (?3 IS NULL OR parent = ?3) \
       AND (?4 IS NULL OR pane = ?4) \
       AND (?5 = 0 OR tombstoned_at IS NULL) \
     ORDER BY id";

/// [`LIST_SQL`] with a pane named (F258 B1): one seek on `seats_by_pane`
/// (migration 0048) instead of a scan of every seat row ever written. The
/// status lines ask this once per render, per session. `INDEXED BY` makes
/// SQLite refuse the query if the index is ever gone. Public so the cost test
/// explains THIS query.
pub const LIST_BY_PANE_SQL: &str = "SELECT * FROM seats INDEXED BY seats_by_pane \
     WHERE pane = ?4 \
       AND (?1 IS NULL OR harness = ?1) \
       AND (?2 IS NULL OR folder = ?2) \
       AND (?3 IS NULL OR parent = ?3) \
       AND (?5 = 0 OR tombstoned_at IS NULL) \
     ORDER BY id";

/// [`LIST_SQL`] for live rows only, no pane named (F258): a walk of
/// `seats_live` (migration 0049), which holds only the live rows in id order,
/// instead of a scan of every seat row ever written. The pane observer asks
/// this every 600 ms and the death sweep every 5 s. `INDEXED BY` makes SQLite
/// refuse the query if the index is ever gone. `?4` is NULL on this branch;
/// it is kept so every list query binds the same five parameters.
pub const LIST_LIVE_SQL: &str = "SELECT * FROM seats INDEXED BY seats_live \
     WHERE tombstoned_at IS NULL \
       AND (?1 IS NULL OR harness = ?1) \
       AND (?2 IS NULL OR folder = ?2) \
       AND (?3 IS NULL OR parent = ?3) \
       AND (?4 IS NULL OR pane = ?4) \
       AND ?5 <> 0 \
     ORDER BY id";

/// [`Registry::list_live_with`] (F259a): the live rows from `seats_live`,
/// then each retired seat named in `?1` (a JSON array of ids), found by
/// primary key. The delivery drain asks it every 5 s with the recipients its
/// queue still owes a row; it visits no other retired row, where `LIST_SQL`
/// scanned every seat row ever written. `CROSS JOIN` keeps the named ids the
/// outer loop, and `INDEXED BY` makes SQLite refuse the query if
/// `seats_live` is ever gone. Public so the cost test explains THIS query.
pub const LIST_LIVE_WITH_SQL: &str = "SELECT * FROM seats INDEXED BY seats_live \
     WHERE tombstoned_at IS NULL \
     UNION ALL \
     SELECT seats.* FROM (SELECT DISTINCT value AS id FROM json_each(?1)) AS named \
     CROSS JOIN seats ON seats.id = named.id \
     WHERE seats.tombstoned_at IS NOT NULL \
     ORDER BY id";

/// The sole seats-row upsert, shared by registry puts and atomic placements.
/// The upsert's guard (F149): a row its owner closed (`tombstone_reason`
/// `owner-close`, or `owner-close: ` and the caller's reason, as
/// `pij_core::model::is_owner_close` reads it) keeps that exact tombstone,
/// neither cleared nor swapped for a reason continuity may lift, unless `?24`
/// lifts it on purpose. Checked against the row as the write finds it, so no
/// snapshot taken before a close can undo it.
const KEEPS_OWNER_CLOSE: &str = " WHERE ?24 OR seats.tombstoned_at IS NULL \
     OR seats.tombstone_reason IS NULL \
     OR (seats.tombstone_reason <> 'owner-close' \
     AND substr(seats.tombstone_reason, 1, 13) <> 'owner-close: ') \
     OR (excluded.tombstoned_at IS seats.tombstoned_at \
     AND excluded.tombstone_reason IS seats.tombstone_reason)";

/// Write `descriptor`'s row. A put that would clear an owner-close tombstone,
/// without `lift_owner_close`, writes nothing and refuses with
/// `E-RS-SEAT-RETIRED` (F149); the caller's transaction must then not commit.
pub(crate) async fn upsert_seat(
    connection: &mut sqlx::SqliteConnection,
    descriptor: &SeatDescriptor,
    seq: Seq,
    lift_owner_close: bool,
) -> Result<()> {
    let cache_proxy_text = descriptor
        .cache_proxy
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| PijError::Adapter {
            adapter: "store/registry".to_string(),
            message: format!("cannot encode cache_proxy: {error}"),
        })?;
    let alt_text = descriptor
        .alt
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|error| PijError::Adapter {
            adapter: "store/registry".to_string(),
            message: format!("cannot encode alt: {error}"),
        })?;
    let written = sqlx::query(&format!(
        "INSERT INTO seats (id, harness, harness_session, pane, pid, proc_start, folder, state, \
         semantic_state, role, parent, relay, tombstoned_at, tombstone_reason, seq, \
         spawn_id, model, provider, effort, cross_session_inbound_accept, native_extension_delivery, \
         extension_build, extension_path, cache_proxy, alt, codex_socket) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, \
         ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?25, ?26, ?27) \
         ON CONFLICT(id) DO UPDATE SET \
         harness=excluded.harness, harness_session=excluded.harness_session, \
         pane=excluded.pane, pid=excluded.pid, proc_start=excluded.proc_start, \
         folder=excluded.folder, state=excluded.state, \
         semantic_state=excluded.semantic_state, role=excluded.role, \
         parent=excluded.parent, relay=excluded.relay, \
         tombstoned_at=excluded.tombstoned_at, \
         tombstone_reason=excluded.tombstone_reason, seq=excluded.seq, \
         spawn_id=excluded.spawn_id, model=excluded.model, \
         provider=excluded.provider, effort=excluded.effort, \
         cross_session_inbound_accept=excluded.cross_session_inbound_accept, \
         native_extension_delivery=excluded.native_extension_delivery, \
         extension_build=excluded.extension_build, extension_path=excluded.extension_path, \
         cache_proxy=excluded.cache_proxy, alt=excluded.alt, codex_socket=excluded.codex_socket\
         {KEEPS_OWNER_CLOSE}"
    ))
    .bind(descriptor.id.as_str())
    .bind(descriptor.harness.as_str())
    .bind(descriptor.harness_session.as_deref())
    .bind(descriptor.pane.as_deref())
    .bind(descriptor.proc.map(|p| i64::from(p.pid)))
    .bind(descriptor.proc.map(|p| p.proc_start as i64))
    .bind(&descriptor.folder)
    .bind(descriptor.state.as_str())
    .bind(descriptor.semantic_state.map(SemanticState::as_str))
    .bind(descriptor.role.as_deref())
    .bind(descriptor.parent.as_ref().map(SeatId::as_str))
    .bind(i64::from(descriptor.relay))
    .bind(descriptor.tombstoned_at.map(|value| value as i64))
    .bind(descriptor.tombstone_reason.as_deref())
    .bind(seq.0 as i64)
    .bind(descriptor.spawn_id.as_deref())
    .bind(descriptor.model.as_deref())
    .bind(descriptor.provider.as_deref())
    .bind(descriptor.effort.as_deref())
    .bind(descriptor.cross_session_inbound_accept.map(i64::from))
    .bind(i64::from(descriptor.native_extension_delivery))
    .bind(descriptor.extension_build.as_deref())
    .bind(descriptor.extension_path.as_deref())
    .bind(lift_owner_close)
    .bind(cache_proxy_text)
    .bind(alt_text)
    .bind(descriptor.codex_socket.as_deref())
    .execute(connection)
    .await
    .map_err(adapter_error)?
    .rows_affected();
    if written == 0 {
        return Err(PijError::GovernanceRefused {
            code: "E-RS-SEAT-RETIRED".to_string(),
            record: descriptor.id.to_string(),
        });
    }
    Ok(())
}
