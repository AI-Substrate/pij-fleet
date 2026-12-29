//! The ports — the only holes in the functional core.
//!
//! # A NINTH PORT IS STOP-AND-ASK
//!
//! Workshop 001 R3 froze six; R3-AMEND-1 admitted `LivenessPort` as the seventh
//! (the PM's stop-and-ask fired exactly as designed: `proc_start` is real IO and
//! cannot be a free function in a crate that performs none). R3-AMEND-10 admitted
//! `SessionStatusPort` as the eighth by prime ruling (plan 157). **Do not add a
//! ninth.** If a unit believes it needs one, that is a prime ruling, recorded in
//! `docs/plans/108-rust-port/assets/workshops/001-architecture.md` — not a trait
//! someone adds while implementing something else. Ports are the seams the whole
//! fan-out is parallel across; a seam that moves mid-wave un-freezes every unit
//! behind it.
//!
//! Each trait is minimal and object-safe: the daemon and CLI wire
//! `Arc<dyn Port>`, config picks the implementation, and the fake is the default
//! so everything runs offline.
//!
//! **Why `async`** (R3-AMEND-2): sqlx — ruled in R1 — has no synchronous API, so
//! a sync `Registry` would force `block_on` inside the store adapter, which
//! deadlocks when called from a tokio worker. `async_trait` is a proc macro, not
//! a runtime: core still has no tokio, and the arch gate proves it. Every port is
//! async, including the ones whose implementations happen to be synchronous
//! today, so a later adapter can become async without changing the seam.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;

use crate::error::Result;
use crate::fyi::HeldFyi;
use crate::model::{
    BindHealth, DeliveryOrigin, DeliveryOutcome, Event, Harness, Job, JobId, ModelRow, Msg,
    Outcome, Pane, PaneProcess, ProcIdentity, Readiness, SeatDescriptor, SeatId, Seq,
};
use crate::session_status::{SessionStatusReply, SessionTarget};

/// Rewrites a carrier's job payload so it carries the claimed FYIs.
pub type AttachFyis = std::sync::Arc<dyn Fn(&str, &[HeldFyi]) -> Result<String> + Send + Sync>;

/// How to narrow a registry listing. Absent fields mean "do not filter",
/// distinct from a field set to an empty value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatFilter {
    /// Only seats on this harness.
    pub harness: Option<Harness>,
    /// Only seats whose folder equals this absolute path.
    pub folder: Option<String>,
    /// Only seats governed by this parent.
    pub parent: Option<SeatId>,
    /// Only seats whose recorded pane is this one, live or retired (F182: a
    /// caller resolved by its pane reads those rows, not the whole roster).
    pub pane: Option<String>,
    /// Only seats that are not tombstoned (F185: the at-rest loops read the
    /// live seats, not every retired row).
    pub live_only: bool,
}

/// The rows a registration can read about one claim (F185): any seat whose id
/// is one of `ids`, or whose native session, pane or pid is the claim's. A
/// row matching none of these is never consulted by the claim's checks, so
/// they read this instead of the whole roster.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RelatedSeats {
    /// Seat ids the claim names or carries forward.
    pub ids: Vec<SeatId>,
    /// The claim's harness session.
    pub harness_session: Option<String>,
    /// The claim's pane.
    pub pane: Option<String>,
    /// The claim's process id (any start time: paneless matching uses the pid).
    pub pid: Option<u32>,
}

impl RelatedSeats {
    /// Whether `seat` is one of the related rows.
    #[must_use]
    pub fn matches(&self, seat: &SeatDescriptor) -> bool {
        self.ids.contains(&seat.id)
            || self
                .harness_session
                .as_ref()
                .is_some_and(|session| seat.harness_session.as_ref() == Some(session))
            || self
                .pane
                .as_ref()
                .is_some_and(|pane| seat.pane.as_ref() == Some(pane))
            || self
                .pid
                .is_some_and(|pid| seat.proc.is_some_and(|proc| proc.pid == pid))
    }
}

/// The binding replaced by one committed registry write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PutBinding {
    /// No row existed for this id before the write.
    pub inserted: bool,
    /// The old process, not the incoming claim. `None` can also mean an unbound row.
    pub previous_proc: Option<ProcIdentity>,
    /// The parent the committed row holds (kept or written).
    pub parent: Option<SeatId>,
}

/// The seat roster: who exists, what they are, who governs them.
///
/// Single-writer at the store level. `get` returning `None` means the seat is
/// ABSENT — never conflated with a seat that exists and has empty fields, which
/// is the distinction TS's `E-NOREG` lost.
#[async_trait]
pub trait Registry: Send + Sync {
    /// The descriptor for `seat`, or `None` when there is no row.
    async fn get(&self, seat: &SeatId) -> Result<Option<SeatDescriptor>>;

    /// Write a descriptor, returning the sequence number of the write.
    /// Persist-before-mutate: the row exists before anything acts on it.
    async fn put(&self, descriptor: SeatDescriptor) -> Result<Seq>;

    /// Write and report the previous binding in the same atomic operation.
    ///
    /// `put` implementations delegate with
    /// `self.put_reporting(descriptor).await.map(|(seq, _)| seq)`.
    /// A separate `get` before or after `put` cannot satisfy this contract.
    async fn put_reporting(&self, d: SeatDescriptor) -> Result<(Seq, PutBinding)>;

    /// [`Self::put_reporting`], except an existing row keeps the `parent` it
    /// holds at commit time (plan 166). A writer that does not claim a parent
    /// must use this: its snapshot may predate a committed link, and a full-row
    /// put would silently revert that placement. Read and write under the same
    /// serialization/transaction boundary; there is no read-then-write default.
    async fn put_reporting_keeping_parent(&self, d: SeatDescriptor) -> Result<(Seq, PutBinding)>;

    /// [`Self::put_reporting`] (`keep_parent` false) or
    /// [`Self::put_reporting_keeping_parent`] (true) that may clear an
    /// owner-close tombstone (F149). Only `revive` and a verified
    /// `adopt --reclaim` use it. The store's other puts refuse to clear one,
    /// with `E-RS-SEAT-RETIRED`, in the statement that writes, so a writer
    /// that read the seat live before its owner closed it cannot erase the
    /// close. In-memory fakes keep no such guard, so this default delegates.
    async fn put_lifting_owner_close(
        &self,
        d: SeatDescriptor,
        keep_parent: bool,
    ) -> Result<(Seq, PutBinding)> {
        if keep_parent {
            self.put_reporting_keeping_parent(d).await
        } else {
            self.put_reporting(d).await
        }
    }

    /// Every seat matching `filter`, ordered by id so callers can diff listings.
    async fn list(&self, filter: SeatFilter) -> Result<Vec<SeatDescriptor>>;

    /// Every seat [`RelatedSeats::matches`] keeps, ordered by id as [`Self::list`]
    /// orders (F185). The default filters the whole roster; a store answers it
    /// with one query.
    async fn list_related(&self, related: &RelatedSeats) -> Result<Vec<SeatDescriptor>> {
        let mut seats = self.list(SeatFilter::default()).await?;
        seats.retain(|seat| related.matches(seat));
        Ok(seats)
    }

    /// Every seat, live or retired, that names `spawn_id` as its launch,
    /// ordered by id (F255). The default filters the whole roster; a store
    /// answers it from its spawn-id index.
    async fn list_launched(&self, spawn_id: &str) -> Result<Vec<SeatDescriptor>> {
        let mut seats = self.list(SeatFilter::default()).await?;
        seats.retain(|seat| seat.spawn_id.as_deref() == Some(spawn_id));
        Ok(seats)
    }

    /// Every live seat, and each seat named in `also` that is retired,
    /// ordered by id (F259a). The delivery drain passes the recipients its
    /// queue still owes a row ([`Queue::owed_recipients`]), so it never reads
    /// the retired seats it has nothing for. The default filters the whole
    /// roster; a store answers it from its live index and primary key.
    async fn list_live_with(&self, also: &[SeatId]) -> Result<Vec<SeatDescriptor>> {
        let mut seats = self.list(SeatFilter::default()).await?;
        seats.retain(|seat| seat.tombstoned_at.is_none() || also.contains(&seat.id));
        Ok(seats)
    }

    /// Mark a seat dead, keeping the row and the reason. Rows are tombstoned,
    /// never deleted: a seat that vanishes takes its own post-mortem with it.
    async fn tombstone(&self, seat: &SeatId, reason: &str) -> Result<Seq>;

    /// Tombstone only if the complete current raw descriptor still equals `expected`.
    ///
    /// Compare and mutate under the same serialization/transaction boundary.
    /// Missing or changed snapshots refuse with `E-RS-INCARNATION-CHANGED`,
    /// without changing the descriptor or recording an event. Callers must use
    /// a raw Registry snapshot, never a joined or machine-stamped API view.
    /// This is a safety brake, not a liveness policy: it can only veto a mutation
    /// the caller already requested. There is deliberately no read-then-write default.
    async fn tombstone_if_unchanged(&self, expected: SeatDescriptor, reason: String)
    -> Result<Seq>;

    /// Record a live seat's own busy/idle observation (plan 158), changing only
    /// its mechanical `state` and nothing else on the row. `None` when nothing
    /// changed: the seat is absent, tombstoned, or already in `state`. A
    /// read-then-put here would overwrite a concurrent tombstone, role or
    /// declaration with the stale row it read. `reason` travels on the
    /// `seat.activity` fact when the daemon corrects a state it did not observe
    /// from the seat itself (e.g. `stale working (esc)`).
    async fn set_activity(
        &self,
        seat: &SeatId,
        state: crate::model::SystemState,
        reason: Option<&str>,
    ) -> Result<Option<Seq>>;
}

/// What [`TmuxPort::attach_pane_tap`] found (F266).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapAttach {
    /// The adapter already tracks this sink and tmux reports the pane's pipe
    /// open. That does not prove the reader process is alive: a dead reader
    /// shows as an open pipe until the pane next writes, after which tmux
    /// closes it and the next attach answers [`TapAttach::Attached`].
    Kept,
    /// A pipe was started (a first attach, an adopted orphan, or a repair of
    /// one that had vanished): bytes the pane wrote before it were never
    /// sensed, so nothing read from the screen earlier can be trusted as
    /// unchanged.
    Attached,
}

/// What one [`TmuxPort::sweep_orphan_taps`] pass did, so a removal is attributable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TapSweep {
    /// Unledgered sinks this pass took ownership of (the one-time legacy claim).
    pub claimed: u64,
    /// Sinks removed because their pane is gone.
    pub removed: u64,
    /// Bytes those sinks held.
    pub removed_bytes: u64,
    /// Orphaned sinks spared because they were written within the grace.
    pub spared_recent: u64,
}

/// The append-only history: reports, events, receipts.
#[async_trait]
pub trait Spine: Send + Sync {
    /// Append one event, returning its sequence number.
    async fn append(&self, event: Event) -> Result<Seq>;

    /// Events after `since`, oldest first, optionally only for one seat.
    async fn tail(&self, seat: Option<&SeatId>, since: Seq) -> Result<Vec<Event>>;

    /// At most `limit` events after `since`, oldest first, from every seat.
    ///
    /// The replay read for an event stream: a keyset page by `seq`, so its cost
    /// follows `limit`, never the backlog behind the cursor. Required, like
    /// [`Self::newest`]: a default of `tail(None, since)` truncated would read
    /// the whole backlog for one page (plan 187).
    async fn tail_page(&self, since: Seq, limit: usize) -> Result<Vec<Event>>;

    /// The highest assigned sequence, or `Seq(0)` for an empty spine.
    ///
    /// One indexed read. Required, not defaulted to `tail(None, Seq(0))`: that
    /// default decoded a 3M-row spine on every cursor attach (plan 185, D1), and
    /// a wrapper that forgot to delegate would silently bring it back.
    async fn newest(&self) -> Result<Seq>;

    /// The highest-sequence event of one seat, of any kind, or `None`.
    ///
    /// One seek on the `(seat, seq)` index. Required, not defaulted to
    /// `tail(Some(seat), ..).last()`: that reads the seat's whole history, and
    /// one seat held 3.59M junk rows (issue #119).
    async fn latest(&self, seat: &SeatId) -> Result<Option<Event>>;

    /// At most `limit` of one seat's events after `since`, oldest first.
    ///
    /// A keyset page on the `(seat, seq)` index, so its cost follows `limit`,
    /// never the seat's history. Required for the reason [`Self::tail_page`] is.
    async fn seat_page(&self, seat: &SeatId, since: Seq, limit: usize) -> Result<Vec<Event>>;

    /// Latest event for one mandatory seat matching any non-empty `kinds`.
    ///
    /// Mandatory seat scope is the load-bearing bound: callers cannot ask an
    /// unscoped hot-path question and filter the unbounded ledger afterward.
    /// Implementations return at most one highest-sequence row and refuse an
    /// empty kind set rather than silently broadening it.
    async fn latest_matching(&self, seat: &SeatId, kinds: &[&str]) -> Result<Option<Event>>;

    /// Every event for one mandatory seat matching any non-empty `kinds`,
    /// oldest first by sequence.
    ///
    /// The seat's rows of those kinds, read through the `(seat, kind)` index:
    /// the cost follows the rows returned, never the spine and never the seat's
    /// other kinds. Required, not defaulted to `tail(Some(seat), ..)` filtered:
    /// that default walked the whole spine three times per `/v1/state` card
    /// (plan 188), and a wrapper that forgot to delegate would bring it back.
    /// Refuses an empty kind set rather than silently broadening it.
    async fn all_matching(&self, seat: &SeatId, kinds: &[&str]) -> Result<Vec<Event>>;

    /// [`Self::all_matching`], only the events after `after`, oldest first.
    ///
    /// The same `(seat, kind)` seek, starting past `after`: a caller that keeps
    /// a projection reads only what is new since its last read, so its cost
    /// follows the rows added since, never the seat's history (F209). Required
    /// for the reason [`Self::all_matching`] is.
    async fn all_matching_after(
        &self,
        seat: &SeatId,
        kinds: &[&str],
        after: Seq,
    ) -> Result<Vec<Event>>;

    /// Latest event for one seat and kind whose JSON payload names `msg_id`.
    ///
    /// The spine performs the predicate in its bounded query; callers must not
    /// materialize seat history to recover an older per-message fact.
    async fn latest_matching_message(
        &self,
        seat: &SeatId,
        kind: &str,
        msg_id: &str,
    ) -> Result<Option<Event>>;

    /// One page of one seat's events of one kind, ordered by `(at, seq)` and
    /// strictly after the window's `(since_at, after)` cursor, at most
    /// `window.limit()`. Seat and kind scope are mandatory so the spine seeks
    /// its `(seat, kind, at)` index: the cost follows the rows returned, not the
    /// seat's history. [`SpineWindow::next`] pages onward.
    async fn matching_since(&self, seat: &SeatId, window: &SpineWindow) -> Result<Vec<Event>>;
}

/// A validated page request for [`Spine::matching_since`].
///
/// Validation happens once, here, so every spine implementation receives the
/// same in-range bounds: SQLite stores `at` and `seq` as signed 64-bit integers,
/// and a bound it cannot represent is refused rather than clamped differently by
/// each adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpineWindow {
    kind: String,
    since_at: u64,
    after: Seq,
    limit: usize,
}

impl SpineWindow {
    /// The largest page any caller may request.
    pub const MAX_LIMIT: usize = 1_000;

    /// # Errors
    /// An empty kind, a `since_at` or `after` beyond `i64::MAX`, or a `limit`
    /// outside `1..=MAX_LIMIT`.
    pub fn new(kind: &str, since_at: u64, after: Seq, limit: usize) -> Result<Self> {
        let refuse = |message: &str| {
            Err(crate::error::PijError::Adapter {
                adapter: "spine/window".to_string(),
                message: message.to_string(),
            })
        };
        if kind.is_empty() {
            return refuse("matching_since requires an event kind");
        }
        if i64::try_from(since_at).is_err() || i64::try_from(after.0).is_err() {
            return refuse("matching_since bounds must fit a signed 64-bit integer");
        }
        if !(1..=Self::MAX_LIMIT).contains(&limit) {
            return refuse("matching_since limit must be between 1 and MAX_LIMIT");
        }
        Ok(Self {
            kind: kind.to_string(),
            since_at,
            after,
            limit,
        })
    }

    /// The one event kind.
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// Cursor time, epoch ms: the first page includes events at exactly this time.
    #[must_use]
    pub fn since_at(&self) -> u64 {
        self.since_at
    }

    /// Cursor sequence: among events at `since_at`, only those after this one.
    #[must_use]
    pub fn after(&self) -> Seq {
        self.after
    }

    /// Most events in one page.
    #[must_use]
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Whether an event belongs to this window: its kind, with `(at, seq)`
    /// strictly after the cursor. The seat is the caller's scope.
    #[must_use]
    pub fn admits(&self, event: &Event) -> bool {
        event.kind == self.kind
            && event
                .seq
                .is_some_and(|seq| (event.at, seq) > (self.since_at, self.after))
    }

    /// The window for the page after `page`, or `None` when `page` was the last.
    #[must_use]
    pub fn next(&self, page: &[Event]) -> Option<Self> {
        if page.len() < self.limit {
            return None;
        }
        page.last().and_then(|event| {
            event.seq.map(|after| Self {
                since_at: event.at,
                after,
                ..self.clone()
            })
        })
    }
}

/// Authority-owned identity and outcome committed by a delivery acknowledgement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryAck {
    /// Recipient from the claimed job's serial key, never a request body.
    pub recipient: SeatId,
    /// Message identity from the claimed job's dedupe key.
    pub msg_id: String,
    /// Evidence actually committed to the delivered ledger.
    pub origin: DeliveryOrigin,
}

/// Result of atomically consulting destination delivery history and enqueueing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliveryEnqueue {
    /// A live queue row now owns the message, whether newly inserted or collapsed.
    Queued {
        /// Durable row identity.
        job_id: JobId,
        /// Persisted `not_before` eligibility in Unix milliseconds.
        not_before_ms: u64,
    },
    /// This destination already delivered the message with the recorded evidence.
    AlreadyDelivered(DeliveryOrigin),
}

/// Why a deferral is a no-op: a bad job id is not an already-finished delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferNoopReason {
    /// This authority has no such job.
    Absent,
    /// The job has already been acknowledged or failed.
    Terminal,
}

/// Result of changing a live delivery's eligibility without recording failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeferOutcome {
    /// The authority returned this delivery to pending; identity comes from the row.
    Deferred {
        /// Recipient recorded by the queue, not asserted by an HTTP caller.
        recipient: SeatId,
        /// Message id recorded by the queue.
        msg_id: String,
    },
    /// The row is absent or terminal; deferral cannot resurrect it.
    NotLive {
        /// Distinguishes caller identity mistakes from benign completion races.
        reason: DeferNoopReason,
    },
}

/// Result of releasing a pending delivery without revoking an active reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseOutcome {
    /// This pending row is eligible now; identity is authority-owned.
    Released {
        /// Recipient recorded by the queue.
        recipient: SeatId,
        /// Message id recorded by the queue.
        msg_id: String,
    },
    /// A reader already owns the row; its claim and deadline were not changed.
    NotDeferred,
    /// No live delivery remains, with a diagnostic reason.
    NotLive {
        /// Absent ids are caller mistakes; terminal rows are benign races.
        reason: DeferNoopReason,
    },
}

/// A terminally parked queue row, retained for inbox inspection and receipts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParkedDelivery {
    /// Durable queue identity.
    pub job_id: JobId,
    /// Preserved message and attempt.
    pub job: Job,
    /// Terminal recovery reason.
    pub outcome: crate::model::DeliveryFailure,
}

/// Evidence committed with a parked row, not a post-commit logging request.
pub struct ParkingEvidence<'a> {
    /// Exact terminal recovery vocabulary.
    pub outcome: crate::model::DeliveryFailure,
    /// Operator evidence or the bounded recovery reason.
    pub reason: &'a str,
    /// Unix milliseconds of the transition.
    pub at: u64,
}

/// Extension body lease policy and the recipient's observed expiry brake.
#[derive(Clone, Copy)]
pub struct ExtensionLease {
    /// Positive lease duration in seconds.
    pub seconds: u64,
    /// Renew expired bodies for the worker's non-tombstoned working seat.
    /// This can only suppress recovery; controls never receive this protection.
    pub renew_working: bool,
}

/// Atomic extension lease recovery followed by the ordinary serial claim.
#[derive(Default)]
pub struct ExtensionClaim {
    /// Zero or one next runnable delivery.
    pub claimed: Option<(JobId, Job)>,
    /// Rows whose third expired lease parked them in the same transaction.
    pub parked: Vec<ParkedDelivery>,
    /// Already persisted events for ordered live publication, possibly empty.
    pub events: Vec<Event>,
}

/// One row of a queued [`Queue::enqueue_all`] batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Enqueued {
    /// The live row's id: new, or the one this job collapsed onto.
    pub id: JobId,
    /// True when this job made a new row; false when it collapsed onto a live
    /// row carrying the same payload.
    pub fresh: bool,
}

/// The answer to [`Queue::enqueue_all`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchEnqueue {
    /// Every job queued, or collapsed onto a live row with the same payload.
    Queued(Vec<Enqueued>),
    /// Job `index` reuses the key of live row `id`, whose payload differs.
    /// Nothing from the batch was queued.
    Conflict {
        /// Position of the colliding job in the batch.
        index: usize,
        /// The live row it collided with.
        id: JobId,
        /// What that live row will actually run.
        live_payload: String,
    },
}

/// Only new mail from the addressed seat can answer a human send.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct AnswerFilter {
    /// Seat and optional machine, in the same namespace as the original send.
    pub sender: crate::model::Destination,
    /// Prefer an explicit reply over other eligible mail, FIFO within each group.
    pub sent_id: String,
    /// Queue high-water mark taken immediately before sending.
    pub after: JobId,
}

/// The job queue every delivery and sidecar rides on (R4).
#[async_trait]
pub trait Queue: Send + Sync {
    /// Enqueue, collapsing onto any LIVE job with the same `dedupe_key` — N
    /// rapid submits become one row, and the returned id is that row's.
    async fn enqueue(&self, job: Job) -> Result<JobId>;

    /// Enqueue `jobs` in order, all or nothing (plan 183 N1/N3).
    ///
    /// A job whose key is live collapses onto that row, as [`Queue::enqueue`]
    /// does, only when the live row carries the same payload; a differing
    /// payload is a [`BatchEnqueue::Conflict`] and nothing from the batch is
    /// queued, so a producer never answers with a receipt for bytes that will
    /// not be sent. Production stores make the batch ONE transaction: an error
    /// part-way leaves nothing from it queued.
    ///
    /// This default exists only so test wrapper queues compile. It is NOT
    /// atomic and detects no conflict: it enqueues one job at a time and
    /// reports every row as fresh.
    async fn enqueue_all(&self, jobs: Vec<Job>) -> Result<BatchEnqueue> {
        let mut queued = Vec::with_capacity(jobs.len());
        for job in jobs {
            queued.push(Enqueued {
                id: self.enqueue(job).await?,
                fresh: true,
            });
        }
        Ok(BatchEnqueue::Queued(queued))
    }

    /// Enqueue one destination delivery unless its durable delivered-id record exists.
    ///
    /// The delivered check and live-row insert are one write transaction. Splitting
    /// them lets an acknowledgement commit between a stale check and the insert,
    /// freeing the live key and admitting the same message twice (R4-AMEND-3).
    async fn enqueue_delivery(&self, job: Job) -> Result<DeliveryEnqueue>;

    /// Claim the next runnable job of any of `kinds` for `worker`. At most one
    /// job per `serial_key` is claimed at a time, so two workers never act on
    /// one entity concurrently.
    async fn claim(&self, kinds: &[String], worker: &str) -> Result<Option<(JobId, Job)>>;

    /// Record a boundary before sending, so old unread mail is never an answer.
    async fn answer_boundary(&self) -> Result<JobId> {
        Err(crate::error::PijError::Adapter {
            adapter: "queue".into(),
            message: "this queue does not support waiting for answers".into(),
        })
    }

    /// Select and claim atomically, without leasing or reordering other mail.
    async fn claim_answer(
        &self,
        _seat: &SeatId,
        _filter: &AnswerFilter,
    ) -> Result<Option<(JobId, Job)>> {
        Err(crate::error::PijError::Adapter {
            adapter: "queue".into(),
            message: "this queue does not support filtered claims".into(),
        })
    }

    /// Claim an OMP/Pi extension inbox, using a short lease for body rows only.
    /// Controls retain the ordinary lease and unknown-execution terminal semantics.
    /// Real queue and spine must share one store. The in-memory fake appends
    /// through `spine` before its infallible mutation under the publisher lock.
    async fn claim_extension(
        &self,
        kinds: &[String],
        worker: &str,
        lease: ExtensionLease,
        at: u64,
        spine: &dyn Spine,
        recovery_allowed: bool,
    ) -> Result<ExtensionClaim>;

    /// Inspect terminal recovery rows; these are never claimable.
    async fn peek_parked(&self, kinds: &[String]) -> Result<Vec<ParkedDelivery>>;

    /// Explicit manual recovery of a native-receiver-unavailable body only.
    /// Preserves its id/history, increments the attempt, and releases to pending.
    /// Other outcomes, a foreign recipient, or a conflicting live row return false.
    async fn recover_native_delivery(&self, job: JobId, recipient: &SeatId) -> Result<bool>;

    /// F260: return every body held for `recipient` (parked
    /// native-receiver-unavailable within its hold, `jobs.not_before` in the
    /// future) to pending, oldest first, each behind the same guards as
    /// [`Queue::recover_native_delivery`]: never one already delivered, never
    /// beside a live row of the same message. Rows parked before F260 carry no
    /// hold and are never returned. Returns the recovered rows.
    ///
    /// This default REFUSES: a wrapper that has not implemented it must not
    /// answer "nothing held".
    async fn recover_held_native_deliveries(
        &self,
        recipient: &SeatId,
    ) -> Result<Vec<(JobId, Job)>> {
        let _ = recipient;
        Err(crate::error::PijError::Adapter {
            adapter: "queue".to_string(),
            message: "this queue cannot hold native deliveries".to_string(),
        })
    }

    /// F260: how many bodies are held for `recipient` now.
    ///
    /// This default REFUSES, so a caller enforcing the hold limit holds nothing.
    async fn held_native_count(&self, recipient: &SeatId) -> Result<u64> {
        let _ = recipient;
        Err(crate::error::PijError::Adapter {
            adapter: "queue".to_string(),
            message: "this queue cannot hold native deliveries".to_string(),
        })
    }

    /// F260: end the hold on one parked body at once, so it is never recovered,
    /// and decide its sender's expiry notice (F270: a three-way answer, so a
    /// decision that can never change is recorded once, not re-made every sweep).
    /// [`HoldExpiry::Owed`]: the message is not delivered, and no other copy of
    /// it (a same-id resend) is still queued, running or held for this
    /// recipient. [`HoldExpiry::Deferred`]: such a copy is still on its way.
    /// [`HoldExpiry::Settled`]: it was recovered, delivered, or is not this
    /// recipient's park.
    ///
    /// This default REFUSES, so no expiry notice is sent for a body that might
    /// still be delivered.
    ///
    /// [`HoldExpiry::Owed`]: crate::delivery::HoldExpiry::Owed
    /// [`HoldExpiry::Deferred`]: crate::delivery::HoldExpiry::Deferred
    /// [`HoldExpiry::Settled`]: crate::delivery::HoldExpiry::Settled
    async fn expire_native_hold(
        &self,
        job: JobId,
        recipient: &SeatId,
    ) -> Result<crate::delivery::HoldExpiry> {
        let _ = (job, recipient);
        Err(crate::error::PijError::Adapter {
            adapter: "queue".to_string(),
            message: "this queue cannot hold native deliveries".to_string(),
        })
    }

    /// Park only the named live head at the observed attempt. Native receiver
    /// unavailability may also park an unclaimed/deferred head; other outcomes
    /// require a running claim. Completion/reclaim races return None unchanged.
    async fn park_delivery(
        &self,
        job: JobId,
        recipient: &SeatId,
        attempt: u32,
        evidence: &ParkingEvidence<'_>,
        spine: &dyn Spine,
    ) -> Result<(Option<Job>, Vec<Event>)>;

    /// The payload of every pending or running job of any of `kinds`: one
    /// read, so a caller deleting something a job needs can first ask which
    /// live jobs need it (plan 183 review B1/S1).
    ///
    /// This default REFUSES rather than answering "none": a wrapper that has
    /// not implemented it must make its caller keep everything, never delete.
    async fn live_payloads(&self, kinds: &[String]) -> Result<Vec<String>> {
        let _ = kinds;
        Err(crate::error::PijError::Adapter {
            adapter: "queue".to_string(),
            message: "this queue cannot list live payloads".to_string(),
        })
    }

    /// Inspect the oldest live job of any of `kinds` without claiming or
    /// otherwise mutating it. Pending and already-claimed rows remain visible;
    /// repeated peeks return the same row until another actor completes it.
    async fn peek(&self, kinds: &[String]) -> Result<Option<(JobId, Job)>>;

    /// Every seat with an open (pending or running) row of its
    /// [`crate::delivery::delivery_kind`] or [`crate::delivery::control_kind`],
    /// ordered by id, or `None` when this queue cannot say (F259a). The
    /// delivery drain lists the live seats plus these instead of every seat
    /// ever written; `None` makes it list every seat, so a queue that cannot
    /// answer costs only the old full list, never a recipient. The answer is
    /// this queue's own: a registry's store may not hold the queue being
    /// drained (B331-01).
    async fn owed_recipients(&self) -> Result<Option<Vec<SeatId>>> {
        Ok(None)
    }

    /// How long until a live row of `kinds` next becomes claimable on a timer,
    /// as [`Self::claim`] (the ordinary lease) decides it: the earliest instant
    /// AFTER `since` at which a pending row's `not_before` falls due or a
    /// running claim's lease lapses, as a wait from now (zero when it has
    /// already passed). `None` when there is no such instant. Read-only.
    ///
    /// `since` is when the caller's empty claim read the queue, taken before
    /// that claim: an instant crossed between the claim and this read is
    /// returned as due now, never dropped (review R310-F001). An instant at or
    /// before `since` was already claimable to that claim, so a row it left
    /// behind (held behind its serial key's running claim) is not returned
    /// and never re-polled.
    ///
    /// A claim wait sleeps until this instant instead of polling (F258). Work
    /// that becomes claimable WITHOUT a timer (an enqueue, an ack, a release)
    /// is not covered here: the waiter hears of it by event, or at its backstop.
    async fn next_claimable_in(
        &self,
        kinds: &[String],
        since: SystemTime,
    ) -> Result<Option<Duration>>;

    /// Inspect one running destination-delivery job by its authoritative id.
    /// Unknown, pending, terminal, and non-delivery jobs return `None`.
    /// This read does not claim, acknowledge, or extend the job's lease;
    /// acknowledgement must still validate the running claim.
    async fn claimed_delivery(&self, job: JobId) -> Result<Option<Job>>;

    /// Inspect the terminal state of this recipient's body delivery without mutation.
    /// Unknown, live, foreign and control jobs return `None`.
    async fn terminal_delivery_state(
        &self,
        job: JobId,
        recipient: &SeatId,
    ) -> Result<Option<&'static str>>;

    /// Refresh only the named recipient's running body claim at this attempt.
    /// False means the claim changed, is not a body, or belongs to another seat.
    /// No acknowledgement, delivered-id evidence, attempt, or expiry is recorded.
    async fn heartbeat_delivery(
        &self,
        job: JobId,
        recipient: &SeatId,
        attempt: u32,
    ) -> Result<bool>;

    /// Record how a claimed job ended, freeing its serial key.
    async fn ack(&self, job: JobId, outcome: Outcome) -> Result<()>;

    /// Atomically acknowledge delivery, record its evidence, and enforce retention.
    ///
    /// The queue owns the configured per-recipient POLICY bound, so every caller
    /// observes one retention rule. Record, prune, and acknowledgement are one
    /// transaction; a crash cannot expose only part of the delivery fact.
    /// Returns identity from the claimed job only after commit. Callers must use
    /// it for audit attribution instead of trusting a request-body seat.
    async fn ack_delivery(&self, job: JobId, origin: DeliveryOrigin) -> Result<DeliveryAck>;

    /// CLAIM the right to deliver `msg_id` to `recipient`, or learn who already did.
    ///
    /// **R4-AMEND-4.** Returns `None` when the claim is now ours, `Some(origin)`
    /// when the recipient already has this message — atomically, because a
    /// separate read and write reintroduce exactly the check-then-act race the
    /// ledger exists to remove.
    ///
    /// It exists for the DIRECT delivery path, which claims no job and therefore
    /// never reached [`Self::ack_delivery`]'s ledger write. Review found the
    /// duplicate window open on its likeliest case — first attempt online, caller
    /// retries after an ambiguous failure, message delivered twice.
    ///
    /// **Claim BEFORE injecting, and compensate if the injection fails.** The
    /// inverse window is the worse one: a claim that lands while the delivery does
    /// not turns the retry into a replayed `Delivered { origin }` for a message
    /// that never arrived — a lost message wearing our most confident receipt. A
    /// synchronous failure must call [`Self::forget_delivered`]. A hard crash
    /// between the two is the NAMED residual window.
    ///
    /// The ledger key is `(recipient, sender_machine, msg_id, sender)`: a
    /// forwarded message's id lives in its machine's namespace (plan 164 review
    /// F02), `None` is a local sender, and an id is only unique per sender seat
    /// (F270: the same id from two seats is two messages). A ledger row from
    /// before F270 records no sender and matches any.
    async fn note_delivered(
        &self,
        recipient: &SeatId,
        msg_id: &str,
        sender_machine: Option<&str>,
        sender: &SeatId,
        origin: DeliveryOrigin,
    ) -> Result<Option<DeliveryOrigin>>;

    /// Release a claim taken by [`Self::note_delivered`] whose delivery failed.
    ///
    /// Compensation, not deletion-as-policy: it exists so a synchronous injection
    /// failure cannot leave the ledger claiming a delivery that never happened.
    async fn forget_delivered(
        &self,
        recipient: &SeatId,
        msg_id: &str,
        sender_machine: Option<&str>,
        sender: &SeatId,
    ) -> Result<()>;

    /// Whether a delivery of `msg_id` from `sender` to `recipient` was ever
    /// admitted: recorded as delivered, or present as a delivery job in any
    /// state. Read-only. Another seat's message under the same id is not this
    /// one (F270).
    ///
    /// The FYI namespace is separate and deliberately not consulted.
    async fn admitted(
        &self,
        recipient: &SeatId,
        msg_id: &str,
        sender_machine: Option<&str>,
        sender: &SeatId,
    ) -> Result<bool>;

    /// Return a CLAIMED job to pending, after `delay`, counting the attempt.
    ///
    /// **R4-AMEND-1**, ratified after two wave-4 units found the same hole from
    /// opposite ends: remote send needed a failed forward to stay queued, and the
    /// pointer rung needed an announced claim to be re-announceable. Neither could
    /// be built, because `claim` and `ack` are the only transitions and `ack` is
    /// TERMINAL — ack-then-enqueue has a crash window that LOSES the body, and
    /// enqueue-then-ack collapses onto the still-live row it is trying to replace.
    ///
    /// **Atomic, and the ONE writer of `attempt`.** The return to pending and the
    /// increment happen in a single transaction, in the one place that owns queue
    /// state. The fork split attempt counting between its daemon and its consumers
    /// and that split IS the root cause of its still-open G25, where `attempt`
    /// never moved, `parked` was unreachable, and pointers re-announced every 90
    /// seconds for ever. A second writer here recreates that bug exactly.
    ///
    /// `delay` is a not-before time, so a caller expresses backoff by passing it
    /// rather than by sleeping and hoping nothing else claims the row meanwhile.
    async fn retry(&self, job: JobId, delay: Duration) -> Result<()>;

    /// Record one deferred attempt on a live destination job without changing its
    /// claim, attempt, eligibility, message, or delivery evidence. Absent/terminal
    /// rows are unchanged. Count and first-deferral time survive restarts.
    ///
    /// Commit the diagnostic and a sampled `delivery.held` event together: first
    /// attempt, then at most once per minute per job regardless of reason. Each
    /// sample carries the current reason and changes since the previous sample.
    /// Returned events already carry their durable sequence; publish with the
    /// existing committed-event bus. Real queue/spine must share one store; the
    /// fake appends before infallible mutation under the publisher ordering lock.
    async fn record_delivery_deferral(
        &self,
        job: JobId,
        reason: &str,
        draft_sha: Option<&str>,
        at: u64,
        spine: &dyn Spine,
    ) -> Result<Vec<Event>>;

    /// F276: fail, oldest first and at most `limit`, the open (pending or
    /// running) `delivery:<seat>` and `delivery-control:<seat>` jobs of
    /// `recipients`, retired seats the caller chose, as
    /// [`crate::model::DeliveryFailure::RecipientRetired`]. The real queue
    /// checks each recipient's tombstone again in the same transaction and
    /// retires only one still tombstoned before `tombstoned_before_ms`, so a
    /// revive that lifted it first keeps every job (a brake on the caller's
    /// stale roster). A job whose payload decodes as a message gets the
    /// canonical `delivery.outcome` and `delivery.parked` events, appended in
    /// the same transaction and returned with their sequences for the
    /// committed-event bus; one that does not is failed with none (there is
    /// no sender to tell). The fake has no roster and trusts `recipients`.
    async fn retire_recipient_jobs(
        &self,
        recipients: &[SeatId],
        tombstoned_before_ms: u64,
        limit: usize,
        at: u64,
        spine: &dyn Spine,
    ) -> Result<Vec<Event>>;

    /// Read diagnostic facts for this recipient's live delivery jobs only.
    /// Completion hides active state but retains the historical job fields.
    async fn delivery_deferrals(
        &self,
        recipient: &SeatId,
    ) -> Result<Vec<crate::model::DeliveryDeferral>>;

    /// Return a live delivery (pending or running) to pending until `delay` elapses.
    /// Clears worker/claim ownership and preserves attempt, body, and delivery evidence.
    /// Zero delay makes a deferred row immediately eligible. Non-delivery jobs are
    /// refused; absent or terminal jobs return [`DeferOutcome::NotLive`].
    async fn defer(&self, job: JobId, delay: Duration) -> Result<DeferOutcome>;

    /// Clear a pending delivery's deadline atomically, preserving its attempts and body.
    /// Running rows return [`ReleaseOutcome::NotDeferred`] without losing ownership;
    /// absent/terminal rows are named no-ops and non-delivery rows are refused.
    async fn release_deferred(&self, job: JobId) -> Result<ReleaseOutcome>;

    // --- held FYIs (plan 158) ----------------------------------------------
    //
    // Queue-owned because an FYI is deferred delivery: its row and its spine
    // fact commit together, like a deferral. Real queue and spine share one
    // store; the fake appends through `spine` before its infallible mutation.

    /// Hold one FYI for its recipient: the pending row and its `fyi.held` event
    /// commit together. Opens no turn and touches no transport.
    async fn hold_fyi(&self, fyi: &HeldFyi, spine: &dyn Spine) -> Result<Vec<Event>>;

    /// Atomically claim every pending FYI for `recipient`, oldest first:
    /// pending -> delivered plus one `fyi.delivered` receipt naming `via`. Two
    /// racing claims never both receive the same FYI. Nothing pending returns
    /// no FYIs and no event. The typed-turn hooks' claim.
    async fn claim_fyis(
        &self,
        recipient: &SeatId,
        via: &str,
        at: u64,
        spine: &dyn Spine,
    ) -> Result<(Vec<HeldFyi>, Vec<Event>)>;

    /// [`Self::enqueue_delivery`], with the recipient's pending FYIs claimed by
    /// the same transaction that creates the carrier row: `attach(payload, fyis)`
    /// returns the payload that carries them, and the `fyi.delivered` receipt
    /// names `via`. A message id that is already delivered or already queued
    /// creates no row and claims nothing, so a retry or duplicate can never
    /// swallow an FYI, and no failure can leave one claimed without a carrier.
    async fn enqueue_delivery_carrying_fyis(
        &self,
        job: Job,
        via: &str,
        at: u64,
        attach: AttachFyis,
        spine: &dyn Spine,
    ) -> Result<(DeliveryEnqueue, Vec<Event>)>;

    /// A warm flush's carrier (plan 159): like
    /// [`Self::enqueue_delivery_carrying_fyis`], but it exists only for what it
    /// carries. When the transaction claims no FYI (a hook or another carrier
    /// took them first) it creates no row and returns `None`, so a flush can
    /// never queue a blank message.
    async fn enqueue_fyi_flush(
        &self,
        job: Job,
        via: &str,
        at: u64,
        attach: AttachFyis,
        spine: &dyn Spine,
    ) -> Result<(Option<DeliveryEnqueue>, Vec<Event>)>;

    /// How many FYIs wait for `recipient`.
    async fn pending_fyi_count(&self, recipient: &SeatId) -> Result<u64>;

    /// Only ordinary holds may contribute to a warm wake.
    async fn flushable_fyi_count(&self, recipient: &SeatId) -> Result<u64> {
        self.pending_fyi_count(recipient).await
    }

    /// The FYIs one claim delivered to `recipient` (plan 159): every row
    /// settled at `claimed_at_ms`, oldest first, bodies in full. Read-only, so
    /// a digest's reader can see the whole pile it summarised.
    async fn read_claimed_fyis(
        &self,
        recipient: &SeatId,
        claimed_at_ms: u64,
    ) -> Result<Vec<HeldFyi>>;
}

/// A way to get a message to a seat.
#[async_trait]
pub trait Transport: Send + Sync {
    /// Name, for receipts and diagnostics.
    fn name(&self) -> &str;

    /// Can this transport carry THIS message to THAT seat right now?
    ///
    /// A `false` here is why a message gets queued rather than dropped.
    ///
    /// **The message is a parameter by ruling (R3-AMEND-3), not for symmetry.**
    /// A remote-control command (`/compact`, `/new`) must take the pty path even
    /// for a seat with a perfectly good socket, because Claude renders a
    /// socket-delivered `/compact` as plain TEXT rather than executing it
    /// (s105, first-party). So the right transport depends on the MESSAGE, not
    /// only on the seat — and with the seat alone, that carve-out has to live
    /// somewhere a reader of this trait cannot see it, which is the rule that
    /// rots.
    async fn can_deliver(&self, seat: &SeatDescriptor, msg: &Msg) -> Result<bool>;

    /// Attempt delivery. The outcome is what actually happened, never an
    /// optimistic guess.
    async fn deliver(&self, seat: &SeatDescriptor, msg: &Msg) -> Result<DeliveryOutcome>;
}

/// A process command passed to tmux as discrete arguments, never a shell string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchCommand {
    /// Executable name or path.
    pub executable: String,
    /// Arguments passed to the executable without shell joining.
    pub args: Vec<String>,
}

/// Notice appended to an aborted composer transaction before input is restored.
pub const STAGED_SUBMIT_RECOVERY: &str = "[pij: delivery staged but not submitted; inspect the staged text and press Ctrl-C to clear it]";

/// Columns a composer indents its continuation rows by (Claude: under `❯ `).
const CONTINUATION_INDENT: usize = 2;

/// Exactly what an aborted staged submit of `text` leaves in the composer: the
/// staged text, then [`STAGED_SUBMIT_RECOVERY`] on its own line (plan 184).
#[must_use]
pub fn staged_leftover(text: &str) -> String {
    format!("{text}\n{STAGED_SUBMIT_RECOVERY}")
}

/// Whether recognized composer text `observed` is EXACTLY pij's own
/// [`staged_leftover`] of `text`. See [`is_rendered_leftover`].
#[must_use]
pub fn is_staged_leftover(observed: &str, text: &str) -> bool {
    is_rendered_leftover(observed, &staged_leftover(text))
}

/// Whether recognized composer text `observed` is EXACTLY `leftover` (what an
/// aborted stage left), and nothing a person has touched (plan 184 R1).
///
/// The only freedom is what the composer's own rendering does, and only where
/// the screen proves it:
/// - each row break stands where the leftover has a newline, or a space that a
///   soft wrap consumed. A break counts as a wrap only if the next word could
///   not have fitted on the row: the row, a space and that word must be wider
///   than the widest row SHOWN. That is a lower bound on the composer's width,
///   so the rule rejects a break well short of the widest row, not every typed
///   newline: one typed in the second half of the widest line shortens that
///   row and still passes as a wrap;
/// - continuation rows lose up to [`CONTINUATION_INDENT`] leading spaces;
/// - trailing spaces on a row, and on a line of `leftover`, are ignored,
///   because a capture cannot show them.
///
/// Every other character must match, so a typed or deleted character, a
/// doubled space or a line break that the row width says is not a wrap is a
/// human draft. Rendering this cannot account for reads as a human draft too:
/// the safe direction. What remains unseen is whitespace only: spaces at a line
/// end, and such a late typed newline. The caller's caret check covers the last
/// row, and its post-clear read stops a clear that did not leave the composer
/// blank and fails the delivery by name. No non-whitespace character is
/// deleted (see `docs/how/pij-pane-signals.md`).
#[must_use]
pub fn is_rendered_leftover(observed: &str, leftover: &str) -> bool {
    let mut lines = observed.split('\n');
    let mut rows = vec![lines.next().unwrap_or_default().trim_end().to_string()];
    for row in lines {
        let indent = row.len() - row.trim_start_matches(' ').len();
        rows.push(
            row[indent.min(CONTINUATION_INDENT)..]
                .trim_end()
                .to_string(),
        );
    }
    let widest = rows
        .iter()
        .map(|row| row.chars().count())
        .max()
        .unwrap_or(0);
    let seen = rows.join("\n");
    // Line-end spaces, pij's own included, are invisible to a capture.
    let leftover = leftover
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    let (mut want, mut got) = (leftover.chars(), seen.chars());
    let mut row = 0;
    loop {
        match (want.next(), got.next()) {
            (None, None) => return true,
            (Some('\n'), Some('\n')) => row += 1,
            (Some(' '), Some('\n')) => {
                let next_word = rows[row + 1].chars().take_while(|ch| *ch != ' ').count();
                if rows[row].chars().count() + 1 + next_word <= widest {
                    return false;
                }
                row += 1;
            }
            (Some(want), Some(got)) if want == got && want != '\n' => {}
            _ => return false,
        }
    }
}

/// Opaque ownership of one pane composer staged for explicit commit or abort.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedSubmit {
    /// Pane whose human input is suspended for this transaction.
    pub pane: String,
    /// Adapter-minted ownership token; commit and abort must match it.
    pub token: String,
    /// Whether any composer bytes have been staged under this ownership token.
    pub staged: bool,
    /// The body text actually pasted so far (plan 184), so an abort's leftover
    /// is recorded as what reached the composer, not what was meant to.
    pub pasted: String,
    /// A bracketed paste was opened and not yet closed: an abort must close it
    /// before pasting the recovery notice.
    pub paste_open: bool,
}

/// A key pij may press in a harness's own menu: navigation and confirm, never
/// typed text (see [`TmuxPort::press_key`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuKey {
    /// Move the highlight one row up.
    Up,
    /// Move the highlight one row down.
    Down,
    /// Choose the highlighted row.
    Enter,
}

impl MenuKey {
    /// The key's tmux name, as `send-keys` takes it (not literal text).
    #[must_use]
    pub const fn tmux_name(self) -> &'static str {
        match self {
            Self::Up => "Up",
            Self::Down => "Down",
            Self::Enter => "Enter",
        }
    }
}

/// Every tmux syscall in the workspace.
#[async_trait]
pub trait TmuxPort: Send + Sync {
    /// All panes tmux currently reports.
    async fn list_panes(&self) -> Result<Vec<Pane>>;

    /// End any persistent tmux client this port holds, cleanly, for good
    /// (F238): a daemon shutting down calls it after its workers stop. It
    /// blocks for at most a bounded teardown. Ports without one do nothing.
    fn release_control(&self) {}

    /// The pane's foreground process and working folder, asked of tmux directly.
    ///
    /// `Ok(None)` means the pane is GONE — a distinct fact from a tmux failure,
    /// and the one adoption needs: adopting a dissolved pane must refuse, not
    /// persist a seat against a descriptor nothing is running behind. Deliberately
    /// NOT folded into [`Self::list_panes`]: the list's wire shape is parsed from a
    /// format string whose last field is the user-controlled title, and widening it
    /// would put a new field in front of every historical fixture.
    ///
    /// Deliberately has NO default implementation. A default returning `Ok(None)`
    /// would make every fake answer "no process" and every adoption test pass
    /// without ever observing one — a witness that cannot fail.
    async fn pane_process(&self, pane: &str) -> Result<Option<PaneProcess>>;

    /// Suspend external pane input before observing the composer.
    ///
    /// The returned token owns a bounded transaction. Implementations must
    /// restore human input on commit, abort, every error path, panic, and process
    /// death.
    async fn acquire_submit(&self, pane: &str) -> Result<StagedSubmit>;

    /// Stage `text` without submitting it while external pane input is suspended.
    /// A returned error must release marker and input ownership.
    async fn stage_submit(&self, staged: &mut StagedSubmit, text: &str) -> Result<()>;

    /// Submit the staged composer and restore human input. Once Enter is accepted,
    /// cleanup failure must not turn the delivered transaction into an error.
    async fn commit_submit(&self, staged: &StagedSubmit) -> Result<()>;

    /// Leave staged text unsent, show recovery when needed, and restore input.
    async fn abort_submit(&self, staged: &StagedSubmit) -> Result<()>;

    /// Delete pij's own leftover from an earlier aborted stage, inside
    /// this owned transaction, before anything is staged (plan 184).
    ///
    /// `leftover` is exactly what pij left (see [`staged_leftover`]); `observed`
    /// is the composer text the caller captured under THIS ownership, so no
    /// human input can have arrived since. Refuses and sends nothing unless the
    /// token still owns the pane with input disabled, nothing is staged yet, and
    /// `observed` is exactly `leftover` ([`is_rendered_leftover`]); then deletes
    /// exactly that many characters and lets the pane render before returning.
    /// Never presses Enter. The caller re-reads the composer, then commits or
    /// aborts the transaction.
    async fn clear_staged_leftover(
        &self,
        staged: &StagedSubmit,
        leftover: &str,
        observed: &str,
    ) -> Result<()>;

    /// SUBMIT `text` to a pane as a turn: type it AND send it.
    ///
    /// **R3-AMEND-5**, a SEPARATE verb rather than a flag on [`Self::send_keys`],
    /// ruled deliberately: type-without-sending must stay expressible on its own,
    /// because the composer guard and the human-typing politeness rule both depend
    /// on that distinction being real in the seam. A boolean is a distinction that
    /// can be forgotten at a call site; a verb is not.
    ///
    /// u-pointer found the gap: `send_keys` is literal-only (`tmux send-keys -l`),
    /// so nothing in the tree could submit a turn — and both the pty rung and the
    /// pointer line need a message SENT, not text parked in a composer where the
    /// next keystroke merges with it.
    async fn submit(&self, pane: &str, text: &str) -> Result<()>;

    /// Type `keys` into a pane, literally. Does NOT send: see [`Self::submit`].
    async fn send_keys(&self, pane: &str, keys: &str) -> Result<()>;

    /// Press one menu key in a pane, with nothing typed. Only to answer a
    /// dialog pij itself opened (plan 225b: Claude's "Switch model?" after a
    /// `/model`), or a folder-trust prompt the caller asked pij to answer with
    /// `spawn --trust-folder` (F215). pij never answers a dialog it did not
    /// open and was not asked to (plan 219). The default refuses, so an
    /// adapter that can't do it never pretends to.
    async fn press_key(&self, pane: &str, key: MenuKey) -> Result<()> {
        Err(crate::error::PijError::Adapter {
            adapter: "tmux".to_string(),
            message: format!(
                "press_key {} is not supported for pane {pane}",
                key.tmux_name()
            ),
        })
    }

    /// The last `lines` of a pane's visible output.
    async fn capture(&self, pane: &str, lines: u32) -> Result<String>;

    /// A pane's visible output, only when it can be read WITHOUT launching a
    /// process (over an already-live tmux control client); `Ok(None)` when it
    /// can't. Never starts a client and never forks (plan 219). The default
    /// answers `None`, so an adapter that can't promise this never launches.
    async fn capture_without_launch(&self, _pane: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// A pane's root process, as [`Self::pane_process`] answers, only when it
    /// can be read WITHOUT launching a process (over an already-live tmux
    /// control client): `Ok(None)` when it can't, `Ok(Some(None))` when tmux
    /// has no such pane. Never starts a client and never forks (F175). The
    /// default answers `None`, so an adapter that can't promise this never
    /// launches.
    async fn pane_process_without_launch(
        &self,
        _pane: &str,
    ) -> Result<Option<Option<PaneProcess>>> {
        Ok(None)
    }

    /// Every pane, as [`Self::list_panes`] answers, but only when this can be
    /// read without launching a process (over an already-live tmux control
    /// client); `Ok(None)` when it can't. Never starts a client and never
    /// forks: for a caller on a per-tick, per-seat path (F114). The default
    /// answers `None`.
    async fn list_panes_without_launch(&self) -> Result<Option<Vec<Pane>>> {
        Ok(None)
    }

    /// Attach an output tap for `pane`, writing raw terminal bytes to `sink`.
    /// Return success only after the world reports the pipe live: a lying attach
    /// feeds zero bytes into a policy that reads zero as HUMAN NOT TYPING, so the
    /// gate would authorize forever on a sensor that never sensed. The caller
    /// owns the sink path and its lifecycle. [`TapAttach::Attached`] whenever a
    /// pipe had to be started, including the repair of a vanished one.
    async fn attach_pane_tap(&self, pane: &str, sink: &Path) -> Result<TapAttach>;
    /// Durable sink marker recorded on `pane`, when this project owns its pipe.
    ///
    /// This asks the world rather than process-local memory: after a restart the
    /// in-process tap set is empty precisely when consent withdrawal most needs
    /// to find and retire an orphaned capture.
    async fn pane_tap_sink(&self, pane: &str) -> Result<Option<PathBuf>>;

    /// Drain exactly the raw bytes not returned by an earlier successful drain.
    /// An empty vector means an attached tap emitted nothing; an absent tap is an
    /// error so absence never masquerades as an empty observation.
    async fn drain_pane_tap(&self, pane: &str) -> Result<Vec<u8>>;

    /// Remove the tap sinks this adapter's own tmux server owns whose pane that
    /// server no longer lists. Pane absence decides; a sink written within the
    /// adapter's grace is spared (a brake, never a reason to remove).
    async fn sweep_orphan_taps(&self) -> Result<TapSweep>;

    /// Detach the output taps of `panes` and release their sinks: one result
    /// per pane, in order. A pane already gone is the successful terminal
    /// outcome rather than an error. Process-local ownership or the matching
    /// durable marker authorizes retirement: this is E-033's surviving
    /// ownership evidence after a crash, not a relaxation of it. One pane's
    /// failure never keeps another's tap attached.
    ///
    /// F267 step 3: the set is one call, so an adapter reads the world once
    /// and, on the healthy path, launches once per chunk of panes its tool
    /// can take in one command, not per pane (a stop at ~145 panes spent
    /// 4.7 s detaching them one at a time).
    async fn detach_pane_taps(&self, panes: &[String]) -> Vec<Result<()>>;

    /// [`Self::detach_pane_taps`] for one pane.
    async fn detach_pane_tap(&self, pane: &str) -> Result<()> {
        self.detach_pane_taps(&[pane.to_string()])
            .await
            .pop()
            .unwrap_or_else(|| {
                Err(crate::error::PijError::Adapter {
                    adapter: "tmux".to_string(),
                    message: format!("detaching pane {pane:?}'s tap answered nothing"),
                })
            })
    }

    /// Kill a pane.
    async fn kill(&self, pane: &str) -> Result<()>;

    /// Rename the window holding `pane` (plan 195: `<project>:<role>` on
    /// assign). One tmux launch. Adapters without it say so; callers treat a
    /// failed rename as a note, never a failure.
    async fn rename_window(&self, pane: &str, name: &str) -> Result<()> {
        Err(crate::error::PijError::Adapter {
            adapter: "tmux".to_string(),
            message: format!("rename-window is not supported here (pane {pane}, name {name})"),
        })
    }

    /// Open a new window in `session`, optionally launching one exact command.
    /// `None` preserves the empty-window behaviour used by existing callers.
    async fn new_window(
        &self,
        session: &str,
        name: &str,
        cwd: &str,
        command: Option<&LaunchCommand>,
    ) -> Result<Pane>;

    /// Is a human mid-keystroke in that pane? Injecting over a person's typing
    /// corrupts their input, so this gate is consulted before every send.
    async fn user_typing(&self, pane: &str) -> Result<bool>;
}

/// One harness's quirks: discovery, binding, readiness, catalog.
#[async_trait]
pub trait HarnessPort: Send + Sync {
    /// Which harness this adapter speaks for.
    fn kind(&self) -> Harness;

    /// The harness-native session id visible in `pane`, if any.
    async fn discover_session(&self, pane: &str) -> Result<Option<String>>;

    /// Whether the descriptor is bound to a live session, with evidence.
    async fn bind(&self, descriptor: &SeatDescriptor) -> Result<BindHealth>;

    /// Whether the pane is ready for a turn. `NotYet` carries what WAS observed,
    /// so a never-bind is diagnosable instead of a timeout.
    async fn readiness(&self, pane: &str) -> Result<Readiness>;

    /// Is the harness mid-turn? Owned here rather than by each caller because
    /// the "is it busy" regex drifts per harness release, and one place to fix it
    /// is the entire reason this port exists (BUSY_RE-class drift).
    async fn busy(&self, pane: &str) -> Result<bool>;

    /// Does the pane show POSITIVE evidence of an idle harness at its prompt?
    /// Unlike `!busy`, an empty, blank, truncated, dialog or unrecognised frame
    /// is `false`: the caller acts on idleness, so only a vetted idle frame
    /// counts (plan 157 cold-wake guard).
    async fn idle(&self, pane: &str) -> Result<bool>;

    /// This harness's model catalog.
    async fn models(&self) -> Result<Vec<ModelRow>>;
}

/// The only authority on whether a recorded process is still that process.
///
/// Deliberately narrow: it reports a start time and nothing else. The verdict
/// itself is [`crate::liveness::alive`], which is pure logic over this one fact —
/// so every recycled-pid case is testable without a process table.
#[async_trait]
pub trait LivenessPort: Send + Sync {
    /// The start time of `pid`, or `None` when no such process exists.
    async fn proc_start(&self, pid: u32) -> Result<Option<u64>>;

    /// Convenience for callers that already hold an identity.
    async fn observed(&self, proc: ProcIdentity) -> Result<Option<u64>> {
        self.proc_start(proc.pid).await
    }

    /// PRD 007 req-12: send SIGTERM to `proc` only while its pid still has
    /// the recorded start time, never by name or pattern (AGENTS rule 6).
    /// `Ok(false)` sends nothing: the process is gone, or its pid now belongs
    /// to another. The default sends nothing and says so, so only a port that
    /// can tell a recycled pid apart ever signals.
    ///
    /// # Errors
    /// This port cannot signal; the start could not be read; the signal failed.
    async fn terminate(&self, proc: ProcIdentity) -> Result<bool> {
        Err(crate::error::PijError::Adapter {
            adapter: "liveness".to_string(),
            message: format!("this liveness port cannot signal pid {}", proc.pid),
        })
    }
}

/// Session facts (context size, last call, cache state) read from a seat's
/// harness-native transcript.
///
/// Admitted by prime ruling as the eighth port (R3-AMEND-10, plan 157). The facts
/// come from files the harness writes, and reading them is IO that core can't do.
/// A source is stateful. It keeps one read position per seat, so a warm call reads
/// only what the harness has appended since the last call.
#[async_trait]
pub trait SessionStatusPort: Send + Sync {
    /// Read the session bound to `target`.
    ///
    /// `Err` is reserved for a source failure. An unsupported harness or a missing
    /// transcript is a normal reply.
    async fn status(&self, target: &SessionTarget) -> Result<SessionStatusReply>;
}

#[cfg(test)]
mod tests {
    use super::{STAGED_SUBMIT_RECOVERY, is_staged_leftover, staged_leftover};

    /// The two stuck composers of pij-fleet#86, as `composer_region` returns
    /// them: walrus (180 columns) on one row, marmot (80 columns) wrapped.
    const WALRUS: &str = "/compact\n  [pij: delivery staged but not submitted; inspect the staged text and press Ctrl-C to clear it]";
    const MARMOT: &str = "/compact\n  [pij: delivery staged but not submitted; inspect the staged text and press\n  Ctrl-C to clear it]";

    #[test]
    fn the_live_leftovers_are_recognised_at_both_widths() {
        assert!(is_staged_leftover(WALRUS, "/compact"));
        assert!(is_staged_leftover(MARMOT, "/compact"));
        assert!(is_staged_leftover(&staged_leftover("/compact"), "/compact"));
        assert!(is_staged_leftover(
            "/compact\n  [pij: delivery staged but not submitted; inspect the staged text and press Ctrl-C to clear it]   ",
            "/compact"
        ));
    }

    #[test]
    fn one_keystroke_anywhere_is_a_human_draft() {
        let leftover = staged_leftover("/compact");
        for (at, _) in leftover.char_indices() {
            let mut typed = leftover.clone();
            typed.insert(at, 'x');
            assert!(!is_staged_leftover(&typed, "/compact"), "insert at {at}");
            let mut deleted = leftover.clone();
            deleted.remove(at);
            assert!(!is_staged_leftover(&deleted, "/compact"), "delete at {at}");
        }
        assert!(!is_staged_leftover(&format!("{leftover}x"), "/compact"));
        assert!(!is_staged_leftover(&format!("x{leftover}"), "/compact"));
    }

    #[test]
    fn whitespace_edits_inside_a_row_are_human_too() {
        let doubled = WALRUS.replacen("staged but", "staged  but", 1);
        assert!(!is_staged_leftover(&doubled, "/compact"));
        let broken_word = MARMOT.replacen("Ctrl-C", "Ctrl-\n  C", 1);
        assert!(!is_staged_leftover(&broken_word, "/compact"));
        let joined = format!("/compact {STAGED_SUBMIT_RECOVERY}");
        assert!(
            !is_staged_leftover(&joined, "/compact"),
            "the notice's own line break is not a space"
        );
        let deep_indent = WALRUS.replacen("\n  [", "\n   [", 1);
        assert!(!is_staged_leftover(&deep_indent, "/compact"));
    }

    /// Review S3: a row break the width says is not a wrap is a typed newline.
    #[test]
    fn a_break_where_the_next_word_would_have_fitted_is_human() {
        // In MARMOT "press" ends a full row and "Ctrl-C" could not fit: a wrap.
        assert!(is_staged_leftover(MARMOT, "/compact"));
        // A break after "delivery": that row is far shorter than the next one,
        // so "staged" would have fitted. Only a typed newline puts it there.
        let early = WALRUS.replacen("delivery staged", "delivery\n  staged", 1);
        assert!(!is_staged_leftover(&early, "/compact"));
    }

    /// The documented residual (review recheck of #91): a newline typed late in
    /// the widest row shortens that row, so the width rule, measured against
    /// the rows SHOWN, still takes it for a wrap. Only whitespace can go this
    /// way, and the caller's post-clear read then fails the delivery by name.
    /// Pinned so closing it (a real composer width) is a deliberate change.
    #[test]
    fn a_newline_typed_late_in_the_widest_row_is_the_known_residual() {
        let late = WALRUS.replacen("press Ctrl-C", "press\n  Ctrl-C", 1);
        assert!(is_staged_leftover(&late, "/compact"));
    }

    #[test]
    fn a_leftover_line_ending_in_a_space_still_matches_its_capture() {
        let leftover = super::staged_leftover("first chunk of ");
        let captured = format!("first chunk of\n  {STAGED_SUBMIT_RECOVERY}");
        assert!(super::is_rendered_leftover(&captured, &leftover));
        assert!(!super::is_rendered_leftover(
            &captured.replacen("of", "of x", 1),
            &leftover
        ));
    }

    #[test]
    fn another_texts_leftover_or_a_bare_command_is_not_ours() {
        assert!(!is_staged_leftover(WALRUS, "/new"));
        assert!(!is_staged_leftover("/compact", "/compact"));
        assert!(!is_staged_leftover(STAGED_SUBMIT_RECOVERY, "/compact"));
        assert!(!is_staged_leftover("", "/compact"));
    }
}
