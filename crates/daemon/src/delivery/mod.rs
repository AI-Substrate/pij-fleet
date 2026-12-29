//! Runtime message delivery over the frozen registry, queue, transport, and spine ports.

pub mod role_send;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pij_core::control::{COPILOT_COMMANDS, COPILOT_CONTROL_REFUSAL, ControlOutcome};
use pij_core::delivery::{
    DeliveryDeferralReason, DeliveryRoute, DeliveryRung, MAX_TYPED_FRAME_BYTES, QueueReason,
    ReleasedEvent, control_kind, delivery_kind, route, route_control, select_rung,
};
use pij_core::error::{PijError, Result};
use pij_core::events::EventFilter;
use pij_core::framing::frame_message;
use pij_core::fyi::{HeldFyi, Lead, VIA_MESSAGE_PREFIX, append_block, render_block};
use pij_core::model::{
    DeliveryFailure, DeliveryOrigin, DeliveryOutcome, Event, Harness, Job, JobId, Msg, Outcome,
    Receipt, SeatDescriptor, SeatId, SystemState,
};
use pij_core::ports::{
    AnswerFilter, DeliveryAck, DeliveryEnqueue, ExtensionLease, LivenessPort, Queue, Registry,
    SeatFilter, Transport,
};
use pij_harnesses::{InteractionGate, StagedSubmission};
use serde::{Deserialize, Serialize};
use tokio_stream::StreamExt;

use crate::events::EventBus;
use crate::http::NativePrecedence;
use crate::pointer::{POINTER_PARKED_EVENT_KIND, POINTER_UNPARKED_EVENT_KIND};

/// The receipt a SENDER watches, keyed by the recipient seat. Also the PA
/// watchdog's prime-active brake input (plan 173).
pub(crate) const OUTCOME_EVENT_KIND: &str = "delivery.outcome";
/// The event a RECIPIENT watches for to learn it has been spoken to.
///
/// Distinct from `delivery.outcome`, which is what the SENDER watches to learn
/// what happened to its message. Two audiences, two facts, two kinds: u-extension
/// found that nothing published this at all, so a client could observe that a
/// message had been delivered to it without ever being able to read it.
const PUSHED_EVENT_KIND: &str = "message.pushed";
/// An FYI id already held, from this origin, for another sender or recipient.
pub(crate) const FYI_ID_TAKEN: &str = "E-RS-FYI-ID-TAKEN";
const NATIVE_RECEIVER_UNAVAILABLE: &str = "native-extension-unavailable";
const NATIVE_RECEIVER_RENEWAL_DIVISOR: u64 = 3;
/// D1: the spine kinds of a native receiver lease's two edges.
pub(crate) const NATIVE_RECEIVER_LAPSED: &str = "native.receiver.lapsed";
pub(crate) const NATIVE_RECEIVER_RENEWED: &str = "native.receiver.renewed";
/// R277-1: how long a native (Copilot) claim waits idle before the daemon
/// answers an empty page, under the extension's 65 s request timeout, so an
/// idle receiver gets an answer from the daemon instead of timing out
/// client-side. Only the idle wait is bounded; a claim in flight is never cut.
pub(crate) const NATIVE_IDLE_ANSWER: Duration = Duration::from_secs(55);
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// One claimed inbox row. Native clients acknowledge only after SDK acceptance;
/// other readers acknowledge after decoding. Neither is evidence of model completion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxClaim {
    /// Queue identity used by the explicit acknowledgement step.
    pub job_id: JobId,
    /// Message body claimed for the recipient.
    pub message: Msg,
    /// Queue retry count; initial delivery is attempt zero.
    #[serde(default)]
    pub attempt: u32,
    /// Running on extension claims; failed on terminal recovery peek rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// A parked row's exact terminal recovery outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<DeliveryFailure>,
    /// Echo of the native incarnation validated at handoff; absent on legacy/peek rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_consumer: Option<NativeInboxIdentity>,
}

/// Runtime identity supplied by native extensions and verified external pull readers.
/// Optional wire fields preserve existing machine-grade non-Copilot clients.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeInboxIdentity {
    /// Exact harness-native session registered for the current host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session: Option<String>,
    /// Actual harness host PID, never an extension child or transient CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Observed start stamp of that host process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proc_start: Option<u64>,
}

impl NativeInboxIdentity {
    fn supplied(&self) -> bool {
        self.native_session.is_some() || self.pid.is_some() || self.proc_start.is_some()
    }

    pub(crate) fn matches(&self, seat: &SeatDescriptor) -> bool {
        seat.proc.is_some_and(|identity| {
            self.pid == Some(identity.pid) && self.proc_start == Some(identity.proc_start)
        }) && self.native_session.as_deref().is_some_and(|session| {
            !session.is_empty() && seat.harness_session.as_deref() == Some(session)
        })
    }
}

/// Lease liveness means heartbeats arrive, nothing more. A busy host with no new
/// native events is a legitimate wait (plan 167); only a silent receiver expires.
struct NativeReceiverLease {
    identity: NativeInboxIdentity,
    renewed_at: tokio::time::Instant,
    /// Plan 168: this incarnation's precedence, `None` until it reports.
    precedence: Option<ReportedPrecedence>,
}

/// What one native receiver incarnation reported about its precedence (plan 168).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReportedPrecedence {
    /// An extension that predates plan 168: today's supersede applies.
    Legacy,
    Known(NativePrecedence),
}

impl ReportedPrecedence {
    pub(crate) fn from_report(report: Option<NativePrecedence>) -> Self {
        report.map_or(Self::Legacy, Self::Known)
    }

    /// Monotonic per incarnation: a delayed or out-of-order report never lowers it.
    fn merge(self, report: Self) -> Self {
        match (self, report) {
            (Self::Known(held), Self::Known(newer)) if newer.outranks(held) => report,
            (Self::Known(_), _) => self,
            (Self::Legacy, _) => report,
        }
    }
}

/// The same-process holder as plan 168's registration brake sees it.
pub(crate) enum NativeHolder {
    Lapsed,
    Live(Option<ReportedPrecedence>),
}

/// Native receiver observation lease, not host liveness or message acknowledgement.
#[derive(Debug, Serialize)]
pub struct NativeReceiverHeartbeat {
    state: &'static str,
    lease_ms: u64,
    renew_after_ms: u64,
}

/// A registered external pull seat, never an extension, relay, or pane consumer.
/// The receipt reason for a normal message queued for the drain worker because
/// held FYIs ride along on it (plan 158). It leads with what the sender needs:
/// the message is a normal one and wakes the seat when delivered. It promises
/// no time: a carrier waits behind any running job on its serial key. It used
/// to say `fyi-ride-along`, which read as the message being downgraded (F116,
/// F120).
pub(crate) fn carrying_fyis(count: usize) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!(
        "queued as a normal message (it wakes the seat when delivered); carries {count} held FYI{plural}"
    )
}

/// A human seat (`pij adopt --human`): bound to its pane's shell, never typed
/// into, and read only by `pij inbox` from that pane.
pub(crate) fn human_pull(seat: &SeatDescriptor) -> bool {
    seat.harness == Harness::Human && !seat.relay && seat.pane.is_some() && seat.proc.is_some()
}

/// The receipt reason for a message queued for a human seat.
pub(crate) const HUMAN_PULL_REASON: &str = "human-pull: read with `pij inbox --wait` in its pane";

struct Pull<'a> {
    liveness: &'a dyn LivenessPort,
    answer: Option<&'a AnswerFilter>,
}

/// Only the address and correlation ID survive a CLI read, never the body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LastRead {
    pub sender: pij_core::model::Destination,
    pub msg_id: String,
}

pub(crate) fn paneless_pull(seat: &SeatDescriptor) -> bool {
    matches!(
        seat.harness,
        Harness::Claude | Harness::Copilot | Harness::Codex
    ) && seat.pane.is_none()
        && !seat.relay
        && !seat.native_extension_delivery
        && seat.proc.is_some()
        && seat
            .harness_session
            .as_deref()
            .is_some_and(|session| !session.is_empty())
}

fn native_refusal(reason: impl Into<String>) -> PijError {
    PijError::Adapter {
        adapter: "daemon/native-inbox".to_string(),
        message: reason.into(),
    }
}

/// Claims plus the exact held verdict, so HTTP does not re-observe mutable consent.
#[derive(Debug, Default)]
pub struct NativeInboxPage {
    /// Zero or one durable claims.
    pub claims: Vec<InboxClaim>,
    /// Stable consent reason when the native consumer must retry with backoff.
    pub held_reason: Option<String>,
}

/// Identity-bound typing observation; never a queue claim or delivery permission.
#[derive(Debug, Serialize)]
pub(crate) struct NativeTypingSnapshot {
    native_consumer: NativeInboxIdentity,
    typing_grace_ms: u64,
    observed_at_ms: u64,
    /// Deprecated compatibility field; always false since plan 155.
    /// Remove only after every live native receiver is at or past the plan-155
    /// field-ignoring build; unknown builds block removal.
    semantic_hold: bool,
    #[serde(flatten)]
    observation: NativeTypingObservation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum NativeTypingObservation {
    Observed {
        retry_after_ms: u64,
        source: &'static str,
    },
    Unavailable {
        reason: &'static str,
    },
}

type Clock = dyn Fn() -> Result<u64> + Send + Sync;

struct DeliverySources {
    id_prefix: u64,
    clock: Arc<Clock>,
}

/// Routes messages immediately when possible and durably queues temporary failures.
///
/// A `Queued` receipt is created only after [`Queue::enqueue`] succeeds. Every
/// successful route then publishes a `delivery.outcome` event containing the
/// message id, outcome, and transport name; the event bus is the audit log.
///
/// # Composition recipe
///
/// Construct one `Arc<InteractionGate>` from the composed tmux port before
/// `DeliveryService`, pass the same instance to this service and `DrainWorker`,
/// and feed it from `PaneObserver`. The gate owns staged pane transactions;
/// socket delivery never consults or changes the composer.
pub struct DeliveryService {
    registry: Arc<dyn Registry>,
    queue: Arc<dyn Queue>,
    transport: Arc<dyn Transport>,
    interaction: Arc<InteractionGate>,
    event_bus: Arc<EventBus>,
    id_prefix: u64,
    next_id: AtomicU64,
    clock: Arc<Clock>,
    native_lock: Arc<tokio::sync::Mutex<()>>,
    last_reads: std::sync::Mutex<HashMap<SeatId, LastRead>>,
    native_receivers: tokio::sync::Mutex<HashMap<SeatId, NativeReceiverLease>>,
    /// D1: the seats whose lease lapse has been told (`native.receiver.lapsed`)
    /// and that have not renewed since. Edge state only, so a lapse is told once
    /// however often reconciliation runs. Bounded by the live native Copilot
    /// seats: pruned with the leases on every reconciliation.
    native_lapsed: tokio::sync::Mutex<std::collections::HashSet<SeatId>>,
    /// F268 (B320-02): the seats whose `native.receiver.renewed` the spine
    /// did not record, told again at their next heartbeat. Kept apart from
    /// [`Self::native_lapsed`], so a real expiry meanwhile is still told as
    /// a new lapse. Pruned with it.
    native_renewal_owed: tokio::sync::Mutex<std::collections::HashSet<SeatId>>,
    /// R277-2: [`Self::native_lapsed`] is restored from the spine once per
    /// daemon, before the first heartbeat or reconciliation reads it.
    native_edges_restored: tokio::sync::OnceCell<()>,
    /// R277-1: [`NATIVE_IDLE_ANSWER`], in ms; tests shorten it.
    native_idle_answer_ms: AtomicU64,
    /// F274: how long after this daemon starts a lapse of a seat not yet
    /// heard from waits before it is decided, in ms (0: one lease); tests
    /// shorten it.
    native_boot_wait_ms: AtomicU64,
    native_started_at: tokio::time::Instant,
    native_deadline_checked_at: tokio::sync::Mutex<tokio::time::Instant>,
    native_receiver_changed: tokio::sync::Notify,
    extension_claim_lease_secs: u64,
    recovery_authority_shared: bool,
    admissions: tokio::sync::Mutex<tokio::task::JoinSet<()>>,
    /// What a delivered turn reads from the store: a PA's waiting-FYIs line
    /// and the fleet held state notices are re-checked against (F169, F170).
    notes: Option<Arc<dyn crate::fyi_notes::DeliveryNotes>>,
}

/// The hold a claim made during a turn gets when the seat's mid-turn steering
/// is off (plan 214, C31): the receiver keeps the old post-ack barrier.
pub const TURN_WAIT_HOLD: &str = "turn-wait: mid-turn steering is off for this seat (pij steer on)";

/// The event `pij steer` writes for a real change; it wakes a during-turn wait.
pub const STEERING_CHANGED_KIND: &str = "steer.changed";

/// A native claim's wait is event-driven (F258; plan 214 for a during-turn
/// wait): an enqueue, an ack or a switch change for the seat wakes it, and
/// work that becomes claimable on a timer (a delayed retry, a lapsed claim)
/// wakes it at that instant ([`Queue::next_claimable_in`]). This backstop
/// covers the rest: a release behind the seat's serial key by another kind's
/// claim, or a replaced incarnation, refused at its next pass. At most one
/// wake per this per waiting seat.
pub const CLAIM_WAIT_BACKSTOP: Duration = Duration::from_secs(15);

/// Reads the seat's mid-turn steering at a during-turn claim's hand-off.
pub type SteeringGate =
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<bool>> + Send>> + Send + Sync;

impl DeliveryService {
    /// Build a delivery service with an operating-system-random message-id prefix.
    ///
    /// # Errors
    /// [`PijError::Adapter`] when the operating system cannot provide randomness.
    pub fn new(
        registry: Arc<dyn Registry>,
        queue: Arc<dyn Queue>,
        transport: Arc<dyn Transport>,
        interaction: Arc<InteractionGate>,
        event_bus: Arc<EventBus>,
    ) -> Result<Self> {
        let mut prefix = [0_u8; 8];
        getrandom::fill(&mut prefix).map_err(|error| PijError::Adapter {
            adapter: "daemon/delivery".to_string(),
            message: format!("could not create a message id: {error}"),
        })?;
        Ok(Self::with_sources(
            registry,
            queue,
            transport,
            interaction,
            event_bus,
            DeliverySources {
                id_prefix: u64::from_be_bytes(prefix),
                clock: Arc::new(system_time_ms),
            },
        ))
    }

    pub(crate) fn with_recovery_backends(
        mut self,
        queue: pij_core::config::AdapterChoice,
        spine: pij_core::config::AdapterChoice,
    ) -> Self {
        self.recovery_authority_shared = !queue.is_real() || spine.is_real();
        self
    }

    /// Read the PA line and the fleet now from `notes` (F169, F170).
    #[must_use]
    pub fn with_notes(mut self, notes: Arc<dyn crate::fyi_notes::DeliveryNotes>) -> Self {
        self.notes = Some(notes);
        self
    }

    /// Each seat's state and size now, when notes are wired and readable.
    pub(crate) async fn fleet_now(&self) -> Option<HashMap<SeatId, pij_core::fyi_watch::SeatNow>> {
        match &self.notes {
            Some(notes) => notes.fleet_now().await,
            None => None,
        }
    }

    /// The notes, for the pane worker's hand-over (F169).
    pub(crate) fn notes(&self) -> Option<Arc<dyn crate::fyi_notes::DeliveryNotes>> {
        self.notes.clone()
    }

    /// `msg` as handed to `recipient` now: a PA's turn ends with its fleet's
    /// waiting FYIs, as of this moment (F169; review of #214, F002).
    async fn noted(&self, recipient: &SeatDescriptor, msg: Msg, at: u64) -> Msg {
        crate::fyi_notes::noted(self.notes.as_deref(), recipient, msg, at).await
    }

    fn with_sources(
        registry: Arc<dyn Registry>,
        queue: Arc<dyn Queue>,
        transport: Arc<dyn Transport>,
        interaction: Arc<InteractionGate>,
        event_bus: Arc<EventBus>,
        sources: DeliverySources,
    ) -> Self {
        Self {
            registry,
            queue,
            transport,
            interaction,
            event_bus,
            id_prefix: sources.id_prefix,
            next_id: AtomicU64::new(0),
            clock: sources.clock,
            native_lock: Arc::new(tokio::sync::Mutex::new(())),
            last_reads: std::sync::Mutex::new(HashMap::new()),
            native_receivers: tokio::sync::Mutex::new(HashMap::new()),
            native_lapsed: tokio::sync::Mutex::new(std::collections::HashSet::new()),
            native_renewal_owed: tokio::sync::Mutex::new(std::collections::HashSet::new()),
            native_edges_restored: tokio::sync::OnceCell::new(),
            native_idle_answer_ms: AtomicU64::new(NATIVE_IDLE_ANSWER.as_millis() as u64),
            native_started_at: tokio::time::Instant::now(),
            native_deadline_checked_at: tokio::sync::Mutex::new(tokio::time::Instant::now()),
            native_receiver_changed: tokio::sync::Notify::new(),
            extension_claim_lease_secs: std::env::var("PIJ_RS_EXT_CLAIM_LEASE_SECS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value > 0 && *value <= i64::MAX as u64)
                .unwrap_or(60),
            native_boot_wait_ms: AtomicU64::new(0),
            recovery_authority_shared: true,
            admissions: tokio::sync::Mutex::new(tokio::task::JoinSet::new()),
            notes: None,
        }
    }

    pub(crate) fn native_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(&self.native_lock)
    }

    /// Shorten [`NATIVE_IDLE_ANSWER`] for a test of the idle answer.
    #[cfg(test)]
    pub(crate) fn set_native_idle_answer(&self, bound: Duration) {
        self.native_idle_answer_ms
            .store(bound.as_millis() as u64, Ordering::Relaxed);
    }

    /// Shorten the boot wait of [`Self::unheard_since_boot`] for a test.
    #[cfg(test)]
    pub(crate) fn set_native_boot_wait(&self, wait: Duration) {
        self.native_boot_wait_ms
            .store(wait.as_millis() as u64, Ordering::Relaxed);
    }

    /// Registration/claim attests the tuple, not liveness. Only the first
    /// attestation of an incarnation starts a lease; repeats cannot move an
    /// existing expiry, even after parking removed all live queue rows.
    pub async fn attest_native_receiver(
        &self,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
    ) -> Result<()> {
        self.update_native_receiver(seat, identity, false, None)
            .await
            .map(|_| ())
    }

    /// Every heartbeat from the registered incarnation renews the whole lease.
    ///
    /// `observed_at`/`observed_seq` stay on the wire so older extensions still
    /// parse, and are validated as safe integers, but they are diagnostics only and
    /// never decide liveness. Plan 167 removed the frozen-progress check that used
    /// them: it was a POLICY, not a brake — removing it changes the outcome for a
    /// quiet busy turn from park-and-refuse to wait, rather than doing more of the
    /// same. A dead extension still stops heartbeating, so its lease still expires.
    pub async fn heartbeat_native_receiver(
        &self,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
        observed_at: u64,
        observed_seq: u64,
        precedence: Option<NativePrecedence>,
    ) -> Result<NativeReceiverHeartbeat> {
        if observed_at > MAX_SAFE_INTEGER || observed_seq > MAX_SAFE_INTEGER {
            return Err(native_refusal(
                "receiver progress must use nonnegative safe integers",
            ));
        }
        self.update_native_receiver(
            seat,
            identity,
            true,
            Some(ReportedPrecedence::from_report(precedence)),
        )
        .await
    }

    async fn update_native_receiver(
        &self,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
        renew: bool,
        report: Option<ReportedPrecedence>,
    ) -> Result<NativeReceiverHeartbeat> {
        let _guard = self.native_lock.lock().await;
        if renew {
            self.restore_receiver_edges().await;
        }
        self.inbox_recipient(seat, identity)
            .await?
            .filter(|seat| seat.harness == Harness::Copilot && seat.native_extension_delivery)
            .ok_or_else(|| {
                native_refusal("native receiver heartbeat requires current native registration")
            })?;
        let now = tokio::time::Instant::now();
        let lease = Duration::from_secs(self.extension_claim_lease_secs);
        let mut receivers = self.native_receivers.lock().await;
        let receiver = Self::receiver_entry(&mut receivers, seat, identity, now);
        if renew {
            receiver.renewed_at = now;
        }
        if let Some(report) = report {
            receiver.precedence = Some(
                receiver
                    .precedence
                    .map_or(report, |held| held.merge(report)),
            );
        }
        let lease_ms = lease
            .saturating_sub(now.duration_since(receiver.renewed_at))
            .as_millis() as u64;
        drop(receivers);
        self.native_receiver_changed.notify_one();
        // D1: the heartbeat that ends a told lapse says so, once. F260: it
        // first returns the bodies held for this seat to the queue; if that
        // fails, the lapse stays told and the next heartbeat tries again.
        if renew && self.native_lapsed.lock().await.contains(seat) {
            match self.recover_held(seat).await {
                Ok(()) => {
                    self.native_lapsed.lock().await.remove(seat);
                    self.native_renewal_owed.lock().await.insert(seat.clone());
                }
                Err(error) => {
                    eprintln!("pij-rs could not return held messages to {seat}: {error}");
                }
            }
        }
        // F268: a `renewed` the spine did not record is told again by the
        // next heartbeat: a stale `lapsed` left latest would read as a lost
        // extension (F261). Owed apart from the lapse (B320-02), so an expiry
        // before that heartbeat is told as a lapse of its own.
        if renew && self.native_renewal_owed.lock().await.contains(seat) {
            let at = (self.clock)().ok();
            if self
                .tell_receiver_edge(NATIVE_RECEIVER_RENEWED, seat, at)
                .await
            {
                self.native_renewal_owed.lock().await.remove(seat);
            }
        }
        Ok(NativeReceiverHeartbeat {
            state: "live",
            lease_ms,
            renew_after_ms: (lease.as_millis() as u64 / NATIVE_RECEIVER_RENEWAL_DIVISOR)
                .min(lease_ms.saturating_sub(1)),
        })
    }

    /// R277-2: D1's edge state outlives a restart. Once per daemon, before the
    /// first heartbeat or reconciliation reads it, each live native Copilot
    /// seat whose last lease edge on the spine is `native.receiver.lapsed` is
    /// marked lapsed again: it is not told lapsed a second time, and the
    /// heartbeat that renews it tells `native.receiver.renewed`. One roster
    /// read and one indexed spine read per live native Copilot seat, once. A
    /// failed read restores nothing for that seat, which can only tell more.
    async fn restore_receiver_edges(&self) {
        self.native_edges_restored
            .get_or_init(|| async {
                let seats = match self
                    .registry
                    .list(SeatFilter {
                        harness: Some(Harness::Copilot),
                        live_only: true,
                        ..SeatFilter::default()
                    })
                    .await
                {
                    Ok(seats) => seats,
                    Err(error) => {
                        eprintln!("pij-rs could not restore native receiver edges: {error}");
                        return;
                    }
                };
                let spine = self.event_bus.raw_spine();
                let mut lapsed = Vec::new();
                for seat in seats
                    .iter()
                    .filter(|seat| seat.native_extension_delivery && seat.tombstoned_at.is_none())
                {
                    match spine
                        .latest_matching(
                            &seat.id,
                            &[NATIVE_RECEIVER_LAPSED, NATIVE_RECEIVER_RENEWED],
                        )
                        .await
                    {
                        Ok(Some(event)) if event.kind == NATIVE_RECEIVER_LAPSED => {
                            lapsed.push(seat.id.clone());
                        }
                        Ok(_) => {}
                        Err(error) => eprintln!(
                            "pij-rs could not restore the receiver edge of {}: {error}",
                            seat.id
                        ),
                    }
                }
                self.native_lapsed.lock().await.extend(lapsed);
            })
            .await;
    }

    /// D1: one spine event (`kind`, `{seat, renewed_at}`, epoch ms or `null`)
    /// and one daemon.log line per lease edge. Never fails its caller: the
    /// heartbeat or reconciliation it rides on goes on whatever the audit write
    /// does. Returns whether the spine recorded it: a lapse counts as told
    /// either way, and a renewal is told again by the next heartbeat (F268).
    async fn tell_receiver_edge(&self, kind: &str, seat: &SeatId, renewed_at: Option<u64>) -> bool {
        let when = renewed_at.map_or_else(
            || "not renewed since the daemon started".to_string(),
            |at| format!("renewed_at {at}"),
        );
        eprintln!("pij-rs {kind} {seat}: {when}");
        let at = match (self.clock)() {
            Ok(at) => at,
            Err(error) => {
                eprintln!("pij-rs could not stamp {kind} for {seat}: {error}");
                return false;
            }
        };
        let payload = serde_json::json!({ "seat": seat, "renewed_at": renewed_at }).to_string();
        match self
            .event_bus
            .publish(Event {
                seq: None,
                v: 1,
                at,
                kind: kind.to_string(),
                seat: Some(seat.clone()),
                payload,
            })
            .await
        {
            Ok(_) => true,
            Err(error) => {
                eprintln!("pij-rs could not record {kind} for {seat}: {error}");
                false
            }
        }
    }

    /// When `seat`'s own incarnation last renewed, in epoch ms; `None` when it
    /// has not since this daemon started (or only another incarnation did).
    async fn last_renewal_ms(&self, seat: &SeatDescriptor) -> Option<u64> {
        let now = (self.clock)().ok()?;
        let receivers = self.native_receivers.lock().await;
        receivers
            .get(&seat.id)
            .filter(|receiver| receiver.identity.matches(seat))
            .map(|receiver| {
                now.saturating_sub(
                    u64::try_from(receiver.renewed_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                )
            })
    }

    /// This incarnation's lease, started afresh when the incarnation changed.
    fn receiver_entry<'a>(
        receivers: &'a mut HashMap<SeatId, NativeReceiverLease>,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
        now: tokio::time::Instant,
    ) -> &'a mut NativeReceiverLease {
        let receiver = receivers
            .entry(seat.clone())
            .or_insert_with(|| NativeReceiverLease {
                identity: identity.clone(),
                renewed_at: now,
                precedence: None,
            });
        if receiver.identity != *identity {
            *receiver = NativeReceiverLease {
                identity: identity.clone(),
                renewed_at: now,
                precedence: None,
            };
        }
        receiver
    }

    /// Plan 168: a committed native registration owns its lease and precedence
    /// atomically with the commit, so a live holder never looks lapsed while a
    /// separate attestation is in flight. The caller holds [`Self::native_lock`].
    /// `takeover` starts the lease afresh; a repeat registration of the current
    /// holder never moves an existing expiry (only heartbeats renew).
    pub(crate) async fn attest_registered_native_receiver(
        &self,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
        report: ReportedPrecedence,
        takeover: bool,
    ) {
        let now = tokio::time::Instant::now();
        let mut receivers = self.native_receivers.lock().await;
        let receiver = Self::receiver_entry(&mut receivers, seat, identity, now);
        if takeover {
            receiver.renewed_at = now;
        }
        receiver.precedence = Some(
            receiver
                .precedence
                .map_or(report, |held| held.merge(report)),
        );
        drop(receivers);
        self.native_receiver_changed.notify_one();
    }

    /// The holder's lease state and reported precedence, read under the caller's
    /// [`Self::native_lock`] so it cannot interleave with a heartbeat or commit.
    pub(crate) async fn native_holder(&self, seat: &SeatDescriptor) -> NativeHolder {
        if !self.native_receiver_live(seat).await {
            return NativeHolder::Lapsed;
        }
        let receivers = self.native_receivers.lock().await;
        NativeHolder::Live(
            receivers
                .get(&seat.id)
                .filter(|receiver| receiver.identity.matches(seat))
                .and_then(|receiver| receiver.precedence),
        )
    }

    async fn native_receiver_live(&self, seat: &SeatDescriptor) -> bool {
        let receivers = self.native_receivers.lock().await;
        self.receiver_live(&receivers, seat)
    }

    /// F260: would a body to `seat` be held now, its native receiver lapsed?
    pub(crate) async fn native_receiver_lapsed(&self, seat: &SeatDescriptor) -> bool {
        seat.harness == Harness::Copilot
            && seat.native_extension_delivery
            && seat.tombstoned_at.is_none()
            && !self.native_receiver_live(seat).await
    }

    /// Whether `seat`'s receiver lease is live: its own incarnation renewed it
    /// within the lease, or, with no lease yet, the daemon started within one.
    fn receiver_live(
        &self,
        receivers: &HashMap<SeatId, NativeReceiverLease>,
        seat: &SeatDescriptor,
    ) -> bool {
        let renewed_at = match receivers.get(&seat.id) {
            Some(receiver) if receiver.identity.matches(seat) => receiver.renewed_at,
            Some(_) => return false,
            // A restarted daemon gives persisted registrations one lease to reconnect.
            // This deadline is fixed at boot, never extended by a sender or host report.
            None => self.native_started_at,
        };
        renewed_at.elapsed() < Duration::from_secs(self.extension_claim_lease_secs)
    }

    /// The live native Copilot seats among `seats` whose receiver lease has
    /// lapsed, so sends to them are refused (F124), each with how long since
    /// its own incarnation last renewed (`None`: not since this daemon
    /// started, or only another incarnation did). One in-memory read for the
    /// PA digest: no launch, no store read.
    pub(crate) async fn lapsed_native_receivers(
        &self,
        seats: &[SeatDescriptor],
    ) -> Vec<(SeatId, Option<Duration>)> {
        let receivers = self.native_receivers.lock().await;
        seats
            .iter()
            .filter(|seat| {
                seat.harness == Harness::Copilot
                    && seat.native_extension_delivery
                    && seat.tombstoned_at.is_none()
                    && !self.receiver_live(&receivers, seat)
            })
            .map(|seat| {
                let renewed = receivers
                    .get(&seat.id)
                    .filter(|receiver| receiver.identity.matches(seat))
                    .map(|receiver| receiver.renewed_at.elapsed());
                (seat.id.clone(), renewed)
            })
            .collect()
    }

    /// Name an expired receiver lease independently of host activity. Kept after
    /// parking so operators can diagnose why sends refuse and manual recovery opened.
    pub(crate) async fn native_receiver_reason(
        &self,
        seat: &SeatId,
    ) -> Result<Option<&'static str>> {
        let _guard = self.native_lock.lock().await;
        let Some(recipient) = self.registry.get(seat).await? else {
            return Ok(None);
        };
        if recipient.harness != Harness::Copilot || !recipient.native_extension_delivery {
            return Ok(None);
        }
        Ok((!self.native_receiver_live(&recipient).await).then_some(NATIVE_RECEIVER_UNAVAILABLE))
    }

    /// F268 (B320-01): whether `seat`'s receiver renewed its lease with this
    /// daemon, as the incarnation the registry records, within the lease:
    /// the extension is back, whatever the spine says. The boot grace is not
    /// a renewal: a seat not heard from since this daemon started is not live
    /// here, so a lapse an earlier daemon told is still decided at boot.
    pub(crate) async fn native_receiver_renewed(&self, seat: &SeatId) -> Result<bool> {
        let _guard = self.native_lock.lock().await;
        let Some(recipient) = self.registry.get(seat).await? else {
            return Ok(false);
        };
        let lease = Duration::from_secs(self.extension_claim_lease_secs);
        Ok(self
            .native_receivers
            .lock()
            .await
            .get(seat)
            .is_some_and(|receiver| {
                receiver.identity.matches(&recipient) && receiver.renewed_at.elapsed() < lease
            }))
    }

    /// F274 (a): until when a lapse of `seat` waits after this daemon's boot,
    /// `None` once the wait is over or the seat has been heard from. A seat
    /// not heard from since the boot has no lease here yet, so whether its
    /// receiver is back cannot be known before one lease has passed: its
    /// first heartbeat comes within that, or it is dead.
    pub(crate) async fn unheard_since_boot(&self, seat: &SeatId) -> Option<tokio::time::Instant> {
        let wait = match self.native_boot_wait_ms.load(Ordering::Relaxed) {
            0 => Duration::from_secs(self.extension_claim_lease_secs),
            ms => Duration::from_millis(ms),
        };
        let until = self.native_started_at + wait;
        if until <= tokio::time::Instant::now() {
            return None;
        }
        (!self.native_receivers.lock().await.contains_key(seat)).then_some(until)
    }

    /// Wake at the earliest unchecked receiver lease, including the boot grace.
    /// Register notification before reading deadlines so renewal cannot be lost.
    pub(crate) async fn wait_native_receiver_deadline(&self) {
        loop {
            let changed = self.native_receiver_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let checked = *self.native_deadline_checked_at.lock().await;
            let lease = Duration::from_secs(self.extension_claim_lease_secs);
            let bootstrap = self
                .native_started_at
                .checked_add(lease)
                .filter(|at| *at > checked);
            let deadline = {
                let receivers = self.native_receivers.lock().await;
                receivers
                    .values()
                    .filter_map(|receiver| receiver.renewed_at.checked_add(lease))
                    .filter(|at| *at > checked)
                    .chain(bootstrap)
                    .min()
            };
            match deadline {
                Some(deadline) => tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => return,
                    _ = &mut changed => {}
                },
                None => changed.await,
            }
        }
    }

    /// Reconcile native receiver leases on their deadline or ordinary delivery tick.
    /// Working hosts and held/deferred bodies do not conceal an absent receiver.
    pub(crate) async fn reconcile_native_receivers(&self) -> Result<usize> {
        let mut guard = self.native_lock.clone().lock_owned().await;
        self.restore_receiver_edges().await;
        // A failed attempt retries at the ordinary cadence instead of spinning
        // on the same elapsed deadline. New renewals install new deadlines.
        *self.native_deadline_checked_at.lock().await = tokio::time::Instant::now();
        // Both uses read only live Copilot seats (F185: not the whole roster).
        let seats = self
            .registry
            .list(SeatFilter {
                harness: Some(Harness::Copilot),
                live_only: true,
                ..SeatFilter::default()
            })
            .await?;
        let native = |seat: &SeatDescriptor| {
            seat.harness == Harness::Copilot
                && seat.native_extension_delivery
                && seat.tombstoned_at.is_none()
        };
        self.native_receivers
            .lock()
            .await
            .retain(|id, _| seats.iter().any(|seat| &seat.id == id && native(seat)));
        self.native_lapsed
            .lock()
            .await
            .retain(|id| seats.iter().any(|seat| &seat.id == id && native(seat)));
        self.native_renewal_owed
            .lock()
            .await
            .retain(|id| seats.iter().any(|seat| &seat.id == id && native(seat)));
        let mut parked = 0;
        for seat in seats.iter().filter(|seat| native(seat)) {
            if !self.native_receiver_live(seat).await {
                // D1: the live-to-lapsed edge is told once, on the reconciliation
                // that first finds it; later ones (each tick) say nothing more.
                if self.native_lapsed.lock().await.insert(seat.id.clone()) {
                    let renewed_at = self.last_renewal_ms(seat).await;
                    self.tell_receiver_edge(NATIVE_RECEIVER_LAPSED, &seat.id, renewed_at)
                        .await;
                }
                let (held, next_guard) = self.park_native_receiver(&seat.id, guard).await?;
                parked += held.len();
                guard = next_guard;
            }
        }
        Ok(parked)
    }

    /// Park every queued body of `seat` from its head (F124's brake: never
    /// deliver into a lapsed receiver). Returns each parked message's id with
    /// the instant its hold ends (F260), in Unix milliseconds.
    async fn park_native_receiver(
        &self,
        seat: &SeatId,
        mut guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<(Vec<(String, u64)>, tokio::sync::OwnedMutexGuard<()>)> {
        let kinds = [delivery_kind(seat)];
        let mut parked_ids = Vec::new();
        while let Some((job_id, job)) = self.queue.peek(&kinds).await? {
            pij_core::delivery::require_recovery_authority(self.recovery_authority_shared)?;
            let queue = self.queue.clone();
            let spine = self.event_bus.raw_spine();
            let seat = seat.clone();
            let at = (self.clock)()?;
            let attempt = job.attempt;
            let (held_until, next_guard) = self
                .event_bus
                .publish_committed_batch(async move {
                    let evidence = pij_core::ports::ParkingEvidence {
                        outcome: DeliveryFailure::NativeReceiverUnavailable,
                        reason: NATIVE_RECEIVER_UNAVAILABLE,
                        at,
                    };
                    let (parked, events) = queue
                        .park_delivery(job_id, &seat, attempt, &evidence, spine.as_ref())
                        .await?;
                    let held_until = parked.map(|_| {
                        events
                            .iter()
                            .filter(|event| event.kind == "delivery.parked")
                            .find_map(|event| {
                                serde_json::from_str::<serde_json::Value>(&event.payload)
                                    .ok()?["heldUntil"]
                                    .as_u64()
                            })
                            .unwrap_or(at)
                    });
                    Ok((events, (held_until, guard)))
                })
                .await?;
            guard = next_guard;
            // A manual CLI read owns its ordinary claim lease, not the native
            // receiver lease. Leave that running head and its successors alone.
            let Some(held_until) = held_until else {
                break;
            };
            parked_ids.push((job.dedupe_key, held_until));
        }
        Ok((parked_ids, guard))
    }

    /// F260: a body for a native receiver whose lease lapsed is held, not
    /// lost. It is queued and parked at once (so F124's brake still holds:
    /// nothing is delivered into the lapsed receiver), and its receipt says
    /// `held` and until when. The lease's renewal returns it to the queue
    /// ([`Self::recover_held`]); the park notice sweep tells the sender if the
    /// hold expires first. A recipient whose holds are full is refused, as
    /// every such send was before F260.
    async fn hold_for_lapsed_receiver(
        &self,
        msg: &Msg,
        recipient: &SeatDescriptor,
        at: u64,
        guard: tokio::sync::OwnedMutexGuard<()>,
    ) -> Result<Receipt> {
        let to = &recipient.id;
        let receipt = |outcome| Receipt {
            msg_id: msg.msg_id.clone(),
            outcome,
            at,
            cold_check: None,
            warning: None,
        };
        let held = self.queue.held_native_count(to).await?;
        if held >= pij_core::delivery::NATIVE_HOLD_LIMIT {
            let receipt = receipt(DeliveryOutcome::Refused {
                reason: format!(
                    "{NATIVE_RECEIVER_UNAVAILABLE}: native receiver for {to} has not renewed its \
                     lease, and it already holds {held} messages for when it does"
                ),
            });
            publish_delivery_outcome(&self.event_bus, to, &receipt, "extension-stream").await?;
            return Ok(receipt);
        }
        // The renewal that recovers this body is the one that ends a told
        // lapse: a send can find the lease lapsed before reconciliation does.
        if self.native_lapsed.lock().await.insert(to.clone()) {
            let renewed_at = self.last_renewal_ms(recipient).await;
            self.tell_receiver_edge(NATIVE_RECEIVER_LAPSED, to, renewed_at)
                .await;
        }
        if let DeliveryEnqueue::AlreadyDelivered(origin) =
            self.enqueue_carrier(msg, recipient, false).await?.0
        {
            return Ok(receipt(DeliveryOutcome::Delivered { origin }));
        }
        let (parked, _guard) = self.park_native_receiver(to, guard).await?;
        // Not parked: a manual CLI read holds the head, so this body waits
        // queued behind it and is parked (held) by the next reconciliation.
        let held_until = parked.iter().find(|(id, _)| *id == msg.msg_id).map_or_else(
            || at.saturating_add(pij_core::delivery::NATIVE_HOLD_SECS.saturating_mul(1_000)),
            |(_, until)| *until,
        );
        let receipt = receipt(DeliveryOutcome::Held {
            reason: pij_core::delivery::native_hold_reason(to.as_str(), held_until),
        });
        // The refused transport is the native extension's, never the daemon's
        // own message transport (F124: a Copilot refusal named `claude-uds`).
        publish_delivery_outcome(&self.event_bus, to, &receipt, "extension-stream").await?;
        Ok(receipt)
    }

    /// F260: the renewal that ends a told lapse returns every body held for
    /// `seat` to the queue, under the native lock, so its receiver claims them
    /// through the ordinary path. Each gets a `queued` outcome on the
    /// recipient's seat, which also wakes a waiting claim.
    async fn recover_held(&self, seat: &SeatId) -> Result<()> {
        let recovered = self.queue.recover_held_native_deliveries(seat).await?;
        let at = (self.clock)()?;
        for (_, job) in recovered {
            let receipt = Receipt {
                msg_id: job.dedupe_key,
                outcome: DeliveryOutcome::Queued {
                    reason: Some("native-receiver-renewed".into()),
                    next_retry_at: None,
                    draft_sha: None,
                },
                at,
                cold_check: None,
                warning: None,
            };
            publish_delivery_outcome(&self.event_bus, seat, &receipt, "extension-stream").await?;
        }
        Ok(())
    }

    /// F260: end one held body's hold now, so it is never recovered, and
    /// decide its sender's expiry notice (see [`Queue::expire_native_hold`]).
    ///
    /// # Errors
    /// Queue failures.
    pub(crate) async fn expire_native_hold(
        &self,
        job: JobId,
        recipient: &SeatId,
    ) -> Result<pij_core::delivery::HoldExpiry> {
        let _guard = self.native_lock.lock().await;
        self.queue.expire_native_hold(job, recipient).await
    }

    fn queued_outcome(reason: Option<&str>, not_before_ms: u64) -> DeliveryOutcome {
        Self::queued_outcome_with_draft(reason, not_before_ms, None)
    }

    fn queued_outcome_with_draft(
        reason: Option<&str>,
        not_before_ms: u64,
        draft_sha: Option<String>,
    ) -> DeliveryOutcome {
        DeliveryOutcome::Queued {
            reason: reason.map(str::to_string),
            next_retry_at: Some(not_before_ms),
            draft_sha,
        }
    }

    /// Send one message and report what actually happened.
    ///
    /// # Errors
    /// Missing, self-addressed, or tombstoned seats; adapter failures; queue
    /// persistence failures; and audit-event publication failures.
    pub async fn send(
        self: &Arc<Self>,
        from: SeatId,
        to: SeatId,
        body: impl Into<String>,
    ) -> Result<Receipt> {
        self.accept(Msg {
            from,
            to,
            body: body.into(),
            msg_id: self.next_message_id(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        })
        .await
    }

    /// Deliver a message whose id the CALLER chose.
    ///
    /// The wire lets a client supply `msg_id` because it is the queue's dedupe
    /// key and the correlation handle a reply carries back as `in_reply_to` — a
    /// caller that cannot name its own message cannot join the answer to it.
    /// [`Self::send`] is this with a generated id.
    ///
    /// # Errors
    /// Missing, self-addressed, or tombstoned seats; adapter failures; queue
    /// persistence failures; and audit-event publication failures.
    pub async fn accept(self: &Arc<Self>, msg: Msg) -> Result<Receipt> {
        self.own_admission(msg, Arrival::Local).await
    }

    /// Admit an authenticated control request. The HTTP boundary owns caller
    /// authorization; this entry permits a self-target without relaxing body routing.
    pub(crate) async fn accept_control(self: &Arc<Self>, msg: Msg) -> Result<Receipt> {
        self.own_admission(msg, Arrival::Control).await
    }

    async fn arrive_control(&self, msg: Msg) -> Result<Receipt> {
        // Serialize request-id replay with terminal control ACKs and keep the
        // admission event ahead of an extension's immediate execution outcome.
        let _delivery_order = self.event_bus.socket_delivery_order.lock().await;
        // F270 (B322-02): a refusal replays only to its own sender. Two seats
        // that may both control the target (itself, its parent) each own their
        // id. A refusal recorded before F270 names no sender, so it replays to
        // any (a brake, as the ledger's '' rows are).
        let recorded = match self
            .event_bus
            .latest_matching_message(
                &msg.to,
                CONTROL_REFUSED_KIND,
                &control_refusal_key(&msg.from, &msg.msg_id),
            )
            .await?
        {
            Some(event) => Some(event),
            None => {
                self.event_bus
                    .latest_matching_message(&msg.to, OUTCOME_EVENT_KIND, &msg.msg_id)
                    .await?
            }
        };
        if let Some(event) = recorded {
            #[derive(Deserialize)]
            struct RecordedOutcome {
                outcome: DeliveryOutcome,
                control_outcome: Option<ControlOutcome>,
                from: Option<SeatId>,
            }
            let recorded: RecordedOutcome =
                serde_json::from_str(&event.payload).map_err(|error| PijError::Adapter {
                    adapter: "daemon/delivery".into(),
                    message: format!("invalid control receipt: {error}"),
                })?;
            let own = recorded.from.as_ref().is_none_or(|from| from == &msg.from);
            if own
                && matches!(
                    recorded.control_outcome,
                    Some(ControlOutcome::Refused { .. })
                )
            {
                return Ok(Receipt {
                    msg_id: msg.msg_id,
                    outcome: recorded.outcome,
                    at: event.at,
                    cold_check: None,
                    warning: None,
                });
            }
        }
        self.arrive(msg, Arrival::Control).await
    }

    /// Accept a message FORWARDED from another machine.
    ///
    /// Same admission as [`Self::accept`] — the recipient must exist, must not be
    /// tombstoned, and self-addressing is still refused — but a new message is
    /// always enqueued rather than routed directly to a transport. A duplicate
    /// collapses onto its live row while pending or running. After delivery, the
    /// destination's bounded durable ledger suppresses it and replays the exact
    /// recorded [`DeliveryOrigin`] in the receipt.
    ///
    /// A separate entry point keeps registry, tombstone, and routing admission in
    /// one business path; HTTP never gains a bypass enqueue helper.
    ///
    /// # Errors
    /// Missing, self-addressed, or tombstoned seats; queue persistence failures;
    /// and audit-event publication failures.
    pub async fn accept_forwarded(self: &Arc<Self>, msg: Msg) -> Result<Receipt> {
        self.own_admission(msg, Arrival::Forwarded).await
    }

    /// Hold an FYI (plan 158): stored for the recipient's next real turn and
    /// never delivered now. No transport, pane, inbox push or turn is touched.
    ///
    /// # Errors
    /// The same admission refusals as a send (missing, self-addressed or
    /// tombstoned recipient), a queue/spine authority split, or store failures.
    pub async fn hold_fyi(&self, msg: Msg) -> Result<Receipt> {
        if msg.to.0 == pij_core::BG_ACTOR {
            return Err(PijError::Adapter {
                adapter: "daemon/virtual-sender".into(),
                message: "pij-bg is a daemon-owned sender, not a recipient".into(),
            });
        }
        pij_core::delivery::require_recovery_authority(self.recovery_authority_shared)?;
        let at = (self.clock)()?;
        let descriptor =
            self.registry
                .get(&msg.to)
                .await?
                .ok_or_else(|| PijError::NoRegistryEntry {
                    seat: msg.to.clone(),
                    store: "the daemon registry".to_string(),
                })?;
        if let DeliveryRoute::Tombstoned { reason } =
            route(&msg.from, msg.from_machine.as_deref(), &descriptor, true)?
        {
            return Err(PijError::SeatIsGone {
                seat: msg.to,
                tombstone_reason: reason,
            });
        }
        let fyi = HeldFyi {
            id: msg.msg_id.clone(),
            recipient: msg.to,
            sender: msg.from,
            from_machine: msg.from_machine,
            body: msg.body,
            held_at_ms: at,
        };
        let queue = Arc::clone(&self.queue);
        let spine = self.event_bus.raw_spine();
        let recipient = fyi.recipient.clone();
        let refused = self
            .event_bus
            .publish_committed_batch(async move {
                let events = queue.hold_fyi(&fyi, spine.as_ref()).await?;
                let refused = events
                    .iter()
                    .any(|event| event.kind == pij_core::fyi::FYI_REFUSED_KIND);
                Ok((events, refused))
            })
            .await?;
        // The id is already held for another sender or recipient: nothing was
        // held, and saying "held" would lose this FYI silently (S189-001).
        if refused {
            return Err(PijError::NotDeliverable {
                seat: recipient,
                reason: format!(
                    "{FYI_ID_TAKEN}: FYI id {} is already held for another sender or recipient",
                    pij_core::render::msg_id(&msg.msg_id)
                ),
            });
        }
        // A human seat (`pij adopt --human`) has no turn for an FYI to ride
        // and no cache to wake cold: whoever held it, it flushes now into the
        // queue its person pulls with `pij inbox`, which also wakes a waiting
        // `inbox --wait`. One flush per held FYI; no loop.
        if !descriptor.harness.is_agent() {
            self.flush_fyis(&descriptor).await?;
        }
        Ok(Receipt {
            msg_id: msg.msg_id,
            outcome: DeliveryOutcome::Held {
                reason: "fyi".into(),
            },
            at,
            cold_check: None,
            warning: None,
        })
    }

    /// Atomically claim every pending FYI for `recipient`, oldest first,
    /// recording `via` on the `fyi.delivered` receipt. Exactly once: a racing
    /// claim receives none of these.
    ///
    /// # Errors
    /// Store or event-publication failures.
    pub async fn claim_fyis(&self, recipient: &SeatId, via: &str) -> Result<(Vec<HeldFyi>, u64)> {
        // Holding refuses a split authority, so nothing can be pending there.
        if !self.recovery_authority_shared {
            return Ok((Vec::new(), 0));
        }
        let at = (self.clock)()?;
        let queue = Arc::clone(&self.queue);
        let spine = self.event_bus.raw_spine();
        let recipient = recipient.clone();
        let via = via.to_string();
        self.event_bus
            .publish_committed_batch(async move {
                let (fyis, events) = queue
                    .claim_fyis(&recipient, &via, at, spine.as_ref())
                    .await?;
                Ok((events, (fyis, at)))
            })
            .await
    }

    /// The FYIs one claim delivered to `recipient`, in full (plan 159).
    ///
    /// # Errors
    /// Store failures.
    pub async fn read_claimed_fyis(
        &self,
        recipient: &SeatId,
        claimed_at_ms: u64,
    ) -> Result<Vec<HeldFyi>> {
        self.queue.read_claimed_fyis(recipient, claimed_at_ms).await
    }

    /// Deliver `recipient`'s pending FYIs now, as one queued message from
    /// `pij-bg` whose whole body is the block (plan 159's warm flush). The FYIs
    /// are claimed in the carrier's own transaction, exactly once, and the
    /// carrier exists only for what it claims: when a hook or another carrier
    /// took them first, nothing is queued and this returns `None`, never a
    /// blank message. The caller decides that the recipient is warm.
    ///
    /// # Errors
    /// Store, encoding or event-publication failures.
    pub async fn flush_fyis(&self, recipient: &SeatDescriptor) -> Result<Option<Receipt>> {
        if !self.recovery_authority_shared {
            return Ok(None);
        }
        let at = (self.clock)()?;
        let msg = Msg {
            from: SeatId::from(pij_core::BG_ACTOR),
            to: recipient.id.clone(),
            body: String::new(),
            msg_id: format!("fyi-flush-{}-{at}", recipient.id),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };
        let job = delivery_job(&msg, Some(recipient))?;
        let offset = local_utc_offset();
        let fleet = self.fleet_now().await;
        let attach: pij_core::ports::AttachFyis =
            Arc::new(move |payload: &str, fyis: &[HeldFyi]| {
                let fyis = crate::fyi_notes::refreshed(fyis, fleet.as_ref());
                attach_fyi_block(payload, &fyis, at, offset)
            });
        let via = format!("{VIA_MESSAGE_PREFIX}{}", msg.msg_id);
        let queue = Arc::clone(&self.queue);
        let spine = self.event_bus.raw_spine();
        let enqueued = self
            .event_bus
            .publish_committed_batch(async move {
                let (enqueued, events) = queue
                    .enqueue_fyi_flush(job, &via, at, attach, spine.as_ref())
                    .await?;
                Ok((events, enqueued))
            })
            .await?;
        // A fresh message id is never already delivered.
        let Some(DeliveryEnqueue::Queued { not_before_ms, .. }) = enqueued else {
            return Ok(None);
        };
        let receipt = Receipt {
            msg_id: msg.msg_id.clone(),
            outcome: Self::queued_outcome(Some("fyi-flush"), not_before_ms),
            at,
            cold_check: None,
            warning: None,
        };
        self.publish_pushed(&msg, at).await?;
        publish_delivery_outcome(&self.event_bus, &msg.to, &receipt, self.transport.name()).await?;
        Ok(Some(receipt))
    }

    /// Whether `pij-bg`'s delivery of `msg_id` to `recipient` was ever admitted
    /// (recorded as delivered, or queued in any state). FYIs are not consulted.
    ///
    /// Daemon notices only: the sender is `pij-bg` and the origin local. Another
    /// seat's message under the same id is never this notice (F270), so a seat
    /// that sends `park-notice-<job>` first cannot make the real one look sent.
    ///
    /// # Errors
    /// Store failures.
    pub async fn admitted(&self, recipient: &SeatId, msg_id: &str) -> Result<bool> {
        self.queue
            .admitted(recipient, msg_id, None, &SeatId::from(pij_core::BG_ACTOR))
            .await
    }

    /// How many FYIs wait for `seat`.
    ///
    /// # Errors
    /// Store failures.
    pub async fn pending_fyi_count(&self, seat: &SeatId) -> Result<u64> {
        self.queue.pending_fyi_count(seat).await
    }

    /// Does anything wait for `seat`? A cheap read, so a send with nothing to
    /// carry takes no write and no publication lock. A failed read carries
    /// nothing: the FYIs stay pending and the send goes out plain.
    async fn has_pending_fyis(&self, seat: &SeatId) -> bool {
        if !self.recovery_authority_shared {
            return false;
        }
        match self.queue.pending_fyi_count(seat).await {
            Ok(count) => count > 0,
            Err(error) => {
                eprintln!(
                    "pij-rs could not read pending FYIs for {seat}; sending without them: {error}"
                );
                false
            }
        }
    }

    /// Enqueue `msg` as a durable delivery; when `carry`, the recipient's pending
    /// FYIs are claimed by the transaction that creates the row and appended to
    /// its body. A failed carrying enqueue falls back to a plain one, so the FYI
    /// claim can never fail the send; the FYIs then stay pending. Returns how
    /// many FYIs the row carries.
    async fn enqueue_carrier(
        &self,
        msg: &Msg,
        recipient: &SeatDescriptor,
        carry: bool,
    ) -> Result<(DeliveryEnqueue, usize)> {
        let job = delivery_job(msg, Some(recipient))?;
        if !carry {
            return Ok((self.queue.enqueue_delivery(job).await?, 0));
        }
        let at = (self.clock)()?;
        let offset = local_utc_offset();
        let fleet = self.fleet_now().await;
        let attach: pij_core::ports::AttachFyis =
            Arc::new(move |payload: &str, fyis: &[HeldFyi]| {
                let fyis = crate::fyi_notes::refreshed(fyis, fleet.as_ref());
                attach_fyi_block(payload, &fyis, at, offset)
            });
        let via = format!("{VIA_MESSAGE_PREFIX}{}", msg.msg_id);
        let queue = Arc::clone(&self.queue);
        let spine = self.event_bus.raw_spine();
        let carrier = job.clone();
        let carried = self
            .event_bus
            .publish_committed_batch(async move {
                let (enqueued, events) = queue
                    .enqueue_delivery_carrying_fyis(carrier, &via, at, attach, spine.as_ref())
                    .await?;
                let carried = events
                    .iter()
                    .filter(|event| event.kind == "fyi.delivered")
                    .filter_map(|event| {
                        serde_json::from_str::<serde_json::Value>(&event.payload).ok()
                    })
                    .map(|payload| payload["ids"].as_array().map_or(0, Vec::len))
                    .sum::<usize>();
                Ok((events, (enqueued, carried)))
            })
            .await;
        match carried {
            Ok(enqueued) => Ok(enqueued),
            Err(error) => {
                eprintln!(
                    "pij-rs could not attach FYIs to {}; sending without them: {error}",
                    msg.msg_id
                );
                Ok((self.queue.enqueue_delivery(job).await?, 0))
            }
        }
    }

    // A dedupe reservation and its injection/compensation share one owner.
    // Cancelling a caller only discards its reply, never the continuation that
    // makes a committed reservation truthful.
    async fn own_admission(self: &Arc<Self>, msg: Msg, arrival: Arrival) -> Result<Receipt> {
        let service = Arc::clone(self);
        let (reply, result) = tokio::sync::oneshot::channel();
        let mut admissions = self.admissions.lock().await;
        while let Some(joined) = admissions.try_join_next() {
            if let Err(error) = joined {
                eprintln!("pij-rs delivery admission failed: {error}");
            }
        }
        admissions.spawn(async move {
            let result = match arrival {
                Arrival::Control => service.arrive_control(msg).await,
                other => service.arrive(msg, other).await,
            };
            let _ = reply.send(result);
        });
        drop(admissions);
        result.await.map_err(|error| PijError::Adapter {
            adapter: "daemon/delivery".into(),
            message: format!("delivery admission task failed: {error}"),
        })?
    }

    pub(crate) async fn flush(&self) -> Result<()> {
        let mut admissions = self.admissions.lock().await;
        let mut failed = None;
        while let Some(result) = admissions.join_next().await {
            if let Err(error) = result {
                failed.get_or_insert(error);
            }
        }
        match failed {
            Some(error) => Err(PijError::Adapter {
                adapter: "daemon/delivery".into(),
                message: format!("delivery admission task failed: {error}"),
            }),
            None => Ok(()),
        }
    }

    /// Admission tasks spawned and not yet joined, or `None` while a caller is
    /// spawning one: lets a test drop a caller exactly when its admission is
    /// in flight, by state rather than by poll count (F235).
    #[cfg(test)]
    pub(crate) fn admissions_in_flight(&self) -> Option<usize> {
        self.admissions.try_lock().ok().map(|set| set.len())
    }

    async fn arrive(&self, msg: Msg, arrival: Arrival) -> Result<Receipt> {
        if msg.to.0 == pij_core::BG_ACTOR {
            return Err(PijError::Adapter {
                adapter: "daemon/virtual-sender".into(),
                message: "pij-bg is a daemon-owned sender, not a recipient".into(),
            });
        }
        let at = (self.clock)()?;
        let from = msg.from.clone();
        let to = msg.to.clone();
        let recipient = self
            .registry
            .get(&to)
            .await?
            .ok_or_else(|| PijError::NoRegistryEntry {
                seat: to.clone(),
                store: "the daemon registry".to_string(),
            })?;
        // F169: a body handed over directly (socket or typed) carries a PA's
        // waiting-FYIs line as of now; a queued row is noted when it is handed
        // over instead, and is stored without it (review of #214, F002).
        let direct = self.noted(&recipient, msg.clone(), at).await;
        let native_guard = if recipient.harness == Harness::Copilot && msg.command.is_none() {
            Some(self.native_lock.clone().lock_owned().await)
        } else {
            None
        };
        let recipient = if native_guard.is_some() {
            self.registry
                .get(&to)
                .await?
                .ok_or_else(|| PijError::NoRegistryEntry {
                    seat: to.clone(),
                    store: "the daemon registry".to_string(),
                })?
        } else {
            recipient
        };

        // Supplying `true` asks the pure policy only about registry facts. A
        // transport check is performed only when that policy says it matters.
        // Forwarded messages never reach the transport, but tombstones dominate.
        let selected = match arrival {
            Arrival::Local => route(&from, msg.from_machine.as_deref(), &recipient, true)?,
            Arrival::Control => route_control(&recipient, true),
            Arrival::Forwarded => {
                match route(&from, msg.from_machine.as_deref(), &recipient, true)? {
                    DeliveryRoute::Tombstoned { reason } => DeliveryRoute::Tombstoned { reason },
                    _ => DeliveryRoute::Queue(QueueReason::Unreachable),
                }
            }
        };
        if recipient.harness == Harness::Copilot
            && recipient.tombstoned_at.is_none()
            && msg
                .command
                .as_deref()
                .is_some_and(|command| !COPILOT_COMMANDS.contains(&command))
        {
            let receipt = Receipt {
                msg_id: msg.msg_id,
                outcome: DeliveryOutcome::Refused {
                    reason: COPILOT_CONTROL_REFUSAL.into(),
                },
                at,
                cold_check: None,
                warning: None,
            };
            self.publish_outcome(&to, &receipt).await?;
            return Ok(receipt);
        }
        let _native_guard = if msg.command.is_none()
            && recipient.native_extension_delivery
            && recipient.harness == Harness::Copilot
            && recipient.tombstoned_at.is_none()
            && !self.native_receiver_live(&recipient).await
        {
            let guard = native_guard.expect("native body admission is serialized");
            return self
                .hold_for_lapsed_receiver(&msg, &recipient, at, guard)
                .await;
        } else {
            native_guard
        };
        // Plan 158: held FYIs ride along on this message when a durable carrier
        // row is created for it, claimed in that same transaction. A queued
        // route carries them; a pane-bound direct delivery is queued for the
        // drain worker instead, so no FYI is ever claimed without its carrier.
        let carry = msg.command.is_none()
            && !matches!(selected, DeliveryRoute::Tombstoned { .. })
            && self.has_pending_fyis(&to).await;
        let mut publish_to_recipient = true;
        let mut _delivery_order = None;
        let outcome = match selected {
            DeliveryRoute::Tombstoned { reason } => {
                return Err(PijError::SeatIsGone {
                    seat: to,
                    tombstone_reason: reason,
                });
            }
            // EVERY arrival consults the ledger, not just forwarded ones. Review
            // found the fix had landed in one half (E-029, producer side): a LOCAL
            // send retried with the same caller-chosen msg_id after an ambiguous
            // failure re-delivered once the first copy was acked — the identical
            // window R4-AMEND-3 closes for forwards, in the same
            // (recipient, msg_id) namespace, with the same dedupe semantics.
            //
            // A duplicate is a duplicate. Where it entered from does not change
            // whether the recipient has already been given it.
            DeliveryRoute::Queue(reason) => {
                match self.enqueue_carrier(&msg, &recipient, carry).await?.0 {
                    DeliveryEnqueue::Queued { not_before_ms, .. } => {
                        Self::queued_outcome(Some(reason.as_str()), not_before_ms)
                    }
                    DeliveryEnqueue::AlreadyDelivered(origin) => {
                        publish_to_recipient = false;
                        DeliveryOutcome::Delivered { origin }
                    }
                }
            }
            DeliveryRoute::Transport => {
                // Extension consumers exclusively own these durable rows. Copilot
                // additionally checks native incarnation and human consent at claim.
                // Copilot controls are typed into its pane, like Claude's (plan 186).
                let extension_stream = matches!(recipient.harness, Harness::Omp | Harness::Pi)
                    || (recipient.harness == Harness::Copilot && msg.command.is_none());
                // Serialize Codex turn selection and fallback under one durable claim.
                let codex_socket = recipient.harness == Harness::Codex
                    && recipient.codex_socket.is_some()
                    && msg.command.is_none();
                let rung = if codex_socket {
                    DeliveryRung::Queue
                } else if extension_stream || !recipient.harness.is_agent() {
                    DeliveryRung::Observe
                } else {
                    let socket_available = msg.command.is_none()
                        && self.transport.can_deliver(&recipient, &msg).await?;
                    // Send-keys fallbacks check permission after acquiring input
                    // ownership. Socket bodies do not touch the human composer.
                    // Paneless socket consumers remain transport-owned. The rung
                    // selector governs pane fallbacks and deliberately returns
                    // `Observe` before consulting socket capability.
                    if recipient.pane.is_none() && socket_available {
                        DeliveryRung::Socket
                    } else {
                        match select_rung(&recipient, &msg, socket_available, false, true) {
                            // A carrier must be a durable row, so a pane-bound
                            // direct delivery that carries FYIs goes to the drain
                            // worker, which delivers it the same two ways.
                            DeliveryRung::Socket | DeliveryRung::TypedBody if carry => {
                                DeliveryRung::Queue
                            }
                            rung => rung,
                        }
                    }
                };

                match rung {
                    DeliveryRung::Socket => {
                        // Claim before injecting. A retry after an ambiguous caller
                        // failure replays the recorded origin instead of delivering
                        // the same message twice.
                        match self
                            .queue
                            .note_delivered(
                                &to,
                                &msg.msg_id,
                                msg.from_machine.as_deref(),
                                &msg.from,
                                DeliveryOrigin::InjectedToTransport,
                            )
                            .await?
                        {
                            Some(origin) => {
                                publish_to_recipient = false;
                                DeliveryOutcome::Delivered { origin }
                            }
                            None => match self.transport.deliver(&recipient, &direct).await {
                                Ok(DeliveryOutcome::Queued { reason, .. }) => {
                                    self.queue
                                        .forget_delivered(
                                            &to,
                                            &msg.msg_id,
                                            msg.from_machine.as_deref(),
                                            &msg.from,
                                        )
                                        .await?;
                                    match self
                                        .queue
                                        .enqueue_delivery(delivery_job(&msg, Some(&recipient))?)
                                        .await?
                                    {
                                        DeliveryEnqueue::Queued { not_before_ms, .. } => {
                                            Self::queued_outcome(
                                                reason.as_deref().or(Some("unreachable")),
                                                not_before_ms,
                                            )
                                        }
                                        DeliveryEnqueue::AlreadyDelivered(origin) => {
                                            publish_to_recipient = false;
                                            DeliveryOutcome::Delivered { origin }
                                        }
                                    }
                                }
                                Ok(outcome) => outcome,
                                Err(error) => {
                                    self.queue
                                        .forget_delivered(
                                            &to,
                                            &msg.msg_id,
                                            msg.from_machine.as_deref(),
                                            &msg.from,
                                        )
                                        .await?;
                                    return Err(error);
                                }
                            },
                        }
                    }
                    DeliveryRung::TypedBody => {
                        let pane = recipient
                            .pane
                            .as_deref()
                            .expect("typed-body rung requires a pane");
                        let framed =
                            frame_message(&msg.from, msg.from_machine.as_deref(), &direct.body);
                        if framed.len() > MAX_TYPED_FRAME_BYTES {
                            match self
                                .queue
                                .enqueue_delivery(delivery_job(&msg, Some(&recipient))?)
                                .await?
                            {
                                DeliveryEnqueue::Queued { not_before_ms, .. } => {
                                    Self::queued_outcome(Some("frame-too-large"), not_before_ms)
                                }
                                DeliveryEnqueue::AlreadyDelivered(origin) => {
                                    publish_to_recipient = false;
                                    DeliveryOutcome::Delivered { origin }
                                }
                            }
                        } else {
                            match self
                                .queue
                                .note_delivered(
                                    &to,
                                    &msg.msg_id,
                                    msg.from_machine.as_deref(),
                                    &msg.from,
                                    DeliveryOrigin::TypedToPane,
                                )
                                .await?
                            {
                                Some(origin) => {
                                    publish_to_recipient = false;
                                    DeliveryOutcome::Delivered { origin }
                                }
                                None => match self
                                    .interaction
                                    .submit_with_owned_input(pane, &framed)
                                    .await
                                    // A cleared leftover of an identical earlier frame queues
                                    // this message for the now-blank composer.
                                    .map(StagedSubmission::into_deferral)
                                {
                                    Ok(None) => DeliveryOutcome::Delivered {
                                        origin: DeliveryOrigin::TypedToPane,
                                    },
                                    Ok(Some((reason, draft_sha))) => {
                                        self.queue
                                            .forget_delivered(
                                                &to,
                                                &msg.msg_id,
                                                msg.from_machine.as_deref(),
                                                &msg.from,
                                            )
                                            .await?;
                                        // Keep admission evidence ahead of a worker's completion.
                                        _delivery_order =
                                            Some(self.event_bus.socket_delivery_order.lock().await);
                                        // The text it staged, PA line and all, so a
                                        // retry types the same text and knows its own
                                        // leftover (plan 184).
                                        match self
                                            .queue
                                            .enqueue_delivery(delivery_job(
                                                &direct,
                                                Some(&recipient),
                                            )?)
                                            .await?
                                        {
                                            DeliveryEnqueue::Queued {
                                                job_id,
                                                not_before_ms,
                                            } => {
                                                pij_core::delivery::require_recovery_authority(
                                                    self.recovery_authority_shared,
                                                )?;
                                                publish_delivery_held(
                                                    &self.queue,
                                                    &self.event_bus,
                                                    job_id,
                                                    reason.as_str(),
                                                    draft_sha.as_deref(),
                                                    at,
                                                )
                                                .await?;
                                                Self::queued_outcome_with_draft(
                                                    Some(reason.as_str()),
                                                    not_before_ms,
                                                    draft_sha,
                                                )
                                            }
                                            DeliveryEnqueue::AlreadyDelivered(origin) => {
                                                publish_to_recipient = false;
                                                DeliveryOutcome::Delivered { origin }
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        self.queue
                                            .forget_delivered(
                                                &to,
                                                &msg.msg_id,
                                                msg.from_machine.as_deref(),
                                                &msg.from,
                                            )
                                            .await?;
                                        return Err(error);
                                    }
                                },
                            }
                        }
                    }
                    DeliveryRung::Observe
                    | DeliveryRung::Queue
                    | DeliveryRung::Pty
                    | DeliveryRung::ControlBodyPull => {
                        match self.enqueue_carrier(&msg, &recipient, carry).await? {
                            (DeliveryEnqueue::Queued { not_before_ms, .. }, carried) => {
                                let reason = if paneless_pull(&recipient) {
                                    None
                                } else if !recipient.harness.is_agent() {
                                    Some(HUMAN_PULL_REASON.to_string())
                                } else if codex_socket {
                                    Some("codex-socket".to_string())
                                } else if extension_stream {
                                    Some(
                                        if recipient.harness == Harness::Copilot
                                            && !recipient.native_extension_delivery
                                        {
                                            "native-extension-unavailable"
                                        } else {
                                            "extension-stream"
                                        }
                                        .to_string(),
                                    )
                                } else {
                                    match rung {
                                        DeliveryRung::Observe => Some("unreachable".to_string()),
                                        DeliveryRung::ControlBodyPull => {
                                            Some("terminal-control".to_string())
                                        }
                                        DeliveryRung::Pty => Some("pty".to_string()),
                                        DeliveryRung::Queue if carried > 0 => {
                                            Some(carrying_fyis(carried))
                                        }
                                        _ => None,
                                    }
                                };
                                Self::queued_outcome(reason.as_deref(), not_before_ms)
                            }
                            (DeliveryEnqueue::AlreadyDelivered(origin), _) => {
                                publish_to_recipient = false;
                                DeliveryOutcome::Delivered { origin }
                            }
                        }
                    }
                }
            }
        };

        let receipt = Receipt {
            msg_id: msg.msg_id.clone(),
            outcome,
            at,
            cold_check: None,
            warning: None,
        };
        // A suppressed duplicate already published its recipient-facing turn on
        // first admission. Publishing it again would tell the recipient twice
        // about a message the durable ledger correctly delivers only once.
        if publish_to_recipient && let Err(error) = self.publish_pushed(&msg, at).await {
            return Err(PijError::DeliveryAuditFailed {
                msg_id: receipt.msg_id.clone(),
                outcome: outcome_name(&receipt.outcome).to_string(),
                audit_error: error.to_string(),
            });
        }
        let transport = if msg.command.is_some() {
            if matches!(recipient.harness, Harness::Omp | Harness::Pi) {
                "extension-stream"
            } else {
                "pty"
            }
        } else {
            self.transport.name()
        };
        if let Err(error) =
            publish_delivery_outcome(&self.event_bus, &msg.to, &receipt, transport).await
        {
            return Err(PijError::DeliveryAuditFailed {
                msg_id: receipt.msg_id,
                outcome: outcome_name(&receipt.outcome).to_string(),
                audit_error: error.to_string(),
            });
        }
        Ok(receipt)
    }

    /// Claim at most one message currently queued for `seat` without recording
    /// delivery. The one-row bound is structural: every delivery for a seat uses
    /// that seat as its serial key, and the queue permits one running claim per
    /// serial key. The client acknowledges the returned job id in a separate
    /// request only after receiving and decoding it.
    ///
    /// When `wait` is true, attaches to future delivery events before the first
    /// claim, eliminating the empty-claim/attach race without replaying history.
    /// If a client receives a claim and dies before acknowledgement, claim expiry
    /// retries the delivery and the client may read it again. That residual
    /// duplicate read is deliberate: duplicate is safer than loss with a
    /// `ReaderRead` claim for an observation nobody made.
    ///
    /// # Errors
    /// Queue failures or a corrupt/misdirected delivery payload.
    pub async fn claim_inbox(&self, seat: &SeatId, wait: bool) -> Result<Vec<InboxClaim>> {
        Ok(self
            .claim_inbox_inner(
                seat,
                wait,
                &NativeInboxIdentity::default(),
                None,
                false,
                None,
            )
            .await?
            .claims)
    }

    /// Claim native work for the current attested owner; the receiver gates new sends.
    pub async fn claim_native_inbox(
        &self,
        seat: &SeatId,
        wait: bool,
        identity: &NativeInboxIdentity,
    ) -> Result<NativeInboxPage> {
        // Claim presence cannot renew a lease or erase progress history.
        if self
            .registry
            .get(seat)
            .await?
            .is_some_and(|seat| seat.harness == Harness::Copilot && seat.native_extension_delivery)
        {
            self.attest_native_receiver(seat, identity).await?;
        }
        self.claim_inbox_inner(seat, wait, identity, None, false, None)
            .await
    }

    /// [`Self::claim_native_inbox`] for a receiver claiming during a turn its
    /// own message started (plan 214, C31). The switch is read at the hand-off,
    /// after the job is claimed: with steering off by then, the job is released
    /// and the page holds [`TURN_WAIT_HOLD`], so a message enqueued after `off`
    /// never steers, even into a claim that was already waiting. The wait
    /// wakes on the seat's enqueues and switch changes, at its next timed
    /// claimable instant, and at [`CLAIM_WAIT_BACKSTOP`].
    pub async fn claim_native_inbox_during_turn(
        &self,
        seat: &SeatId,
        wait: bool,
        identity: &NativeInboxIdentity,
        steering: &SteeringGate,
    ) -> Result<NativeInboxPage> {
        if self
            .registry
            .get(seat)
            .await?
            .is_some_and(|seat| seat.harness == Harness::Copilot && seat.native_extension_delivery)
        {
            self.attest_native_receiver(seat, identity).await?;
        }
        self.claim_inbox_inner(seat, wait, identity, None, false, Some(steering))
            .await
    }

    /// The shim has resolved the pane/session ladder and derived this host tuple.
    /// Manual recovery never attests that the native extension is receiving again.
    pub(crate) async fn claim_manual_native_inbox(
        &self,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
    ) -> Result<NativeInboxPage> {
        self.claim_inbox_inner(seat, false, identity, None, true, None)
            .await
    }

    /// Pull from a verified paneless host or human pane. Subscribe before claiming and
    /// cancel only the idle wait on timeout; never abandon an in-flight claim.
    pub(crate) async fn claim_pull_inbox(
        &self,
        seat: &SeatId,
        wait: bool,
        timeout: Option<Duration>,
        identity: &NativeInboxIdentity,
        liveness: &dyn LivenessPort,
        answer: Option<&AnswerFilter>,
    ) -> Result<NativeInboxPage> {
        let pull = Pull { liveness, answer };
        if !wait {
            return self
                .claim_inbox_inner(seat, false, identity, Some(&pull), false, None)
                .await;
        }
        let mut wake = self.event_bus.subscribe_live(
            EventFilter::kinds([
                OUTCOME_EVENT_KIND,
                "delivery.released",
                "report.state",
                "report.now",
            ])
            .for_seat(seat.clone()),
        );
        let deadline = timeout
            .map(|timeout| {
                tokio::time::Instant::now()
                    .checked_add(timeout)
                    .ok_or_else(|| {
                        native_refusal("inbox wait duration exceeds the supported clock range")
                    })
            })
            .transpose()?;
        loop {
            let page = self
                .claim_inbox_inner(seat, false, identity, Some(&pull), false, None)
                .await?;
            if !page.claims.is_empty() {
                return Ok(page);
            }
            if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                return Ok(NativeInboxPage::default());
            }
            let event = match deadline {
                Some(deadline) => match tokio::time::timeout_at(deadline, wake.next()).await {
                    Ok(event) => event,
                    Err(_) => return Ok(NativeInboxPage::default()),
                },
                None => wake.next().await,
            };
            if event.is_none() {
                return Err(native_refusal(
                    "inbox event stream closed before a message arrived",
                ));
            }
        }
    }

    async fn inbox_recipient(
        &self,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
    ) -> Result<Option<SeatDescriptor>> {
        let recipient = self.registry.get(seat).await?;
        match recipient {
            Some(recipient) if recipient.harness == Harness::Copilot => {
                if recipient.tombstoned_at.is_some()
                    || (!recipient.native_extension_delivery && !paneless_pull(&recipient))
                {
                    return Err(native_refusal(
                        "native-extension-unavailable: Copilot requires current native registration",
                    ));
                }
                if !identity.matches(&recipient) {
                    return Err(native_refusal(
                        "native incarnation mismatch: native_session, pid and proc_start must match the current Copilot seat",
                    ));
                }
                Ok(Some(recipient))
            }
            Some(recipient)
                if identity.supplied()
                    && recipient.tombstoned_at.is_none()
                    && paneless_pull(&recipient)
                    && identity.matches(&recipient) =>
            {
                Ok(Some(recipient))
            }
            None if identity.supplied() => Err(native_refusal(
                "native-extension-unavailable: Copilot requires current native registration",
            )),
            _ if identity.supplied() => Err(native_refusal(
                "native incarnation does not match a current external pull seat",
            )),
            recipient => Ok(recipient),
        }
    }

    /// Informational recency snapshot; typing never authorizes native delivery.
    /// Slow pane IO runs outside the native lock. Current identity and pane bind
    /// the returned evidence; self-reported status is not delivery consent.
    pub(crate) async fn native_typing_snapshot(
        &self,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
        typing_grace_ms: u64,
    ) -> Result<NativeTypingSnapshot> {
        let observed = self
            .inbox_recipient(seat, identity)
            .await?
            .filter(|recipient| {
                recipient.harness == Harness::Copilot && recipient.native_extension_delivery
            })
            .ok_or_else(|| {
                native_refusal("native typing observation requires current native registration")
            })?;
        let unavailable = NativeTypingObservation::Unavailable {
            reason: "native-typing-sensor-unavailable",
        };
        let remaining = match observed.pane.as_deref() {
            Some(pane) => match self.interaction.fresh_injection_verdict(pane).await {
                // Blank composers have no remaining draft recency to report.
                // This observation is not a native delivery permission check.
                Ok(verdict) if verdict.composer_idle => Some(0),
                Ok(verdict) if verdict.reason == Some(DeliveryDeferralReason::HumanTyping) => {
                    verdict.next_retry_at.map(|remaining| {
                        // Never round a positive sub-millisecond veto down to quiet.
                        u64::try_from(remaining.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX)
                    })
                }
                Ok(verdict) if verdict.permitted && verdict.reason.is_none() => Some(0),
                _ => None,
            },
            None if typing_grace_ms == 0 => Some(0),
            None => None,
        };
        let observed_at_ms = (self.clock)()?;
        let _guard = self.native_lock.lock().await;
        let current = self
            .inbox_recipient(seat, identity)
            .await?
            .filter(|recipient| {
                recipient.harness == Harness::Copilot && recipient.native_extension_delivery
            })
            .ok_or_else(|| {
                native_refusal("native typing observation requires current native registration")
            })?;
        let observation = match remaining {
            Some(retry_after_ms)
                if current.pane == observed.pane && retry_after_ms <= typing_grace_ms =>
            {
                NativeTypingObservation::Observed {
                    retry_after_ms,
                    source: "pane-observed-edit-recency",
                }
            }
            _ => unavailable,
        };
        Ok(NativeTypingSnapshot {
            native_consumer: identity.clone(),
            typing_grace_ms,
            observed_at_ms,
            semantic_hold: false,
            observation,
        })
    }

    /// Revalidate native identity and pane ownership before handing over a claim.
    async fn revalidate_inbox_observation(
        &self,
        seat: &SeatId,
        identity: &NativeInboxIdentity,
        observed: Option<&SeatDescriptor>,
    ) -> Result<Option<String>> {
        let current = self.inbox_recipient(seat, identity).await?;
        if current
            .as_ref()
            .filter(|seat| seat.harness == Harness::Copilot)
            .map(|seat| seat.pane.as_deref())
            != observed
                .filter(|seat| seat.harness == Harness::Copilot)
                .map(|seat| seat.pane.as_deref())
        {
            return Ok(Some("native-pane-changed".into()));
        }
        Ok(None)
    }

    async fn claim_inbox_inner(
        &self,
        seat: &SeatId,
        wait: bool,
        identity: &NativeInboxIdentity,
        pull: Option<&Pull<'_>>,
        manual_native: bool,
        during_turn: Option<&SteeringGate>,
    ) -> Result<NativeInboxPage> {
        let kinds = [delivery_kind(seat)];
        let mut wake = wait.then(|| {
            let filter = if during_turn.is_some() {
                EventFilter::kinds([OUTCOME_EVENT_KIND, STEERING_CHANGED_KIND])
            } else {
                EventFilter::kinds([OUTCOME_EVENT_KIND])
            };
            self.event_bus.subscribe_live(filter.for_seat(seat.clone()))
        });
        // R277-1: a native claim's idle wait ends at this deadline with an
        // empty page; the loop only ever stops here, between claims.
        let idle_until = tokio::time::Instant::now()
            + Duration::from_millis(self.native_idle_answer_ms.load(Ordering::Relaxed));
        loop {
            // F258 (R310-F001): when this pass reads the queue, taken before
            // its claim, so the wait below never drops an instant crossed
            // between that claim and its next-due read.
            let pass_started = std::time::SystemTime::now();
            // Native claims are queue ownership, not permission to inject. The
            // receiver owns native consent; typing is never a native gate.
            // Keep mutation excluded through handoff; no pane IO occurs here.
            let mut native_guard = self.native_lock.clone().lock_owned().await;
            let observed = self.inbox_recipient(seat, identity).await?;
            if let Some(pull) = pull {
                let recipient = observed.as_ref().filter(|seat| paneless_pull(seat) || human_pull(seat))
                    .ok_or_else(|| native_refusal("inbox --wait requires a verified paneless pull seat or a human seat; pushed seats cannot wait"))?;
                // A human seat has no native session: the shim resolved it
                // from its own pane, and its shell must still be live.
                if !human_pull(recipient) && !identity.matches(recipient) {
                    return Err(native_refusal(
                        "native incarnation mismatch for paneless pull",
                    ));
                }
                let proc = recipient.proc.expect("paneless pull has a host identity");
                if pull.answer.is_some() && !human_pull(recipient) {
                    return Err(native_refusal("only a human seat can wait for an answer"));
                }
                if pull.liveness.proc_start(proc.pid).await? != Some(proc.proc_start) {
                    return Err(native_refusal(
                        "paneless pull host is no longer live at its registered process start",
                    ));
                }
            }
            let native = observed
                .as_ref()
                .is_some_and(|seat| seat.harness == Harness::Copilot);
            let tuple_bound = native || identity.supplied();
            if manual_native {
                let recipient = observed
                    .as_ref()
                    .filter(|seat| {
                        seat.harness == Harness::Copilot
                            && seat.pane.is_some()
                            && seat.native_extension_delivery
                    })
                    .ok_or_else(|| {
                        native_refusal("manual native recovery requires a pane-bound native seat")
                    })?;
                // This is an admission brake: removing it permits competing
                // manual claims. Hold and host state never override a live lease.
                // Boot grace is not receiver attestation: an absent lease allows
                // explicit recovery, without waiting for background reconciliation.
                let receivers = self.native_receivers.lock().await;
                if let Some(receiver) = receivers
                    .get(seat)
                    .filter(|receiver| receiver.identity.matches(recipient))
                {
                    let remaining = Duration::from_secs(self.extension_claim_lease_secs)
                        .saturating_sub(receiver.renewed_at.elapsed());
                    if !remaining.is_zero() {
                        return Err(PijError::NativeReceiverLive {
                            seat: seat.clone(),
                            expires_in_ms: remaining
                                .as_nanos()
                                .div_ceil(1_000_000)
                                .min(u128::from(u64::MAX))
                                as u64,
                        });
                    }
                }
            }
            if let Some(reason) = self
                .revalidate_inbox_observation(seat, identity, observed.as_ref())
                .await?
            {
                return Ok(NativeInboxPage {
                    claims: Vec::new(),
                    held_reason: Some(reason),
                });
            }
            if manual_native {
                let (_, guard) = self.park_native_receiver(seat, native_guard).await?;
                native_guard = guard;
                if self.queue.peek(&kinds).await?.is_none()
                    && let Some(parked) = self
                        .queue
                        .peek_parked(&kinds)
                        .await?
                        .into_iter()
                        .find(|row| row.outcome == DeliveryFailure::NativeReceiverUnavailable)
                {
                    let payload: ClaimedPayload = serde_json::from_str(&parked.job.payload)
                        .map_err(|error| native_refusal(format!("invalid parked body: {error}")))?;
                    if let Some(reason) =
                        native_target_mismatch(payload.native_target_session.as_deref(), identity)
                    {
                        return Ok(NativeInboxPage {
                            claims: Vec::new(),
                            held_reason: Some(reason),
                        });
                    }
                    self.queue
                        .recover_native_delivery(parked.job_id, seat)
                        .await?;
                }
            }
            let (claimed, native_guard) = if observed
                .as_ref()
                .is_some_and(|recipient| matches!(recipient.harness, Harness::Omp | Harness::Pi))
            {
                let queue = self.queue.clone();
                let spine = self.event_bus.raw_spine();
                let claim_kinds = kinds.clone();
                let worker = seat.to_string();
                let registry = self.registry.clone();
                let recipient_id = seat.clone();
                let lease_secs = self.extension_claim_lease_secs;
                let at = (self.clock)()?;
                let recovery_allowed = self.recovery_authority_shared;
                let (result, native_guard) = self
                    .event_bus
                    .publish_committed_batch(async move {
                        // Registry publication and lease recovery share admission:
                        // a tombstone already committed must remove the busy brake.
                        let current = registry.get(&recipient_id).await?;
                        let lease = ExtensionLease {
                            seconds: lease_secs,
                            renew_working: current.is_some_and(|recipient| {
                                recipient.tombstoned_at.is_none()
                                    && matches!(recipient.harness, Harness::Omp | Harness::Pi)
                                    && recipient.state == SystemState::Working
                            }),
                        };
                        let mut result = queue
                            .claim_extension(
                                &claim_kinds,
                                &worker,
                                lease,
                                at,
                                spine.as_ref(),
                                recovery_allowed,
                            )
                            .await?;
                        let events = std::mem::take(&mut result.events);
                        Ok((events, (result, native_guard)))
                    })
                    .await?;
                (result.claimed, native_guard)
            } else if let Some(filter) = pull.and_then(|p| p.answer) {
                (self.queue.claim_answer(seat, filter).await?, native_guard)
            } else {
                let worker = manual_native.then(|| format!("native-cli:{seat}"));
                (
                    self.queue
                        .claim(&kinds, worker.as_deref().unwrap_or(seat.as_str()))
                        .await?,
                    native_guard,
                )
            };
            if let Some((job_id, job)) = claimed {
                if let Some(recipient) = observed.as_ref().filter(|_| tuple_bound) {
                    // Lease expiry may invalidate a running attempt independently
                    // of registration. Never hand out or retry its successor.
                    if self
                        .queue
                        .claimed_delivery(job_id)
                        .await?
                        .is_none_or(|current| current.attempt != job.attempt)
                    {
                        continue;
                    }
                    let permission = self
                        .revalidate_inbox_observation(seat, identity, Some(recipient))
                        .await;
                    match permission {
                        Ok(None) => {}
                        result => {
                            self.queue.retry(job_id, Duration::ZERO).await?;
                            let held_reason = result?;
                            return Ok(NativeInboxPage {
                                claims: Vec::new(),
                                held_reason,
                            });
                        }
                    }
                }
                let payload = serde_json::from_str::<ClaimedPayload>(&job.payload);
                let message = payload.as_ref().map(|payload| &payload.message);
                let invalid = match &message {
                    Err(error) => Some(format!("invalid delivery payload: {error}")),
                    Ok(message) if &message.to != seat || job.serial_key != seat.as_str() => {
                        Some(format!(
                            "delivery kind {} contained message for {}",
                            kinds[0], message.to
                        ))
                    }
                    Ok(message) if native && message.command.is_some() => Some(
                        "a Copilot control on the native body kind is never the extension's; native claim held without ack"
                            .into(),
                    ),
                    _ => None,
                };
                if let Some(reason) = invalid {
                    if !native {
                        self.queue
                            .ack(
                                job_id,
                                Outcome::Failed {
                                    reason: reason.clone(),
                                },
                            )
                            .await?;
                    }
                    return Err(PijError::Adapter {
                        adapter: "daemon/delivery".into(),
                        message: reason,
                    });
                }
                let payload = payload.expect("validated delivery payload");
                if tuple_bound
                    && let Some(reason) =
                        native_target_mismatch(payload.native_target_session.as_deref(), identity)
                {
                    // Durable CONTEXT HOLD, not a failed delivery: retry only
                    // releases this claim. Attempt count must never discard the
                    // body; only its original native context may consume it.
                    self.queue.retry(job_id, Duration::ZERO).await?;
                    return Ok(NativeInboxPage {
                        claims: Vec::new(),
                        held_reason: Some(reason),
                    });
                }
                // C31 hand-off: the switch as it stands now, not as it stood
                // when the request (or its wait) began (review of #152, F005).
                if let Some(steering) = during_turn
                    && !steering().await?
                {
                    self.queue.retry(job_id, Duration::ZERO).await?;
                    return Ok(NativeInboxPage {
                        claims: Vec::new(),
                        held_reason: Some(TURN_WAIT_HOLD.to_string()),
                    });
                }
                let message = match observed.as_ref() {
                    Some(recipient) => {
                        self.noted(recipient, payload.message, (self.clock)()?)
                            .await
                    }
                    None => payload.message,
                };
                self.publish_pointer_unparked_if_parked(seat, 1).await?;
                match self
                    .revalidate_inbox_observation(seat, identity, observed.as_ref())
                    .await
                {
                    Ok(None) => {}
                    result => {
                        self.queue.retry(job_id, Duration::ZERO).await?;
                        return Ok(NativeInboxPage {
                            claims: Vec::new(),
                            held_reason: result?,
                        });
                    }
                }
                return Ok(NativeInboxPage {
                    claims: vec![InboxClaim {
                        job_id,
                        message,
                        attempt: job.attempt,
                        state: observed
                            .as_ref()
                            .filter(|recipient| {
                                matches!(recipient.harness, Harness::Omp | Harness::Pi)
                            })
                            .map(|_| "running".to_string()),
                        outcome: None,
                        native_consumer: tuple_bound.then(|| identity.clone()),
                    }],
                    held_reason: None,
                });
            }
            drop(native_guard);
            if !wait {
                return Ok(NativeInboxPage::default());
            }
            let Some(subscription) = wake.as_mut() else {
                return Ok(NativeInboxPage::default());
            };
            if native && tokio::time::Instant::now() >= idle_until {
                return Ok(NativeInboxPage::default());
            }
            // F258: no poll. The seat's events wake the wait; a timed change
            // wakes it when due; the backstop bounds everything else. One
            // indexed read, on an empty pass only.
            let timed = native || during_turn.is_some();
            let nap = if timed {
                self.queue
                    .next_claimable_in(&kinds, pass_started)
                    .await?
                    .map_or(CLAIM_WAIT_BACKSTOP, |due| due.min(CLAIM_WAIT_BACKSTOP))
            } else {
                CLAIM_WAIT_BACKSTOP
            };
            // F231: the wait is held time; each pass of the loop above is active.
            let _held = crate::http::route_counts::HeldSpan::start();
            tokio::select! {
                event = subscription.next() => { if event.is_none() { return Ok(NativeInboxPage::default()); } }
                _ = tokio::time::sleep(nap), if timed => {}
                () = tokio::time::sleep_until(idle_until), if native => {
                    return Ok(NativeInboxPage::default());
                }
            }
        }
    }

    /// Inspect the live head first, followed by terminal recovery rows.
    /// Parked bodies never become claims or consumption evidence.
    ///
    /// # Errors
    /// Queue read failures or a corrupt/misdirected persisted delivery payload.
    pub async fn peek_inbox(&self, seat: &SeatId) -> Result<Vec<InboxClaim>> {
        let kinds = [delivery_kind(seat)];
        let mut rows = Vec::new();
        if let Some((job_id, job)) = self.queue.peek(&kinds).await? {
            rows.push(inbox_snapshot(seat, job_id, job, None)?);
        }
        for parked in self.queue.peek_parked(&kinds).await? {
            rows.push(inbox_snapshot(
                seat,
                parked.job_id,
                parked.job,
                Some(parked.outcome),
            )?);
        }
        Ok(rows)
    }

    /// Extend an unconsumed extension body claim without recording ReaderRead.
    ///
    /// # Errors
    /// Non-extension/control/stale claims or queue mutation failures.
    pub async fn heartbeat_inbox(&self, seat: &SeatId, job_id: JobId) -> Result<&'static str> {
        let _native_guard = self.native_lock.lock().await;
        if let Some(state) = self.queue.terminal_delivery_state(job_id, seat).await? {
            self.registry
                .get(seat)
                .await?
                .filter(|recipient| {
                    recipient.tombstoned_at.is_none()
                        && matches!(recipient.harness, Harness::Omp | Harness::Pi)
                })
                .ok_or_else(|| {
                    native_refusal("body claim requires a live extension-stream recipient")
                })?;
            return Ok(state);
        }
        let job = self.extension_body_claim(seat, job_id).await?;
        if !self
            .queue
            .heartbeat_delivery(job_id, seat, job.attempt)
            .await?
        {
            return Err(native_refusal(
                "heartbeat requires the current running body claim",
            ));
        }
        Ok("running")
    }

    /// Fail an extension body that the runtime never consumed, without ReaderRead.
    ///
    /// # Errors
    /// Non-extension/control/stale claims, queue mutation failures, or event commit failures.
    pub async fn fail_inbox(&self, seat: &SeatId, job_id: JobId) -> Result<()> {
        let guard = self.native_lock.clone().lock_owned().await;
        let job = self.extension_body_claim(seat, job_id).await?;
        self.park_running_head(
            seat,
            job_id,
            job.attempt,
            pij_core::ports::ParkingEvidence {
                outcome: DeliveryFailure::HarnessSwallowed,
                reason: "three resend attempts were not consumed by the harness",
                at: (self.clock)()?,
            },
            guard,
            None,
        )
        .await
    }

    /// Operator recovery; authority is re-read only after ordered admission.
    pub(crate) async fn release_inbox_head(
        &self,
        seat: &SeatId,
        job_id: JobId,
        evidence: &str,
        actor: SeatId,
        roles: Arc<crate::http::role::RoleService>,
    ) -> Result<()> {
        let guard = self.native_lock.clone().lock_owned().await;
        let job = self.extension_body_claim(seat, job_id).await?;
        self.park_running_head(
            seat,
            job_id,
            job.attempt,
            pij_core::ports::ParkingEvidence {
                outcome: DeliveryFailure::OperatorReleased,
                reason: evidence,
                at: (self.clock)()?,
            },
            guard,
            Some((actor, roles)),
        )
        .await
    }

    async fn extension_body_claim(&self, seat: &SeatId, job_id: JobId) -> Result<Job> {
        let recipient = self
            .registry
            .get(seat)
            .await?
            .filter(|recipient| {
                recipient.tombstoned_at.is_none()
                    && matches!(recipient.harness, Harness::Omp | Harness::Pi)
            })
            .ok_or_else(|| {
                native_refusal("body claim requires a live extension-stream recipient")
            })?;
        let job = self
            .queue
            .claimed_delivery(job_id)
            .await?
            .ok_or_else(|| native_refusal("body claim requires a running delivery"))?;
        let message: Msg = serde_json::from_str(&job.payload)
            .map_err(|error| native_refusal(format!("invalid delivery payload: {error}")))?;
        if job.serial_key != recipient.id.as_str()
            || message.to != recipient.id
            || message.command.is_some()
        {
            return Err(native_refusal(
                "body claim must name its extension-stream recipient",
            ));
        }
        Ok(job)
    }

    async fn park_running_head(
        &self,
        seat: &SeatId,
        job_id: JobId,
        attempt: u32,
        parking: pij_core::ports::ParkingEvidence<'_>,
        guard: tokio::sync::OwnedMutexGuard<()>,
        operator: Option<(SeatId, Arc<crate::http::role::RoleService>)>,
    ) -> Result<()> {
        pij_core::delivery::require_recovery_authority(self.recovery_authority_shared)?;
        let queue = self.queue.clone();
        let spine = self.event_bus.raw_spine();
        let seat = seat.clone();
        let reason = parking.reason.to_string();
        let outcome = parking.outcome;
        let at = parking.at;
        let registry = self.registry.clone();
        self.event_bus
            .publish_committed_batch(async move {
                let _native_guard = guard;
                if let Some((actor, roles)) = operator {
                    let caller_live = registry
                        .get(&actor)
                        .await?
                        .is_some_and(|caller| caller.tombstoned_at.is_none());
                    let current = registry
                        .get(&seat)
                        .await?
                        .ok_or_else(|| native_refusal("operator recipient no longer exists"))?;
                    let prime = roles.read_role(&actor).await?.as_deref() == Some("prime");
                    if !caller_live
                        || current.tombstoned_at.is_some()
                        || (!prime && current.parent.as_ref() != Some(&actor))
                    {
                        return Err(PijError::GovernanceRefused {
                            code: "E-RS-OWNERSHIP".into(),
                            record: serde_json::json!({
                                "caller":actor,"seat":seat,"parent":current.parent,
                            })
                            .to_string(),
                        });
                    }
                    if !matches!(current.harness, Harness::Omp | Harness::Pi) {
                        return Err(native_refusal(
                            "operator release requires an extension-stream body recipient",
                        ));
                    }
                }
                let evidence = pij_core::ports::ParkingEvidence {
                    outcome,
                    reason: &reason,
                    at,
                };
                let (job, events) = queue
                    .park_delivery(job_id, &seat, attempt, &evidence, spine.as_ref())
                    .await?;
                job.ok_or_else(|| {
                    native_refusal("job is not the named running head or its claim changed")
                })?;
                Ok((events, ()))
            })
            .await?;
        Ok(())
    }

    pub(crate) fn last_read(&self, seat: &SeatId) -> Option<LastRead> {
        self.last_reads
            .lock()
            .expect("last reads")
            .get(seat)
            .cloned()
    }

    pub(crate) async fn acknowledge_cli_read(
        &self,
        seat: &SeatId,
        job_id: JobId,
        identity: &NativeInboxIdentity,
    ) -> Result<DeliveryAck> {
        self.acknowledge_read(seat, job_id, identity, None, true)
            .await
    }

    /// Record `ReaderRead` and return the authority-owned job identity committed.
    ///
    /// # Errors
    /// Queue, clock, or audit publication failures; an id that is not a running delivery claim.
    pub async fn acknowledge_inbox(
        &self,
        seat: &SeatId,
        job_id: JobId,
        identity: &NativeInboxIdentity,
        control_outcome: Option<&ControlOutcome>,
    ) -> Result<DeliveryAck> {
        self.acknowledge_read(seat, job_id, identity, control_outcome, false)
            .await
    }

    async fn acknowledge_read(
        &self,
        seat: &SeatId,
        job_id: JobId,
        identity: &NativeInboxIdentity,
        control_outcome: Option<&ControlOutcome>,
        remember: bool,
    ) -> Result<DeliveryAck> {
        let _native_guard = self.native_lock.lock().await;
        let job = self
            .queue
            .claimed_delivery(job_id)
            .await?
            .ok_or_else(|| PijError::Adapter {
                adapter: "daemon/delivery".into(),
                message: format!("job {} is not a running delivery claim", job_id.0),
            })?;
        let recipient = SeatId::from(job.serial_key);
        if remember && seat != &recipient {
            return Err(native_refusal(
                "inbox acknowledgement must match the reading seat",
            ));
        }
        let payload: ClaimedPayload =
            serde_json::from_str(&job.payload).map_err(|error| PijError::Adapter {
                adapter: "daemon/delivery".into(),
                message: format!("invalid delivery claim: {error}"),
            })?;
        let control = payload.message.command.as_deref();
        if control.is_some() != control_outcome.is_some() {
            return Err(PijError::Adapter {
                adapter: "daemon/delivery".into(),
                message:
                    "command claims require an execution outcome; body claims cannot carry one"
                        .into(),
            });
        }
        if control.is_some() {
            let target = self.registry.get(&recipient).await?;
            if seat != &recipient
                || !target
                    .is_some_and(|target| matches!(target.harness, Harness::Omp | Harness::Pi))
            {
                return Err(PijError::Adapter {
                    adapter: "daemon/delivery".into(),
                    message: "control outcome must name its extension-stream recipient".into(),
                });
            }
        }
        if self
            .inbox_recipient(&recipient, identity)
            .await?
            .is_some_and(|seat| seat.harness == Harness::Copilot || identity.supplied())
        {
            if seat != &recipient {
                return Err(native_refusal(
                    "native acknowledgement seat must match the claimed job recipient",
                ));
            }
            if let Some(reason) =
                native_target_mismatch(payload.native_target_session.as_deref(), identity)
            {
                return Err(native_refusal(reason));
            }
            let message = &payload.message;
            if message.to != recipient
                || job.kind != delivery_kind(&recipient)
                || message.command.is_some()
            {
                return Err(native_refusal(
                    "native acknowledgement does not match a valid body claim",
                ));
            }
        }
        let _delivery_order = self.event_bus.socket_delivery_order.lock().await;
        if let Some(outcome @ ControlOutcome::Refused { reason }) = control_outcome {
            // Refusal is observed before the queue ACK. Persist that terminal
            // answer first so an ambiguous ACK never turns an identical request
            // into a new destructive operation after the runtime becomes armed.
            // F270 (B322-02): it is its sender's answer alone, so it is kept
            // under the sender and id, and the outcome names the sender.
            let receipt = Receipt {
                msg_id: payload.message.msg_id.clone(),
                outcome: DeliveryOutcome::Refused {
                    reason: reason.clone(),
                },
                at: (self.clock)()?,
                cold_check: None,
                warning: None,
            };
            let sender = &payload.message.from;
            self.event_bus
                .publish(Event {
                    seq: None,
                    v: 1,
                    at: receipt.at,
                    kind: CONTROL_REFUSED_KIND.to_string(),
                    seat: Some(recipient.clone()),
                    payload: serde_json::json!({
                        "msg_id": control_refusal_key(sender, &receipt.msg_id),
                        "message_id": receipt.msg_id,
                        "from": sender,
                        "outcome": receipt.outcome,
                        "control_outcome": outcome,
                    })
                    .to_string(),
                })
                .await?;
            publish_outcome_with_control(
                &self.event_bus,
                &recipient,
                &receipt,
                "extension-stream",
                Some(outcome),
                Some(sender),
            )
            .await?;
            self.queue.ack(job_id, Outcome::Done).await?;
            return Ok(DeliveryAck {
                recipient,
                msg_id: payload.message.msg_id,
                origin: DeliveryOrigin::ReaderRead,
            });
        }
        let ack = self
            .queue
            .ack_delivery(job_id, DeliveryOrigin::ReaderRead)
            .await?;
        if remember {
            self.last_reads.lock().expect("last reads").insert(
                seat.clone(),
                LastRead {
                    sender: pij_core::model::Destination {
                        seat: payload.message.from,
                        machine: payload.message.from_machine,
                    },
                    msg_id: payload.message.msg_id,
                },
            );
        }
        drop(_native_guard);
        let at = (self.clock)()?;
        publish_socket_released(&self.event_bus, &ack.recipient, &ack.msg_id, at).await?;
        publish_outcome_with_control(
            &self.event_bus,
            &ack.recipient,
            &Receipt {
                msg_id: ack.msg_id.clone(),
                outcome: DeliveryOutcome::Delivered { origin: ack.origin },
                at,
                cold_check: None,
                warning: None,
            },
            if control.is_some() {
                "extension-stream"
            } else {
                "inbox"
            },
            control_outcome,
            None,
        )
        .await?;
        Ok(ack)
    }

    async fn publish_pointer_unparked_if_parked(
        &self,
        seat: &SeatId,
        messages: usize,
    ) -> Result<()> {
        let latest = self
            .event_bus
            .latest_matching(
                seat,
                &[POINTER_PARKED_EVENT_KIND, POINTER_UNPARKED_EVENT_KIND],
            )
            .await?;
        if latest.as_ref().map(|event| event.kind.as_str()) != Some(POINTER_PARKED_EVENT_KIND) {
            return Ok(());
        }
        let payload = serde_json::to_string(&PointerUnparkedEvent {
            reason: "reader-read",
            messages,
        })
        .map_err(|error| PijError::Adapter {
            adapter: "daemon/delivery".to_string(),
            message: format!("could not encode pointer unparked event for {seat}: {error}"),
        })?;
        self.event_bus
            .publish(Event {
                seq: None,
                v: 1,
                at: (self.clock)()?,
                kind: POINTER_UNPARKED_EVENT_KIND.to_string(),
                seat: Some(seat.clone()),
                payload,
            })
            .await?;
        Ok(())
    }

    pub(crate) fn next_message_id(&self) -> String {
        let sequence = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{:016x}-{sequence:016x}", self.id_prefix)
    }

    /// Publish the recipient-facing turn: `{msg_id, from, body}`, keyed to the
    /// RECIPIENT's seat so a client filters the one stream by its own id.
    async fn publish_pushed(&self, msg: &Msg, at: u64) -> Result<()> {
        let payload = serde_json::to_string(&PushedEvent {
            msg_id: &msg.msg_id,
            from: &msg.from,
            from_machine: msg.from_machine.as_deref(),
            body: &msg.body,
            in_reply_to: msg.in_reply_to.as_deref(),
            command: msg.command.as_deref(),
        })
        .map_err(|error| PijError::Adapter {
            adapter: "daemon/delivery".to_string(),
            message: format!("could not encode pushed turn {}: {error}", msg.msg_id),
        })?;
        self.event_bus
            .publish(Event {
                seq: None,
                v: 1,
                at,
                kind: PUSHED_EVENT_KIND.to_string(),
                seat: Some(msg.to.clone()),
                payload,
            })
            .await?;
        Ok(())
    }

    async fn publish_outcome(&self, seat: &SeatId, receipt: &Receipt) -> Result<()> {
        publish_delivery_outcome(&self.event_bus, seat, receipt, self.transport.name()).await
    }
}

fn inbox_snapshot(
    seat: &SeatId,
    job_id: JobId,
    job: Job,
    outcome: Option<DeliveryFailure>,
) -> Result<InboxClaim> {
    let message: Msg = serde_json::from_str(&job.payload)
        .map_err(|error| native_refusal(format!("invalid delivery payload: {error}")))?;
    if &message.to != seat || job.serial_key != seat.as_str() {
        return Err(native_refusal(format!(
            "inbox row for {} (serial {}) does not belong to {seat}",
            message.to, job.serial_key,
        )));
    }
    Ok(InboxClaim {
        job_id,
        message,
        attempt: job.attempt,
        state: outcome.map(|_| "failed".into()),
        outcome,
        native_consumer: None,
    })
}

pub(crate) async fn publish_delivery_outcome(
    event_bus: &EventBus,
    seat: &SeatId,
    receipt: &Receipt,
    transport: &str,
) -> Result<()> {
    publish_outcome_with_control(event_bus, seat, receipt, transport, None, None).await
}

async fn publish_outcome_with_control(
    event_bus: &EventBus,
    seat: &SeatId,
    receipt: &Receipt,
    transport: &str,
    control_outcome: Option<&ControlOutcome>,
    from: Option<&SeatId>,
) -> Result<()> {
    let transport = match &receipt.outcome {
        DeliveryOutcome::Delivered {
            origin: DeliveryOrigin::TypedToPane,
        } => "tmux",
        DeliveryOutcome::Delivered {
            origin: DeliveryOrigin::CodexSocket,
        } => "codex-socket",
        _ => transport,
    };
    let payload = serde_json::to_string(&OutcomeEvent {
        msg_id: &receipt.msg_id,
        warning: receipt.warning.as_deref(),
        outcome: &receipt.outcome,
        transport,
        control_outcome,
        from,
    })
    .map_err(|error| PijError::Adapter {
        adapter: "daemon/delivery".to_string(),
        message: format!("could not encode receipt {}: {error}", receipt.msg_id),
    })?;
    event_bus
        .publish(Event {
            seq: None,
            v: 1,
            at: receipt.at,
            kind: OUTCOME_EVENT_KIND.to_string(),
            seat: Some(seat.clone()),
            payload,
        })
        .await?;
    Ok(())
}

/// Append the rendered FYI block to a delivery payload's body. A body-less
/// payload is a warm flush (plan 159): the block is the whole message.
fn attach_fyi_block(
    payload: &str,
    fyis: &[HeldFyi],
    claimed_at_ms: u64,
    utc_offset_minutes: i32,
) -> Result<String> {
    let invalid = |error: String| PijError::Adapter {
        adapter: "daemon/fyi".into(),
        message: format!("cannot attach FYIs to the delivery payload: {error}"),
    };
    let mut payload: serde_json::Value =
        serde_json::from_str(payload).map_err(|error| invalid(error.to_string()))?;
    let body = payload["body"]
        .as_str()
        .ok_or_else(|| invalid("no body".to_string()))?;
    let body = if body.is_empty() {
        render_block(fyis, Lead::Flush, claimed_at_ms, utc_offset_minutes)
    } else {
        append_block(
            body,
            &render_block(fyis, Lead::Also, claimed_at_ms, utc_offset_minutes),
        )
    };
    payload["body"] = serde_json::Value::String(body);
    serde_json::to_string(&payload).map_err(|error| invalid(error.to_string()))
}

/// The daemon's local UTC offset for FYI clock times. UTC when it can't be read.
fn local_utc_offset() -> i32 {
    pij_harnesses::proc::local_utc_offset_minutes().unwrap_or(0)
}

/// Persist every deferred attempt and its sampled held event in one transaction
/// before publishing. This is diagnostic only; callers retain their retry policy.
pub(crate) async fn publish_delivery_held(
    queue: &Arc<dyn Queue>,
    event_bus: &Arc<EventBus>,
    job_id: JobId,
    reason: &str,
    draft_sha: Option<&str>,
    at: u64,
) -> Result<()> {
    let queue = Arc::clone(queue);
    let spine = event_bus.raw_spine();
    let reason = reason.to_string();
    let draft_sha = draft_sha.map(str::to_string);
    event_bus
        .publish_committed_batch(async move {
            let events = queue
                .record_delivery_deferral(job_id, &reason, draft_sha.as_deref(), at, spine.as_ref())
                .await?;
            Ok((events, ()))
        })
        .await
}

/// Close an outstanding hold only after delivery and authority acknowledgement succeed.
pub(crate) async fn publish_socket_released(
    event_bus: &EventBus,
    seat: &SeatId,
    msg_id: &str,
    at: u64,
) -> Result<()> {
    let Some(held) = event_bus
        .latest_matching_message(seat, "delivery.held", msg_id)
        .await?
    else {
        return Ok(());
    };
    let released = event_bus
        .latest_matching_message(seat, "delivery.released", msg_id)
        .await?;
    if released.is_some_and(|released| released.seq >= held.seq) {
        return Ok(());
    }
    let payload = serde_json::to_string(&ReleasedEvent {
        msg_id: msg_id.to_string(),
        seat: seat.clone(),
        at_ms: at,
    })
    .map_err(|error| PijError::Adapter {
        adapter: "daemon/delivery".to_string(),
        message: format!("could not encode socket release {msg_id}: {error}"),
    })?;
    event_bus
        .publish(Event {
            seq: None,
            v: 1,
            at,
            kind: "delivery.released".to_string(),
            seat: Some(seat.clone()),
            payload,
        })
        .await?;
    Ok(())
}

#[derive(Serialize)]
struct DeliveryPayload<'a> {
    #[serde(flatten)]
    message: &'a Msg,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_target_session: Option<&'a str>,
}

#[derive(Deserialize)]
struct ClaimedPayload {
    #[serde(flatten)]
    message: Msg,
    #[serde(default)]
    native_target_session: Option<String>,
}

fn native_target_mismatch(target: Option<&str>, identity: &NativeInboxIdentity) -> Option<String> {
    target.filter(|target| Some(*target) != identity.native_session.as_deref()).map(|target| format!(
        "native-target-session:{target}; resume that native session or use a new seat and intentionally reissue the message"
    ))
}

/// The queue kind `msg` belongs on: a Copilot control on [`control_kind`],
/// everything else on the recipient's delivery kind.
pub(crate) fn queue_kind(msg: &Msg, harness: Option<Harness>) -> String {
    if harness == Some(Harness::Copilot) && msg.command.is_some() {
        control_kind(&msg.to)
    } else {
        delivery_kind(&msg.to)
    }
}

fn delivery_job(msg: &Msg, recipient: Option<&SeatDescriptor>) -> Result<Job> {
    let native_target_session = recipient
        .filter(|seat| {
            (seat.harness == Harness::Copilot && seat.native_extension_delivery)
                || paneless_pull(seat)
        })
        .and_then(|seat| seat.harness_session.as_deref());
    let payload = serde_json::to_string(&DeliveryPayload {
        message: msg,
        native_target_session,
    })
    .map_err(|error| PijError::Adapter {
        adapter: "daemon/delivery".to_string(),
        message: format!("could not encode message {}: {error}", msg.msg_id),
    })?;
    Ok(Job {
        kind: queue_kind(msg, recipient.map(|seat| seat.harness)),
        serial_key: msg.to.0.clone(),
        payload,
        dedupe_key: msg.msg_id.clone(),
        dedupe_origin: msg.from_machine.clone(),
        attempt: 0,
    })
}

#[derive(Serialize)]
struct PushedEvent<'a> {
    msg_id: &'a str,
    from: &'a SeatId,
    /// The sender's machine, when it is not this one. Without it a recipient can
    /// see that a stranger spoke and cannot answer: the reply would route locally
    /// to a seat name that means someone else here (u-federation).
    #[serde(skip_serializing_if = "Option::is_none")]
    from_machine: Option<&'a str>,
    body: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    in_reply_to: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<&'a str>,
}

#[derive(Serialize)]
struct OutcomeEvent<'a> {
    msg_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<&'a str>,
    outcome: &'a DeliveryOutcome,
    transport: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    control_outcome: Option<&'a ControlOutcome>,
    /// A refused control's sender (F270, B322-02): its refusal is that
    /// sender's alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<&'a SeatId>,
}

/// F270 (B322-02): a refused control, on the target seat, keyed by
/// [`control_refusal_key`] so a replay seeks its own sender's refusal.
pub(crate) const CONTROL_REFUSED_KIND: &str = "delivery.control-refused";

/// The sender and id of a refused control, length-prefixed so no seat and id
/// pair can spell another's key.
fn control_refusal_key(from: &SeatId, msg_id: &str) -> String {
    format!("{}:{}:{msg_id}", from.as_str().len(), from.as_str())
}

/// Where a message came from, which decides whether it may reach a transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
    /// A client on this machine. Routed normally.
    Local,
    /// Caller-authorized control, including a self-target.
    Control,
    /// Forwarded by a peer daemon. New messages queue; live duplicates collapse,
    /// and delivered duplicates replay the destination's durable observation.
    Forwarded,
}

/// The audit word for an outcome — and for a delivery, the ORIGIN travels with
/// it (erratum-23b). An audit line that says only "delivered" re-creates the
/// ambiguity the origin exists to remove, so the two are never separated here.
fn outcome_name(outcome: &DeliveryOutcome) -> &'static str {
    match outcome {
        DeliveryOutcome::Delivered {
            origin: DeliveryOrigin::TypedToPane,
        } => "delivered:typed-to-pane",
        DeliveryOutcome::Delivered {
            origin: DeliveryOrigin::CodexSocket,
        } => "delivered:codex-socket",
        DeliveryOutcome::Delivered {
            origin: DeliveryOrigin::InjectedToTransport,
        } => "delivered:injected-to-transport",
        DeliveryOutcome::Delivered {
            origin: DeliveryOrigin::VerifiedArrival,
        } => "delivered:verified-arrival",
        DeliveryOutcome::Delivered {
            origin: DeliveryOrigin::ReaderRead,
        } => "delivered:reader-read",
        DeliveryOutcome::Queued { .. } => "queued",
        DeliveryOutcome::Held { .. } => "held",
        DeliveryOutcome::Refused { .. } => "refused",
    }
}

#[derive(Serialize)]
struct PointerUnparkedEvent {
    reason: &'static str,
    messages: usize,
}

fn system_time_ms() -> Result<u64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| PijError::Adapter {
            adapter: "daemon/delivery".to_string(),
            message: format!("system clock is before the Unix epoch: {error}"),
        })?
        .as_millis();
    u64::try_from(millis).map_err(|_| PijError::Adapter {
        adapter: "daemon/delivery".to_string(),
        message: "system time does not fit in the event timestamp".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use pij_core::delivery::{MAX_TYPED_FRAME_BYTES, control_kind, delivery_kind};
    use pij_core::error::PijError;
    use pij_core::events::EventFilter;
    use pij_core::framing::frame_message;
    use pij_core::model::{
        DeliveryOrigin, DeliveryOutcome, Event, Harness, Msg, ProcIdentity, SeatDescriptor, SeatId,
        SemanticState, Seq, SystemState,
    };
    use pij_core::model::{Pane, PaneProcess};
    use pij_core::ports::{
        DeliveryEnqueue, LaunchCommand, Queue, Registry, Spine, StagedSubmit, TmuxPort, Transport,
    };
    use pij_harnesses::InteractionGate;
    use pij_testkit::fakes::{
        CountingSpine, FakeLiveness, FakeQueue, FakeRegistry, FakeSpine, FakeTmux, FakeTransport,
    };
    use serde_json::Value;
    use tokio::sync::Notify;
    use tokio_stream::StreamExt;

    use super::{
        CLAIM_WAIT_BACKSTOP, DeliveryService, DeliverySources, NativeInboxIdentity,
        OUTCOME_EVENT_KIND, PUSHED_EVENT_KIND, TURN_WAIT_HOLD, delivery_job,
    };
    use crate::events::EventBus;
    use crate::pointer::{POINTER_PARKED_EVENT_KIND, POINTER_UNPARKED_EVENT_KIND};

    const INBOX_CLAIM_WIRE: &str = include_str!("../../tests/fixtures/inbox-claim.wire.json");
    fn body_for_frame_size(from: &SeatId, bytes: usize) -> String {
        let overhead = frame_message(from, None, "").len();
        assert!(bytes >= overhead);
        "x".repeat(bytes - overhead)
    }

    /// Suspend one exact capture, before or after the durable queue claim.
    struct BlockingCapture {
        inner: Arc<FakeTmux>,
        block_at: usize,
        captures: AtomicUsize,
        entered: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl TmuxPort for BlockingCapture {
        async fn list_panes(&self) -> pij_core::error::Result<Vec<Pane>> {
            self.inner.list_panes().await
        }
        async fn pane_process(&self, pane: &str) -> pij_core::error::Result<Option<PaneProcess>> {
            self.inner.pane_process(pane).await
        }
        async fn acquire_submit(&self, pane: &str) -> pij_core::error::Result<StagedSubmit> {
            self.inner.acquire_submit(pane).await
        }
        async fn stage_submit(
            &self,
            staged: &mut StagedSubmit,
            text: &str,
        ) -> pij_core::error::Result<()> {
            self.inner.stage_submit(staged, text).await
        }
        async fn commit_submit(&self, staged: &StagedSubmit) -> pij_core::error::Result<()> {
            self.inner.commit_submit(staged).await
        }
        async fn abort_submit(&self, staged: &StagedSubmit) -> pij_core::error::Result<()> {
            self.inner.abort_submit(staged).await
        }
        async fn clear_staged_leftover(
            &self,
            staged: &StagedSubmit,
            text: &str,
            observed: &str,
        ) -> pij_core::error::Result<()> {
            self.inner
                .clear_staged_leftover(staged, text, observed)
                .await
        }
        async fn submit(&self, pane: &str, text: &str) -> pij_core::error::Result<()> {
            self.inner.submit(pane, text).await
        }
        async fn send_keys(&self, pane: &str, keys: &str) -> pij_core::error::Result<()> {
            self.inner.send_keys(pane, keys).await
        }
        async fn capture(&self, pane: &str, lines: u32) -> pij_core::error::Result<String> {
            if self.captures.fetch_add(1, Ordering::SeqCst) + 1 == self.block_at {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.capture(pane, lines).await
        }
        async fn attach_pane_tap(
            &self,
            pane: &str,
            sink: &Path,
        ) -> pij_core::error::Result<pij_core::ports::TapAttach> {
            self.inner.attach_pane_tap(pane, sink).await
        }
        async fn pane_tap_sink(&self, pane: &str) -> pij_core::error::Result<Option<PathBuf>> {
            self.inner.pane_tap_sink(pane).await
        }
        async fn drain_pane_tap(&self, pane: &str) -> pij_core::error::Result<Vec<u8>> {
            self.inner.drain_pane_tap(pane).await
        }
        async fn sweep_orphan_taps(&self) -> pij_core::error::Result<pij_core::ports::TapSweep> {
            self.inner.sweep_orphan_taps().await
        }
        async fn detach_pane_taps(&self, panes: &[String]) -> Vec<pij_core::error::Result<()>> {
            self.inner.detach_pane_taps(panes).await
        }
        async fn kill(&self, pane: &str) -> pij_core::error::Result<()> {
            self.inner.kill(pane).await
        }
        async fn new_window(
            &self,
            session: &str,
            name: &str,
            cwd: &str,
            command: Option<&LaunchCommand>,
        ) -> pij_core::error::Result<Pane> {
            self.inner.new_window(session, name, cwd, command).await
        }
        async fn user_typing(&self, pane: &str) -> pij_core::error::Result<bool> {
            self.inner.user_typing(pane).await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_native_typing_snapshot_allows_unrelated_ack_and_revalidates_owner() {
        for claimed in [false, true] {
            // Observation owns no queue row, including while another reader
            // ACKs or reclaims the exact job during the slow pane capture.
            for change in 0..if claimed { 8 } else { 6 } {
                let mut fixture = fixture_with_gate(
                    FakeTransport::unreachable(),
                    FakeTmux::new().with_clear_composer("%137"),
                );
                let observer = Arc::new(BlockingCapture {
                    inner: fixture.tmux.clone(),
                    block_at: 1,
                    captures: AtomicUsize::new(0),
                    entered: Notify::new(),
                    release: Notify::new(),
                });
                fixture.interaction = Arc::new(InteractionGate::new(observer.clone()));
                fixture.service = Arc::new(
                    DeliveryService::new(
                        fixture.registry.clone(),
                        fixture.queue.clone(),
                        fixture.transport.clone(),
                        fixture.interaction.clone(),
                        Arc::new(EventBus::new(fixture.spine.clone(), 16).expect("bus")),
                    )
                    .expect("delivery"),
                );
                let mut recipient = bound("pij-native");
                recipient.harness = Harness::Copilot;
                recipient.pane = Some("%137".to_string());
                recipient.harness_session = Some("native-session".to_string());
                recipient.native_extension_delivery = true;
                let identity = NativeInboxIdentity {
                    native_session: recipient.harness_session.clone(),
                    pid: Some(7),
                    proc_start: Some(11),
                };
                register(&fixture, recipient.clone()).await;
                fixture
                    .service
                    .send("pij-peer".into(), recipient.id.clone(), "native body")
                    .await
                    .expect("enqueue native");
                let (job_id, _) = fixture
                    .queue
                    .peek(&[delivery_kind(&recipient.id)])
                    .await
                    .expect("queue")
                    .expect("native body");
                if claimed {
                    let page = fixture
                        .service
                        .claim_native_inbox(&recipient.id, false, &identity)
                        .await
                        .expect("claim never waits for the sensor");
                    assert_eq!(page.claims[0].job_id, job_id);
                }
                let pending =
                    fixture
                        .service
                        .native_typing_snapshot(&recipient.id, &identity, 60_000);
                tokio::pin!(pending);
                tokio::select! {
                    _ = observer.entered.notified() => {}
                    result = &mut pending => panic!("capture did not block: {result:?}"),
                }
                for harness in [Harness::Omp, Harness::Pi] {
                    let reader = SeatDescriptor::new(
                        format!("pij-{}", harness.as_str()),
                        harness,
                        "/isolated/reader",
                    );
                    register(&fixture, reader.clone()).await;
                    fixture
                        .service
                        .send("pij-peer".into(), reader.id.clone(), "unrelated")
                        .await
                        .expect("enqueue reader");
                    tokio::time::timeout(Duration::from_secs(1), async {
                        let claims = fixture
                            .service
                            .claim_inbox(&reader.id, false)
                            .await
                            .expect("unrelated claim");
                        assert_eq!(claims.len(), 1);
                        fixture
                            .service
                            .acknowledge_inbox(
                                &reader.id,
                                claims[0].job_id,
                                &Default::default(),
                                None,
                            )
                            .await
                            .expect("unrelated ack");
                    })
                    .await
                    .expect("unrelated reader progresses while native consent is blocked");
                }
                {
                    let _guard = fixture.service.native_lock.lock().await;
                    match change {
                        0 | 6 | 7 => {}
                        1 => recipient.semantic_state = Some(SemanticState::Hold),
                        2 => recipient.native_extension_delivery = false,
                        3 => recipient.proc.as_mut().expect("native proc").proc_start += 1,
                        4 => recipient.pane = Some("%replacement".to_string()),
                        5 => recipient.harness_session = Some("replacement-session".to_string()),
                        _ => unreachable!(),
                    }
                    fixture
                        .registry
                        .put(recipient.clone())
                        .await
                        .expect("lifecycle mutation");
                }
                if change == 6 {
                    fixture
                        .service
                        .acknowledge_inbox(&recipient.id, job_id, &identity, None)
                        .await
                        .expect("current tuple may acknowledge");
                }
                if change == 7 {
                    // Requeue advances the same attempt field as lease expiry.
                    fixture
                        .queue
                        .retry(job_id, Duration::ZERO)
                        .await
                        .expect("release old attempt");
                    let next = fixture
                        .service
                        .claim_native_inbox(&recipient.id, false, &identity)
                        .await
                        .expect("new consumer claims next attempt");
                    assert_eq!(next.claims[0].job_id, job_id);
                }
                let pending_before = fixture
                    .queue
                    .peek(&[delivery_kind(&recipient.id)])
                    .await
                    .unwrap();
                let running_before = fixture.queue.claimed_delivery(job_id).await.unwrap();
                observer.release.notify_one();
                let result = pending.await;
                match change {
                    2 | 3 | 5 => assert!(result.is_err(), "changed owner must refuse: {change}"),
                    4 => assert!(matches!(
                        result.unwrap().observation,
                        super::NativeTypingObservation::Unavailable { .. }
                    )),
                    _ => {
                        let snapshot = result.unwrap();
                        assert_eq!(snapshot.native_consumer, identity);
                        assert!(matches!(
                            snapshot.observation,
                            super::NativeTypingObservation::Observed {
                                retry_after_ms: 0,
                                ..
                            }
                        ));
                    }
                }
                assert_eq!(
                    fixture
                        .queue
                        .peek(&[delivery_kind(&recipient.id)])
                        .await
                        .unwrap(),
                    pending_before
                );
                assert_eq!(
                    fixture.queue.claimed_delivery(job_id).await.unwrap(),
                    running_before,
                    "a sensor may not mutate the old or successor attempt"
                );
                if change == 1 {
                    let page = fixture
                        .service
                        .claim_native_inbox(&recipient.id, false, &identity)
                        .await
                        .unwrap();
                    assert_eq!(page.held_reason, None);
                    if claimed {
                        assert!(
                            page.claims.is_empty(),
                            "the existing claim still owns the job"
                        );
                    } else {
                        assert_eq!(page.claims.len(), 1);
                        assert_eq!(page.claims[0].job_id, job_id);
                    }
                }
                assert_eq!(observer.captures.load(Ordering::SeqCst), 1);
            }
        }
    }

    struct Fixture {
        service: Arc<DeliveryService>,
        registry: Arc<FakeRegistry>,
        queue: Arc<FakeQueue>,
        spine: Arc<FakeSpine>,
        transport: Arc<FakeTransport>,
        interaction: Arc<InteractionGate>,
        tmux: Arc<FakeTmux>,
    }

    fn fixture(transport: FakeTransport) -> Fixture {
        fixture_with_gate(transport, FakeTmux::new())
    }

    #[tokio::test]
    async fn inbox_unpark_reads_one_bounded_latest_fact_not_the_whole_spine() {
        let registry = Arc::new(FakeRegistry::new());
        let recipient = SeatId::from("pij-bounded-reader");
        registry
            .put(SeatDescriptor::new(
                recipient.clone(),
                Harness::Omp,
                "/abs/tree",
            ))
            .await
            .expect("register reader");
        let queue = Arc::new(FakeQueue::new(1_024).expect("queue"));
        let spine = Arc::new(CountingSpine::failing_on_tail());
        let bus =
            Arc::new(EventBus::new(Arc::clone(&spine) as Arc<dyn Spine>, 16).expect("event bus"));
        for index in 0..1_000_u64 {
            bus.publish(Event {
                seq: None,
                v: 1,
                at: index,
                kind: "unrelated".to_string(),
                seat: Some(SeatId::from(format!("pij-other-{index}"))),
                payload: String::new(),
            })
            .await
            .expect("seed unrelated event");
        }
        bus.publish(Event {
            seq: None,
            v: 1,
            at: 1_001,
            kind: POINTER_PARKED_EVENT_KIND.to_string(),
            seat: Some(recipient.clone()),
            payload: serde_json::json!({"announcements":3,"reason":"announcement-limit"})
                .to_string(),
        })
        .await
        .expect("seed parked fact");
        let msg = Msg {
            from: SeatId::from("pij-sender"),
            to: recipient.clone(),
            body: "bounded read".to_string(),
            msg_id: "bounded-read-1".to_string(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };
        queue
            .enqueue(delivery_job(&msg, None).expect("delivery job"))
            .await
            .expect("enqueue mail");
        let transport = Arc::new(FakeTransport::unreachable());
        let tmux = Arc::new(FakeTmux::new());
        let interaction = Arc::new(InteractionGate::new(Arc::clone(&tmux) as Arc<dyn TmuxPort>));
        let service = DeliveryService::with_sources(
            Arc::clone(&registry) as Arc<dyn Registry>,
            Arc::clone(&queue) as Arc<dyn Queue>,
            transport,
            interaction,
            bus,
            DeliverySources {
                id_prefix: 1,
                clock: Arc::new(|| Ok(1_002)),
            },
        );

        let claims = service
            .claim_inbox(&recipient, false)
            .await
            .expect("bounded unpark lookup");
        assert_eq!(claims.len(), 1);
        assert_eq!(spine.latest_calls(), 1);
        assert_eq!(spine.tail_calls(), 0);
        assert!(
            spine
                .recorded_for(&recipient)
                .iter()
                .any(|event| event.kind == POINTER_UNPARKED_EVENT_KIND),
            "claim, without acknowledgement, visibly unparks"
        );
    }
    #[tokio::test]
    async fn peek_inbox_preserves_delivery_and_rejects_misdirected_payloads() {
        let fixture = fixture(FakeTransport::unreachable());
        let recipient = SeatId::from("pij-peek-reader");
        let message = Msg {
            from: SeatId::from("pij-sender"),
            to: recipient.clone(),
            body: "observe only".to_string(),
            msg_id: "peek-1".to_string(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };
        fixture
            .queue
            .enqueue(delivery_job(&message, None).expect("delivery job"))
            .await
            .expect("enqueue message");

        let peeked = fixture
            .service
            .peek_inbox(&recipient)
            .await
            .expect("peek message");
        assert_eq!(peeked.len(), 1);
        assert_eq!(peeked[0].message, message);
        assert!(
            fixture.queue.acked().is_empty(),
            "peek mutates no queue row"
        );
        let claimed = fixture
            .service
            .claim_inbox(&recipient, false)
            .await
            .expect("message remains claimable");
        assert_eq!(claimed[0].message, message);

        let wrong_recipient = SeatId::from("pij-wrong-reader");
        let misdirected = Msg {
            to: recipient.clone(),
            msg_id: "peek-2".to_string(),
            ..message
        };
        let mut wrong_kind = delivery_job(&misdirected, None).expect("delivery job");
        wrong_kind.kind = delivery_kind(&wrong_recipient);
        fixture
            .queue
            .enqueue(wrong_kind)
            .await
            .expect("enqueue misdirected message");
        let live_before = fixture.queue.live_len();
        let error = fixture
            .service
            .peek_inbox(&wrong_recipient)
            .await
            .expect_err("misdirected payload must refuse");
        assert!(error.to_string().contains(recipient.as_str()), "{error}");
        assert_eq!(
            fixture.queue.live_len(),
            live_before,
            "refusal leaves rows untouched"
        );
    }

    fn fixture_with_gate(transport: FakeTransport, tmux: FakeTmux) -> Fixture {
        fixture_with_gate_and_idle(transport, tmux, Duration::from_millis(60_000))
    }

    fn fixture_with_gate_and_idle(
        transport: FakeTransport,
        tmux: FakeTmux,
        idle: Duration,
    ) -> Fixture {
        let registry = Arc::new(FakeRegistry::new());
        let queue = Arc::new(FakeQueue::new(1_024).expect("valid fake queue policy"));
        let spine = Arc::new(FakeSpine::new());
        let transport = Arc::new(transport);
        let tmux = Arc::new(tmux);
        let interaction = Arc::new(InteractionGate::with_idle_window(
            Arc::clone(&tmux) as Arc<dyn TmuxPort>,
            idle,
        ));
        let bus =
            Arc::new(EventBus::new(Arc::clone(&spine) as Arc<dyn Spine>, 16).expect("event bus"));
        let service = Arc::new(DeliveryService::with_sources(
            Arc::clone(&registry) as Arc<dyn Registry>,
            Arc::clone(&queue) as Arc<dyn Queue>,
            Arc::clone(&transport) as Arc<dyn pij_core::ports::Transport>,
            Arc::clone(&interaction),
            bus,
            DeliverySources {
                id_prefix: 0xfeed,
                clock: Arc::new(|| Ok(1_234)),
            },
        ));
        Fixture {
            service,
            registry,
            queue,
            spine,
            transport,
            interaction,
            tmux,
        }
    }

    fn bound(id: &str) -> SeatDescriptor {
        let mut seat = SeatDescriptor::new(id, Harness::Claude, "/abs/tree");
        seat.proc = Some(ProcIdentity {
            pid: 7,
            proc_start: 11,
        });
        seat
    }

    fn queued_outcome(reason: &str, next_retry_at: u64) -> DeliveryOutcome {
        DeliveryOutcome::Queued {
            reason: Some(reason.to_string()),
            next_retry_at: Some(next_retry_at),
            draft_sha: None,
        }
    }

    fn queued_draft_outcome(next_retry_at: u64) -> DeliveryOutcome {
        DeliveryOutcome::Queued {
            reason: Some("human-typing".to_string()),
            next_retry_at: Some(next_retry_at),
            draft_sha: Some("2cf24dba5fb0".to_string()),
        }
    }

    async fn register(fixture: &Fixture, seat: SeatDescriptor) {
        fixture.registry.put(seat).await.expect("register seat");
    }

    #[tokio::test]
    async fn command_claim_cannot_be_acked_without_execution_outcome() {
        let fixture = fixture(FakeTransport::unreachable());
        let mut recipient = bound("pij-control-reader");
        recipient.harness = Harness::Omp;
        recipient.pane = Some("%control".into());
        register(&fixture, recipient.clone()).await;
        fixture
            .service
            .accept(Msg {
                from: "pij-sender".into(),
                to: recipient.id.clone(),
                body: String::new(),
                msg_id: "control-without-outcome".into(),
                from_machine: None,
                in_reply_to: None,
                command: Some("compact".into()),
            })
            .await
            .expect("queued control");
        let claims = fixture
            .service
            .claim_inbox(&recipient.id, false)
            .await
            .expect("claim");
        assert_eq!(claims[0].message.command.as_deref(), Some("compact"));
        let result = fixture
            .service
            .acknowledge_inbox(&recipient.id, claims[0].job_id, &Default::default(), None)
            .await;
        assert!(result.is_err(), "decoding a command is not executing it");
        assert!(fixture.queue.acked().is_empty());
    }

    #[tokio::test]
    async fn command_execution_ack_records_extension_outcome_and_self_target() {
        use pij_core::control::ControlOutcome;
        for harness in [Harness::Omp, Harness::Pi] {
            for outcome in [
                ControlOutcome::Executed,
                ControlOutcome::Refused {
                    reason: "runtime unavailable".into(),
                },
            ] {
                let fixture = fixture(FakeTransport::reachable());
                let mut recipient = bound("pij-self-control");
                recipient.harness = harness;
                recipient.pane = Some("%control".into());
                register(&fixture, recipient.clone()).await;
                fixture
                    .service
                    .accept_control(Msg {
                        from: recipient.id.clone(),
                        to: recipient.id.clone(),
                        body: String::new(),
                        msg_id: "self-control".into(),
                        from_machine: None,
                        in_reply_to: None,
                        command: Some("compact".into()),
                    })
                    .await
                    .expect("self control accepted");
                let claims = fixture
                    .service
                    .claim_inbox(&recipient.id, false)
                    .await
                    .expect("claim");
                let id = claims[0].job_id;
                fixture
                    .service
                    .acknowledge_inbox(&recipient.id, id, &Default::default(), Some(&outcome))
                    .await
                    .expect("ack");
                assert_eq!(
                    fixture.queue.acked(),
                    [(id, pij_core::model::Outcome::Done)]
                );
                assert!(
                    fixture.transport.calls().is_empty(),
                    "extension does not use pane/socket transport"
                );
                let events = fixture
                    .spine
                    .tail(Some(&recipient.id), Seq(0))
                    .await
                    .expect("events");
                let pushed: Value = serde_json::from_str(&events[0].payload).expect("pushed");
                assert_eq!(pushed["command"], "compact");
                let event = events.last().expect("outcome event");
                assert_eq!(event.kind, "delivery.outcome");
                let payload: Value = serde_json::from_str(&event.payload).expect("outcome");
                assert_eq!(payload["transport"], "extension-stream");
                assert_eq!(
                    payload["control_outcome"],
                    serde_json::to_value(&outcome).expect("outcome json")
                );
                assert_eq!(
                    payload["outcome"]["outcome"],
                    if matches!(outcome, ControlOutcome::Executed) {
                        "delivered"
                    } else {
                        "refused"
                    }
                );
            }
        }
    }

    #[tokio::test]
    async fn refused_control_id_replays_refusal_without_executing_again() {
        let fixture = fixture(FakeTransport::unreachable());
        let mut recipient = bound("pij-refused-control");
        recipient.harness = Harness::Omp;
        recipient.pane = Some("%control".into());
        register(&fixture, recipient.clone()).await;
        let msg = Msg {
            from: recipient.id.clone(),
            to: recipient.id.clone(),
            body: String::new(),
            msg_id: "refused-once".into(),
            from_machine: None,
            in_reply_to: None,
            command: Some("new".into()),
        };
        fixture
            .service
            .accept_control(msg.clone())
            .await
            .expect("admission");
        let claims = fixture
            .service
            .claim_inbox(&recipient.id, false)
            .await
            .expect("claim");
        fixture
            .service
            .acknowledge_inbox(
                &recipient.id,
                claims[0].job_id,
                &Default::default(),
                Some(&pij_core::control::ControlOutcome::Refused {
                    reason: "not armed".into(),
                }),
            )
            .await
            .expect("refusal ack");
        let replay = fixture.service.accept_control(msg).await.expect("replay");
        assert_eq!(
            replay.outcome,
            DeliveryOutcome::Refused {
                reason: "not armed".into()
            }
        );
        assert!(
            fixture
                .service
                .claim_inbox(&recipient.id, false)
                .await
                .expect("no replay claim")
                .is_empty()
        );
    }

    /// F270 (B322-02): a refused control is its sender's answer alone. The
    /// target's own control is refused; its parent's control under the same
    /// id is a new request, queued and executed; the target's retry still
    /// replays its refusal.
    #[tokio::test]
    async fn a_refused_control_never_answers_another_senders_same_id() {
        use pij_core::control::ControlOutcome;
        let fixture = fixture(FakeTransport::unreachable());
        let mut recipient = bound("pij-refused-control");
        recipient.harness = Harness::Omp;
        recipient.pane = Some("%control".into());
        register(&fixture, recipient.clone()).await;
        let control = |from: &SeatId| Msg {
            from: from.clone(),
            to: recipient.id.clone(),
            body: String::new(),
            msg_id: "same-control-id".into(),
            from_machine: None,
            in_reply_to: None,
            command: Some("new".into()),
        };
        let parent = SeatId::from("pij-parent");
        let refused = ControlOutcome::Refused {
            reason: "not armed".into(),
        };
        fixture
            .service
            .accept_control(control(&recipient.id))
            .await
            .expect("own control");
        let claims = fixture
            .service
            .claim_inbox(&recipient.id, false)
            .await
            .expect("claim");
        fixture
            .service
            .acknowledge_inbox(
                &recipient.id,
                claims[0].job_id,
                &Default::default(),
                Some(&refused),
            )
            .await
            .expect("refusal ack");

        let theirs = fixture
            .service
            .accept_control(control(&parent))
            .await
            .expect("parent control");
        assert!(
            !matches!(theirs.outcome, DeliveryOutcome::Refused { .. }),
            "the parent's control is not the target's refusal: {theirs:?}"
        );
        let claims = fixture
            .service
            .claim_inbox(&recipient.id, false)
            .await
            .expect("claim parent control");
        assert_eq!(claims.len(), 1, "the parent's control is queued");
        assert_eq!(claims[0].message.from, parent);
        let executed = fixture
            .service
            .acknowledge_inbox(
                &recipient.id,
                claims[0].job_id,
                &Default::default(),
                Some(&ControlOutcome::Executed),
            )
            .await
            .expect("parent control executed");
        assert_eq!(executed.origin, DeliveryOrigin::ReaderRead);

        let again = fixture
            .service
            .accept_control(control(&recipient.id))
            .await
            .expect("own retry");
        assert_eq!(
            again.outcome,
            DeliveryOutcome::Refused {
                reason: "not armed".into()
            },
            "the target's own retry still replays its refusal"
        );
        assert!(
            fixture
                .service
                .claim_inbox(&recipient.id, false)
                .await
                .expect("no replay claim")
                .is_empty()
        );
    }

    /// F270 (B322-02): a refusal recorded before F270 names no sender, so it
    /// still replays to any sender (a brake): an upgrade never turns a refused
    /// control into a new execution.
    #[tokio::test]
    async fn a_refusal_recorded_before_f270_still_replays() {
        let fixture = fixture(FakeTransport::unreachable());
        let mut recipient = bound("pij-legacy-refusal");
        recipient.harness = Harness::Omp;
        recipient.pane = Some("%control".into());
        register(&fixture, recipient.clone()).await;
        fixture
            .spine
            .append(Event {
                seq: None,
                v: 1,
                at: 1,
                kind: OUTCOME_EVENT_KIND.to_string(),
                seat: Some(recipient.id.clone()),
                payload: serde_json::json!({
                    "msg_id": "legacy-control",
                    "outcome": {"outcome": "refused", "reason": "not armed"},
                    "transport": "extension-stream",
                    "control_outcome": {"outcome": "refused", "reason": "not armed"},
                })
                .to_string(),
            })
            .await
            .expect("legacy refusal");
        let replay = fixture
            .service
            .accept_control(Msg {
                from: "pij-parent".into(),
                to: recipient.id.clone(),
                body: String::new(),
                msg_id: "legacy-control".into(),
                from_machine: None,
                in_reply_to: None,
                command: Some("new".into()),
            })
            .await
            .expect("replay");
        assert_eq!(
            replay.outcome,
            DeliveryOutcome::Refused {
                reason: "not armed".into()
            }
        );
        assert!(
            fixture
                .service
                .claim_inbox(&recipient.id, false)
                .await
                .expect("no claim")
                .is_empty()
        );
    }

    async fn assert_audit(fixture: &Fixture, seat: &SeatId, outcome: &str) {
        let events = fixture
            .spine
            .tail(Some(seat), Seq(0))
            .await
            .expect("tail audit");
        // TWO events per send, for two audiences: the recipient's turn and the
        // sender's verdict. The recipient's comes first, because a client that
        // learns it was spoken to must be able to read what was said.
        assert_eq!(events.len(), 2, "a pushed turn AND an outcome");

        assert_eq!(events[0].kind, PUSHED_EVENT_KIND);
        let pushed: Value = serde_json::from_str(&events[0].payload).expect("pushed json");
        assert_eq!(pushed["msg_id"], "000000000000feed-0000000000000000");
        assert_eq!(pushed["from"], "pij-from");

        assert_eq!(events[1].kind, OUTCOME_EVENT_KIND);
        let payload: Value = serde_json::from_str(&events[1].payload).expect("audit json");
        assert_eq!(payload["msg_id"], "000000000000feed-0000000000000000");
        assert_eq!(payload["outcome"]["outcome"], outcome);
        assert_eq!(payload["transport"], "fake");
    }

    struct BlockingHeldSpine {
        inner: Arc<FakeSpine>,
        held_appends: AtomicUsize,
        entered: Notify,
        release: Notify,
    }

    #[async_trait::async_trait]
    impl Spine for BlockingHeldSpine {
        async fn append(&self, event: Event) -> pij_core::error::Result<Seq> {
            if event.kind == "delivery.held"
                && self.held_appends.fetch_add(1, Ordering::SeqCst) == 0
            {
                self.entered.notify_one();
                self.release.notified().await;
            }
            self.inner.append(event).await
        }

        async fn tail(
            &self,
            seat: Option<&SeatId>,
            since: Seq,
        ) -> pij_core::error::Result<Vec<Event>> {
            self.inner.tail(seat, since).await
        }

        async fn tail_page(
            &self,
            since: pij_core::model::Seq,
            limit: usize,
        ) -> pij_core::error::Result<Vec<pij_core::model::Event>> {
            self.inner.tail_page(since, limit).await
        }

        async fn newest(&self) -> pij_core::error::Result<Seq> {
            self.inner.newest().await
        }
        async fn latest(
            &self,
            seat: &pij_core::model::SeatId,
        ) -> pij_core::error::Result<Option<pij_core::model::Event>> {
            self.inner.latest(seat).await
        }

        async fn seat_page(
            &self,
            seat: &pij_core::model::SeatId,
            since: pij_core::model::Seq,
            limit: usize,
        ) -> pij_core::error::Result<Vec<pij_core::model::Event>> {
            self.inner.seat_page(seat, since, limit).await
        }

        async fn latest_matching(
            &self,
            seat: &SeatId,
            kinds: &[&str],
        ) -> pij_core::error::Result<Option<Event>> {
            self.inner.latest_matching(seat, kinds).await
        }
        async fn all_matching(
            &self,
            seat: &SeatId,
            kinds: &[&str],
        ) -> pij_core::error::Result<Vec<Event>> {
            self.inner.all_matching(seat, kinds).await
        }

        async fn all_matching_after(
            &self,
            seat: &SeatId,
            kinds: &[&str],
            after: Seq,
        ) -> pij_core::error::Result<Vec<Event>> {
            self.inner.all_matching_after(seat, kinds, after).await
        }

        async fn latest_matching_message(
            &self,
            seat: &SeatId,
            kind: &str,
            msg_id: &str,
        ) -> pij_core::error::Result<Option<Event>> {
            self.inner.latest_matching_message(seat, kind, msg_id).await
        }

        async fn matching_since(
            &self,
            seat: &SeatId,
            window: &pij_core::ports::SpineWindow,
        ) -> pij_core::error::Result<Vec<Event>> {
            self.inner.matching_since(seat, window).await
        }
    }

    struct NotifyingSocketTransport {
        inner: Arc<FakeTransport>,
        accepted: Notify,
    }

    #[async_trait::async_trait]
    impl Transport for NotifyingSocketTransport {
        fn name(&self) -> &str {
            self.inner.name()
        }

        async fn can_deliver(
            &self,
            seat: &SeatDescriptor,
            msg: &Msg,
        ) -> pij_core::error::Result<bool> {
            self.inner.can_deliver(seat, msg).await
        }

        async fn deliver(
            &self,
            seat: &SeatDescriptor,
            msg: &Msg,
        ) -> pij_core::error::Result<DeliveryOutcome> {
            let outcome = self.inner.deliver(seat, msg).await;
            self.accepted.notify_one();
            outcome
        }
    }

    #[tokio::test]
    async fn typed_hold_initial_admission_audit_precedes_concurrent_socket_completion() {
        let fixture = fixture_with_gate(FakeTransport::unreachable(), typing_pane("%108"));
        let mut recipient = bound("pij-admission-order");
        recipient.pane = Some("%108".into());
        register(&fixture, recipient.clone()).await;
        let spine = Arc::new(BlockingHeldSpine {
            inner: fixture.spine.clone(),
            held_appends: AtomicUsize::new(0),
            entered: Notify::new(),
            release: Notify::new(),
        });
        let bus = Arc::new(EventBus::new(spine.clone(), 16).expect("blocking bus"));
        let transport = Arc::new(NotifyingSocketTransport {
            inner: Arc::new(FakeTransport::reachable()),
            accepted: Notify::new(),
        });
        let service = Arc::new(DeliveryService::with_sources(
            fixture.registry.clone(),
            fixture.queue.clone(),
            fixture.transport.clone(),
            fixture.interaction.clone(),
            bus.clone(),
            DeliverySources {
                id_prefix: 1,
                clock: Arc::new(|| Ok(1_234)),
            },
        ));
        let worker = crate::pointer::DrainWorker::new(
            fixture.registry.clone(),
            fixture.queue.clone(),
            transport.clone(),
            fixture.tmux.clone(),
            fixture.interaction.clone(),
            bus,
            crate::pointer::PointerPolicy {
                cadence: Duration::from_secs(90),
                announcement_limit: 3,
            },
        )
        .expect("concurrent worker");
        let admission = service.send(
            "pij-from".into(),
            recipient.id.clone(),
            "admission ordering",
        );
        tokio::pin!(admission);
        tokio::select! {
            _ = spine.entered.notified() => {}
            result = &mut admission => panic!("admission did not pause before held append: {result:?}"),
        }
        assert_eq!(
            fixture.queue.live_len(),
            1,
            "row is visible before its held event"
        );
        assert!(fixture.spine.is_empty(), "held publication is still paused");

        let drain = worker.drain_once();
        tokio::pin!(drain);
        tokio::select! {
            _ = transport.accepted.notified() => {}
            result = &mut drain => panic!("worker completed before admission audit: {result:?}"),
        }
        assert_eq!(
            transport.inner.delivered().len(),
            1,
            "transport runs outside the audit ordering lock"
        );
        assert!(
            fixture.queue.acked().is_empty(),
            "worker completion must wait for the initial admission audit"
        );

        spine.release.notify_one();
        let (receipt, drained) = tokio::join!(&mut admission, &mut drain);
        let receipt = receipt.expect("admission completes");
        assert_eq!(receipt.outcome, queued_draft_outcome(0));
        assert_eq!(drained.expect("worker completion"), 1);
        assert_eq!(fixture.queue.live_len(), 0);
        let events = fixture
            .spine
            .tail(Some(&recipient.id), Seq(0))
            .await
            .expect("ordered lifecycle");
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            [
                "delivery.held",
                "message.pushed",
                "delivery.outcome",
                "delivery.released",
                "delivery.outcome"
            ],
        );
        let queued: Value = serde_json::from_str(&events[2].payload).expect("queued outcome");
        let released: Value = serde_json::from_str(&events[3].payload).expect("released payload");
        let delivered: Value = serde_json::from_str(&events[4].payload).expect("delivered outcome");
        assert_eq!(queued["msg_id"], receipt.msg_id);
        assert_eq!(queued["outcome"]["outcome"], "queued");
        assert_eq!(released["msg_id"], receipt.msg_id);
        assert_eq!(delivered["msg_id"], receipt.msg_id);
        assert_eq!(delivered["outcome"]["outcome"], "delivered");
        assert_eq!(delivered["outcome"]["origin"], "injected-to-transport");
        assert!(
            events[0].seq < events[3].seq,
            "the hold is closed, never orphaned by a late admission event"
        );
    }

    #[tokio::test]
    async fn typed_hold_manual_inbox_ack_releases_hold_with_reader_read_outcome() {
        let fixture = fixture_with_gate(FakeTransport::unreachable(), typing_pane("%108"));
        let mut recipient = bound("pij-manual-inbox");
        recipient.pane = Some("%108".into());
        register(&fixture, recipient.clone()).await;
        let receipt = fixture
            .service
            .send(
                "pij-from".into(),
                recipient.id.clone(),
                "manually read typed-held body",
            )
            .await
            .expect("send-keys veto queues");
        assert_eq!(receipt.outcome, queued_draft_outcome(0));
        let claims = fixture
            .service
            .claim_inbox(&recipient.id, false)
            .await
            .expect("manual inbox claim");
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].message.msg_id, receipt.msg_id);
        let ack = fixture
            .service
            .acknowledge_inbox(
                &recipient.id,
                claims[0].job_id,
                &NativeInboxIdentity::default(),
                None,
            )
            .await
            .expect("manual read acknowledgement");
        assert_eq!(ack.recipient, recipient.id);
        assert_eq!(ack.msg_id, receipt.msg_id);
        assert_eq!(ack.origin, DeliveryOrigin::ReaderRead);
        assert_eq!(fixture.queue.live_len(), 0);
        assert!(
            fixture.transport.delivered().is_empty(),
            "reader receipt is not a socket injection"
        );
        let events = fixture
            .spine
            .tail(Some(&ack.recipient), Seq(0))
            .await
            .expect("reader lifecycle");
        let lifecycle: Vec<_> = events
            .iter()
            .filter(|event| event.kind.starts_with("delivery."))
            .collect();
        assert_eq!(
            lifecycle
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            [
                "delivery.held",
                "delivery.outcome",
                "delivery.released",
                "delivery.outcome"
            ],
        );
        let released: Value = serde_json::from_str(&lifecycle[2].payload).expect("released");
        assert_eq!(released["msg_id"], ack.msg_id);
        assert_eq!(released["seat"], ack.recipient.as_str());
        assert_eq!(released["at_ms"], lifecycle[2].at);
        let outcome: Value = serde_json::from_str(&lifecycle[3].payload).expect("reader outcome");
        assert_eq!(outcome["msg_id"], ack.msg_id);
        assert_eq!(outcome["outcome"]["outcome"], "delivered");
        assert_eq!(outcome["outcome"]["origin"], "reader-read");
    }

    #[tokio::test]
    async fn typed_hold_is_released_by_worker_after_clear() {
        let fixture = fixture_with_gate(FakeTransport::unreachable(), typing_pane("%108"));
        let mut recipient = bound("pij-initial-hold");
        recipient.pane = Some("%108".to_string());
        register(&fixture, recipient.clone()).await;
        let receipt = fixture
            .service
            .send("pij-from".into(), recipient.id.clone(), "queued pane body")
            .await
            .expect("initial veto queues");
        assert_eq!(receipt.outcome, queued_draft_outcome(0));
        assert!(fixture.transport.delivered().is_empty());
        let events = fixture
            .spine
            .tail(Some(&recipient.id), Seq(0))
            .await
            .expect("initial events");
        let held = events
            .iter()
            .find(|event| event.kind == "delivery.held")
            .expect("send-keys veto publishes held");
        let payload: Value = serde_json::from_str(&held.payload).expect("held payload");
        assert_eq!(payload["msg_id"], receipt.msg_id);
        assert_eq!(payload["seat"], recipient.id.as_str());
        assert_eq!(payload["reason"], "human-typing");
        assert_eq!(payload["draft_sha"], "2cf24dba5fb0");
        assert!(payload["last_edit_at"].is_null());
        assert!(payload["remaining_ms"].is_null());
        assert!(events.iter().all(|event| event.kind != "delivery.released"));

        let worker = crate::pointer::DrainWorker::new(
            fixture.registry.clone(),
            fixture.queue.clone(),
            fixture.transport.clone(),
            fixture.tmux.clone(),
            fixture.interaction.clone(),
            fixture.service.event_bus.clone(),
            crate::pointer::PointerPolicy {
                cadence: Duration::from_secs(90),
                announcement_limit: 3,
            },
        )
        .expect("worker sharing initial dispatch gate and spine");
        fixture.tmux.arrange_clear_composer("%108");
        assert_eq!(
            worker
                .drain_once()
                .await
                .expect("clear delivers queued pane body"),
            1
        );
        assert!(fixture.transport.delivered().is_empty());
        assert_eq!(fixture.queue.live_len(), 0);
        let events = fixture
            .spine
            .tail(Some(&recipient.id), Seq(0))
            .await
            .expect("final events");
        let delivery_events: Vec<_> = events
            .iter()
            .filter(|event| event.kind.starts_with("delivery."))
            .collect();
        assert_eq!(
            delivery_events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            [
                "delivery.held",
                "delivery.outcome",
                "delivery.released",
                "delivery.outcome"
            ]
        );
        let released: Value = serde_json::from_str(&delivery_events[2].payload).expect("released");
        assert_eq!(released["msg_id"], receipt.msg_id);
        assert_eq!(released["seat"], recipient.id.as_str());
        assert_eq!(released["at_ms"], delivery_events[2].at);
        let outcome: Value =
            serde_json::from_str(&delivery_events[3].payload).expect("delivered outcome");
        assert_eq!(outcome["msg_id"], receipt.msg_id);
        assert_eq!(outcome["outcome"]["outcome"], "delivered");
        assert_eq!(outcome["outcome"]["origin"], "typed-to-pane");
        assert_eq!(outcome["transport"], "tmux");
    }

    #[tokio::test]
    async fn first_attempt_socket_delivery_ignores_typing_and_unavailable_composer() {
        for (label, tmux) in [
            ("unknown", FakeTmux::new()),
            ("recognized draft", typing_pane("%108")),
            ("human typing", typing_pane("%108").with_user_typing()),
        ] {
            let fixture = fixture_with_gate(FakeTransport::reachable(), tmux);
            let mut recipient = bound(&format!("pij-{label}"));
            recipient.pane = Some("%108".to_string());
            register(&fixture, recipient.clone()).await;

            let receipt = fixture
                .service
                .send(
                    "pij-from".into(),
                    recipient.id.clone(),
                    "deliver without touching the draft",
                )
                .await
                .expect("socket delivery does not consult composer permission");

            assert_eq!(
                receipt.outcome,
                DeliveryOutcome::Delivered {
                    origin: DeliveryOrigin::InjectedToTransport
                },
                "{label}"
            );
            assert_eq!(fixture.transport.delivered().len(), 1, "{label}");
            assert_eq!(fixture.queue.live_len(), 0, "{label}");
            assert!(
                fixture.tmux.calls().is_empty(),
                "{label}: socket must not inspect or mutate the pane"
            );
            let events = fixture
                .spine
                .tail(Some(&recipient.id), Seq(0))
                .await
                .expect("events");
            assert!(
                events.iter().all(|event| !matches!(
                    event.kind.as_str(),
                    "delivery.held" | "delivery.released"
                )),
                "{label}: no typing lifecycle"
            );
        }
    }

    #[tokio::test]
    async fn native_and_extension_claims_ignore_self_reported_hold() {
        for harness in [Harness::Copilot, Harness::Omp, Harness::Pi] {
            let fixture = fixture_with_gate(FakeTransport::reachable(), typing_pane("%held"));
            let mut recipient = if harness == Harness::Copilot {
                native_seat(Some("%held"))
            } else {
                bound("pij-extension-held")
            };
            recipient.harness = harness;
            recipient.pane = Some("%held".into());
            recipient.semantic_state = Some(SemanticState::Hold);
            register(&fixture, recipient.clone()).await;
            let receipt = fixture
                .service
                .send(
                    "pij-from".into(),
                    recipient.id.clone(),
                    "self-reported status does not suppress inbox delivery",
                )
                .await
                .expect("queued");
            let (job_id, _) = fixture
                .queue
                .peek(&[delivery_kind(&recipient.id)])
                .await
                .unwrap()
                .expect("real queued message");
            let claims = if harness == Harness::Copilot {
                let page = fixture
                    .service
                    .claim_native_inbox(&recipient.id, false, &native_identity())
                    .await
                    .expect("registered native claim");
                assert_eq!(page.held_reason, None);
                page.claims
            } else {
                fixture
                    .service
                    .claim_inbox(&recipient.id, false)
                    .await
                    .expect("extension claim")
            };
            assert_eq!(claims.len(), 1, "{harness:?} must claim despite Hold");
            assert_eq!(claims[0].job_id, job_id);
            assert_eq!(claims[0].message.msg_id, receipt.msg_id);
            assert_eq!(
                fixture.registry.get(&recipient.id).await.unwrap(),
                Some(recipient)
            );
            assert!(
                fixture.tmux.calls().is_empty(),
                "extension claims never observe or mutate the composer"
            );
        }
    }

    #[tokio::test]
    async fn omp_and_pi_use_the_extension_stream_without_composer_gates() {
        for harness in [Harness::Omp, Harness::Pi] {
            let fixture = fixture_with_gate(
                FakeTransport::reachable(),
                FakeTmux::new()
                    .with_clear_composer("%stream")
                    .with_attached_tap("%stream")
                    .with_user_typing(),
            );
            let mut recipient = bound(&format!("pij-{harness:?}"));
            recipient.harness = harness;
            recipient.pane = Some("%stream".to_string());
            register(&fixture, recipient.clone()).await;

            let receipt = fixture
                .service
                .send("pij-from".into(), recipient.id.clone(), "wait for turn end")
                .await
                .expect("extension stream admission");

            assert_eq!(receipt.outcome, queued_outcome("extension-stream", 0));
            assert_eq!(fixture.queue.live_len(), 1);
            assert!(fixture.transport.delivered().is_empty());
            assert!(fixture.tmux.calls().is_empty(), "{harness:?} touched tmux");
            let events = fixture
                .spine
                .tail(Some(&recipient.id), Seq(0))
                .await
                .expect("recipient events");
            assert!(events.iter().any(|event| event.kind == PUSHED_EVENT_KIND));
        }
    }

    #[tokio::test]
    async fn queued_receipt_reads_persisted_not_before_instead_of_echoing_service_clock() {
        let fixture = fixture(FakeTransport::unreachable());
        let recipient = SeatDescriptor::new("pij-persisted-retry", Harness::Omp, "/abs/tree");
        register(&fixture, recipient.clone()).await;
        let msg = Msg {
            from: SeatId::from("pij-from"),
            to: recipient.id.clone(),
            body: "persisted schedule".to_string(),
            msg_id: "000000000000feed-0000000000000000".to_string(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };
        let DeliveryEnqueue::Queued { job_id, .. } = fixture
            .queue
            .enqueue_delivery(delivery_job(&msg, None).expect("delivery job"))
            .await
            .expect("pre-enqueue delivery")
        else {
            panic!("fresh delivery must queue");
        };
        let claimed = fixture
            .queue
            .claim(&[delivery_kind(&recipient.id)], "schedule-test")
            .await
            .expect("claim pre-enqueued row")
            .expect("scheduled row");
        assert_eq!(claimed.0, job_id);
        fixture
            .queue
            .retry(job_id, Duration::from_secs(17))
            .await
            .expect("persist backoff");

        let receipt = fixture
            .service
            .send(msg.from, msg.to, msg.body)
            .await
            .expect("collapse onto scheduled row");
        assert_eq!(receipt.at, 1_234);
        assert_eq!(receipt.outcome, queued_outcome("pre-bind", 17_000));
        assert_ne!(
            17_000,
            receipt.at + 1_000,
            "schedule must not echo a cadence"
        );
    }

    #[tokio::test]
    async fn first_attempt_socketless_pane_types_the_full_shared_frame() {
        let fixture = fixture_with_gate(
            FakeTransport::unreachable(),
            FakeTmux::new().with_clear_composer("%typed"),
        );
        fixture.interaction.observe_composer("%typed", "");
        let mut recipient = bound("pij-typed");
        recipient.pane = Some("%typed".to_string());
        register(&fixture, recipient.clone()).await;

        let receipt = fixture
            .service
            .send("pij-from".into(), recipient.id.clone(), "complete body")
            .await
            .expect("socketless pane delivery");

        let receipt_json = serde_json::to_value(&receipt.outcome).expect("receipt json");
        assert_eq!(receipt_json["outcome"], "delivered");
        assert_eq!(receipt_json["origin"], "typed-to-pane");
        assert_eq!(
            fixture.queue.live_len(),
            0,
            "typed delivery consumes no inbox row"
        );
        assert!(
            fixture.transport.delivered().is_empty(),
            "socket was unavailable"
        );
        assert!(
            fixture
                .tmux
                .calls()
                .iter()
                .any(|call| call == "submit:%typed:[pij-rs from pij-from]\ncomplete body\n[/pij]"),
            "the immediate path must submit the canonical full frame: {:?}",
            fixture.tmux.calls()
        );
        let events = fixture
            .spine
            .tail(Some(&recipient.id), Seq(0))
            .await
            .expect("typed audit events");
        let outcome = events
            .iter()
            .find(|event| event.kind == OUTCOME_EVENT_KIND)
            .expect("typed outcome event");
        let outcome: Value = serde_json::from_str(&outcome.payload).expect("outcome json");
        assert_eq!(outcome["transport"], "tmux");
    }

    #[tokio::test]
    async fn oversized_direct_frame_queues_without_typed_delivery() {
        let fixture = fixture_with_gate(
            FakeTransport::unreachable(),
            FakeTmux::new().with_clear_composer("%oversize-direct"),
        );
        fixture.interaction.observe_composer("%oversize-direct", "");
        let mut recipient = bound("pij-oversize-direct");
        recipient.pane = Some("%oversize-direct".to_string());
        register(&fixture, recipient.clone()).await;
        let from = SeatId::from("pij-from");
        let body = body_for_frame_size(&from, MAX_TYPED_FRAME_BYTES + 1);

        let receipt = fixture
            .service
            .send(from, recipient.id.clone(), &body)
            .await
            .expect("oversized direct frame queues");
        assert_eq!(receipt.outcome, queued_outcome("frame-too-large", 0));
        assert_eq!(fixture.queue.live_len(), 1);
        assert!(
            fixture
                .tmux
                .calls()
                .iter()
                .all(|call| !call.starts_with("stage_submit:") && !call.starts_with("submit:")),
            "oversized frame must not reach pane typing"
        );
        let claimed = fixture
            .queue
            .claim(&[delivery_kind(&recipient.id)], "reader")
            .await
            .expect("claim oversized direct body")
            .expect("oversized direct body remains pullable");
        let queued: Msg = serde_json::from_str(&claimed.1.payload).expect("queued message");
        assert_eq!(queued.body, body);
    }

    /// A pane presenting a composer with CONTENT, cursor parked at its end.
    ///
    /// The box row is the OMP layout: `first_column` lands after the corner, the
    /// rules and the single space, so a cursor at column 11 clips the payload to
    /// exactly "hello".
    fn typing_pane(pane: &str) -> FakeTmux {
        FakeTmux::new()
            .with_pane(Pane {
                id: pane.to_string(),
                session: "s".to_string(),
                window: "w".to_string(),
                title: "t".to_string(),
                cursor_x: Some(11),
                cursor_y: Some(0),
            })
            .with_attached_tap(pane)
            .with_standing_capture(
                "\u{2570}\u{2500}\u{2500}\u{2500}\u{2500} hello \u{2500}\u{256f}",
            )
    }

    // Plan 136: typing grace protects send-keys, not socket delivery into a separate channel.
    #[tokio::test]
    async fn socket_delivery_ignores_existing_draft_recency() {
        let fixture = fixture_with_gate(FakeTransport::reachable(), typing_pane("%108"));
        let mut recipient = bound("pij-parked");
        recipient.pane = Some("%108".to_string());
        register(&fixture, recipient.clone()).await;
        fixture.interaction.observe_composer("%108", "hello");

        for body in ["first incoming message", "second incoming message"] {
            let receipt = fixture
                .service
                .send("pij-from".into(), recipient.id.clone(), body)
                .await
                .expect("socket delivery during typing grace");
            assert_eq!(
                receipt.outcome,
                DeliveryOutcome::Delivered {
                    origin: DeliveryOrigin::InjectedToTransport
                }
            );
        }
        assert_eq!(fixture.transport.delivered().len(), 2);
        assert!(fixture.tmux.calls().is_empty());
    }

    #[tokio::test]
    async fn nonempty_draft_still_vetoes_typed_body_delivery_after_idle_window() {
        let idle = Duration::from_millis(30);
        let fixture =
            fixture_with_gate_and_idle(FakeTransport::unreachable(), typing_pane("%typed"), idle);
        let mut recipient = bound("pij-typed-draft");
        recipient.pane = Some("%typed".to_string());
        register(&fixture, recipient.clone()).await;

        let first = fixture
            .service
            .send("pij-from".into(), recipient.id.clone(), "wait first")
            .await
            .expect("fresh draft queues");
        assert_eq!(first.outcome, queued_draft_outcome(0));

        tokio::time::sleep(idle * 3).await;
        let second = fixture
            .service
            .send("pij-from".into(), recipient.id, "wait after expiry")
            .await
            .expect("stale draft still queues typed body");

        assert_eq!(second.outcome, queued_draft_outcome(0));
        assert_eq!(fixture.queue.live_len(), 2);
        assert!(
            fixture
                .tmux
                .calls()
                .iter()
                .all(|call| !call.starts_with("submit:")),
            "socket policy must never permit send-keys into a non-empty composer"
        );
    }

    /// ac-1114 and plan 136 still apply to send-keys: stale observer state cannot authorize typing.
    #[tokio::test]
    async fn a_stale_clear_tick_cannot_authorize_send_keys_a_fresh_capture_vetoes() {
        let fixture = fixture_with_gate(FakeTransport::unreachable(), typing_pane("%108"));
        let mut recipient = bound("pij-racing");
        recipient.pane = Some("%108".to_string());
        register(&fixture, recipient.clone()).await;

        // The last observer tick saw a blank composer. It is already out of date.
        fixture.interaction.observe_composer("%108", "   ");

        let receipt = fixture
            .service
            .send("pij-from".into(), recipient.id, "mid-keystroke")
            .await
            .expect("a fresh veto queues durably");

        assert_eq!(
            receipt.outcome,
            queued_draft_outcome(0),
            "a stale CLEAR tick must not outrank a fresh capture showing a human typing"
        );
        assert!(fixture.transport.delivered().is_empty());
        assert!(
            fixture
                .tmux
                .calls()
                .iter()
                .any(|call| call.starts_with("capture:%108")),
            "the verdict must derive from a capture taken at the send boundary"
        );
    }

    /// ac-1116: a paneless seat is never gated, and is never even LOOKED at.
    ///
    /// Pinned rather than built — this is existing behaviour that must survive the
    /// change. Asserting the absence of tmux calls, not merely a delivered
    /// receipt, is what makes it a pin: a paneless pull consumer has no composer,
    /// so the gate must not reach for one.
    #[tokio::test]
    async fn a_paneless_seat_is_never_gated_and_never_captured() {
        let fixture = fixture_with_gate(FakeTransport::reachable(), typing_pane("%108"));
        let mut recipient = bound("pij-paneless");
        recipient.pane = None;
        register(&fixture, recipient.clone()).await;

        let receipt = fixture
            .service
            .send("pij-from".into(), recipient.id, "pull consumer")
            .await
            .expect("paneless delivery");

        assert_eq!(
            receipt.outcome,
            DeliveryOutcome::Delivered {
                origin: DeliveryOrigin::InjectedToTransport
            }
        );
        assert!(
            fixture.tmux.calls().is_empty(),
            "a paneless seat has no composer: the gate must not capture, list, or probe"
        );
    }

    #[tokio::test]
    async fn receipt_honesty_decision_table_covers_busy_prebind_dead_reported_hold_and_delivered() {
        // Delivered: transport accepted it, no inbox row remains, and the audit
        // event binds the receipt to the message id.
        let delivered = fixture(FakeTransport::reachable());
        register(&delivered, bound("pij-delivered")).await;
        let receipt = delivered
            .service
            .send("pij-from".into(), "pij-delivered".into(), "hello")
            .await
            .expect("delivered receipt");
        assert_eq!(
            receipt.outcome,
            DeliveryOutcome::Delivered {
                origin: DeliveryOrigin::InjectedToTransport
            }
        );
        assert_eq!(receipt.at, 1_234);
        assert_eq!(delivered.transport.delivered().len(), 1);
        assert!(
            delivered
                .service
                .claim_inbox(&SeatId::from("pij-delivered"), false)
                .await
                .expect("empty inbox")
                .is_empty()
        );
        assert_audit(&delivered, &SeatId::from("pij-delivered"), "delivered").await;

        // Pre-bind: persistence happens before Queued is returned, and the
        // message is retrievable through the recipient-specific inbox.
        let prebind = fixture(FakeTransport::unreachable());
        register(
            &prebind,
            SeatDescriptor::new("pij-prebind", Harness::Omp, "/abs/tree"),
        )
        .await;
        let receipt = prebind
            .service
            .send("pij-from".into(), "pij-prebind".into(), "before bind")
            .await
            .expect("queued receipt");
        assert_eq!(receipt.outcome, queued_outcome("pre-bind", 0));
        assert_eq!(prebind.queue.live_len(), 1);
        let inbox = prebind
            .service
            .claim_inbox(&SeatId::from("pij-prebind"), false)
            .await
            .expect("prebind inbox");
        let expected: Value = serde_json::from_str(INBOX_CLAIM_WIRE).expect("inbox-claim fixture");
        assert_eq!(
            serde_json::to_value(&inbox).expect("serialize inbox claim"),
            expected,
            "daemon emits the shared cross-runtime claim contract"
        );
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].message.body, "before bind");
        assert_audit(&prebind, &SeatId::from("pij-prebind"), "queued").await;

        // Self-reported Hold does not suppress delivery through a reachable transport.
        let held_seat = {
            let mut seat = bound("pij-hold");
            seat.semantic_state = Some(SemanticState::Hold);
            seat
        };
        let reported_hold = fixture(FakeTransport::reachable());
        register(&reported_hold, held_seat.clone()).await;
        let receipt = reported_hold
            .service
            .send("pij-from".into(), "pij-hold".into(), "pij-hold")
            .await
            .expect("self-reported Hold still delivers");
        assert_eq!(
            receipt.outcome,
            DeliveryOutcome::Delivered {
                origin: DeliveryOrigin::InjectedToTransport
            }
        );
        assert_eq!(reported_hold.transport.delivered().len(), 1);
        assert_eq!(reported_hold.queue.live_len(), 0);
        assert_eq!(
            reported_hold.registry.get(&held_seat.id).await.unwrap(),
            Some(held_seat)
        );

        // BUSY is now the transport's judgement, not the policy's. A pty-shaped
        // transport declines a working seat, because typing races a live
        // composer — and the operator still hears "queued".
        //
        // This moved because a socket transport delivers to Claude BETWEEN TOOL
        // CALLS MID-TURN, which is to say exactly when the seat is Working. The
        // old prefilter queued first and asked afterwards, which would have made
        // a correct socket transport unreachable in the one case it exists for
        // (found by u-uds at its ack gate, wave 3).
        let busy_seat = {
            let mut seat = bound("pij-busy");
            seat.state = SystemState::Working;
            seat
        };
        let busy = fixture(FakeTransport::unreachable());
        register(&busy, busy_seat.clone()).await;
        let receipt = busy
            .service
            .send("pij-from".into(), "pij-busy".into(), "pij-busy")
            .await
            .expect("a declining transport queues");
        assert_eq!(receipt.outcome, queued_outcome("unreachable", 0));
        assert_eq!(busy.transport.calls().len(), 1, "the transport was ASKED");
        assert_eq!(
            busy.service
                .claim_inbox(&SeatId::from("pij-busy"), false)
                .await
                .expect("queued inbox")
                .len(),
            1
        );

        // ...and an interrupting transport DELIVERS to that same working seat.
        // This assertion is the whole point of the move.
        let mid_turn = fixture(FakeTransport::reachable());
        register(&mid_turn, busy_seat).await;
        let receipt = mid_turn
            .service
            .send("pij-from".into(), "pij-busy".into(), "mid-turn")
            .await
            .expect("an interrupting transport delivers mid-turn");
        assert_eq!(
            receipt.outcome,
            DeliveryOutcome::Delivered {
                origin: DeliveryOrigin::InjectedToTransport
            }
        );

        // A genuine approval hold comes only from transport and is not queued.
        let held = fixture(
            FakeTransport::reachable().script_outcome(DeliveryOutcome::Held {
                reason: "approval required".to_string(),
            }),
        );
        register(&held, bound("pij-held")).await;
        let receipt = held
            .service
            .send("pij-from".into(), "pij-held".into(), "sensitive")
            .await
            .expect("held receipt");
        assert_eq!(
            receipt.outcome,
            DeliveryOutcome::Held {
                reason: "approval required".to_string()
            }
        );
        assert_eq!(held.queue.live_len(), 0);
        assert_audit(&held, &SeatId::from("pij-held"), "held").await;

        // A tombstone is permanent: return the distinct refusal, queue nothing,
        // and preserve the post-mortem reason in the diagnostic.
        let dead = fixture(FakeTransport::reachable());
        let mut seat = bound("pij-dead");
        seat.tombstoned_at = Some(99);
        seat.tombstone_reason = Some("process exited".to_string());
        register(&dead, seat).await;
        let error = dead
            .service
            .send("pij-from".into(), "pij-dead".into(), "too late")
            .await
            .expect_err("tombstone must refuse");
        assert_eq!(
            error,
            PijError::SeatIsGone {
                seat: SeatId::from("pij-dead"),
                tombstone_reason: Some("process exited".to_string())
            }
        );
        assert!(error.to_string().contains("message was not queued"));
        assert_eq!(dead.queue.live_len(), 0);
        assert!(
            dead.spine
                .tail(Some(&SeatId::from("pij-dead")), Seq(0))
                .await
                .expect("dead audit tail")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn forwarded_duplicate_after_reader_ack_replays_origin_without_second_turn() {
        let fixture = fixture(FakeTransport::reachable());
        register(&fixture, bound("pij-destination")).await;
        let msg = Msg {
            from: SeatId::from("pij-origin"),
            to: SeatId::from("pij-destination"),
            body: "once".to_string(),
            msg_id: "m-forwarded".to_string(),
            from_machine: Some("laptop".to_string()),
            in_reply_to: None,
            command: None,
        };

        let first = fixture
            .service
            .accept_forwarded(msg.clone())
            .await
            .expect("first forward");
        assert_eq!(first.outcome, queued_outcome("unreachable", 0));
        assert_eq!(
            fixture
                .service
                .accept_forwarded(msg.clone())
                .await
                .expect("live duplicate")
                .outcome,
            queued_outcome("unreachable", 0)
        );
        assert_eq!(
            fixture.queue.live_len(),
            1,
            "live collapse remains unchanged"
        );
        let claimed = fixture
            .service
            .claim_inbox(&msg.to, false)
            .await
            .expect("recipient receives page");
        assert_eq!(claimed.len(), 1);
        fixture
            .service
            .acknowledge_inbox(&msg.to, claimed[0].job_id, &Default::default(), None)
            .await
            .expect("recipient acknowledges decoded page");

        let duplicate = fixture
            .service
            .accept_forwarded(msg.clone())
            .await
            .expect("post-ack duplicate is a successful prior-delivery receipt");
        assert_eq!(
            duplicate.outcome,
            DeliveryOutcome::Delivered {
                origin: DeliveryOrigin::ReaderRead
            }
        );
        assert!(
            fixture
                .service
                .claim_inbox(&msg.to, false)
                .await
                .expect("no second recipient delivery")
                .is_empty()
        );
        let events = fixture
            .spine
            .tail(Some(&msg.to), Seq(0))
            .await
            .expect("destination events");
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == PUSHED_EVENT_KIND)
                .count(),
            2,
            "the live duplicate retains existing admission events, but the suppressed post-ack retry adds none"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == OUTCOME_EVENT_KIND)
                .count(),
            4,
            "every sender attempt and the committed reader acknowledgement retain an outcome audit"
        );
    }

    #[tokio::test]
    async fn inbox_reader_yields_when_announcer_claimed_after_event_publication() {
        let fixture = fixture(FakeTransport::unreachable());
        let msg = Msg {
            from: SeatId::from("pij-origin"),
            to: SeatId::from("pij-race"),
            body: "already handed to announcer".to_string(),
            msg_id: "m-announcer-race".to_string(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };
        register(
            &fixture,
            SeatDescriptor::new(msg.to.clone(), Harness::Omp, "/abs/tree"),
        )
        .await;
        fixture
            .service
            .accept_forwarded(msg.clone())
            .await
            .expect("publish queued event");

        let (job_id, handed_to_announcer) = fixture
            .queue
            .claim(&[delivery_kind(&msg.to)], "pre-s122-announcer")
            .await
            .expect("claim succeeds")
            .expect("queued row");
        assert!(
            fixture
                .service
                .claim_inbox(&msg.to, false)
                .await
                .expect("reader observes ownership")
                .is_empty(),
            "the extension must suppress injection when another worker owns the row"
        );
        let handed_out: Msg =
            serde_json::from_str(&handed_to_announcer.payload).expect("delivery payload");
        assert_eq!(handed_out, msg, "the winning daemon rung retains the body");
        fixture
            .queue
            .ack_delivery(job_id, DeliveryOrigin::InjectedToTransport)
            .await
            .expect("winning daemon rung finishes delivery");
    }

    #[tokio::test]
    async fn inbox_for_a_never_claims_b_even_when_b_was_enqueued_first() {
        let fixture = fixture(FakeTransport::unreachable());
        register(
            &fixture,
            SeatDescriptor::new("pij-a", Harness::Omp, "/abs/tree"),
        )
        .await;
        register(
            &fixture,
            SeatDescriptor::new("pij-b", Harness::Omp, "/abs/tree"),
        )
        .await;
        fixture
            .service
            .send("pij-from".into(), "pij-b".into(), "for b")
            .await
            .expect("queue b first");
        fixture
            .service
            .send("pij-from".into(), "pij-a".into(), "for a")
            .await
            .expect("queue a second");

        let a = fixture
            .service
            .claim_inbox(&SeatId::from("pij-a"), false)
            .await
            .expect("a inbox");
        assert_eq!(
            a.iter()
                .map(|claim| claim.message.body.as_str())
                .collect::<Vec<_>>(),
            ["for a"]
        );

        let b = fixture
            .service
            .claim_inbox(&SeatId::from("pij-b"), false)
            .await
            .expect("b remains claimable");
        assert_eq!(
            b.iter()
                .map(|claim| claim.message.body.as_str())
                .collect::<Vec<_>>(),
            ["for b"]
        );
        assert_eq!(delivery_kind(&SeatId::from("pij-a")), "delivery:pij-a");
    }
    #[tokio::test]
    async fn inbox_serialization_allows_one_claim_until_it_is_acknowledged() {
        let fixture = fixture(FakeTransport::unreachable());
        let seat = SeatId::from("pij-serial-reader");
        register(
            &fixture,
            SeatDescriptor::new(seat.clone(), Harness::Omp, "/abs/tree"),
        )
        .await;
        fixture
            .service
            .send("pij-from".into(), seat.clone(), "first")
            .await
            .expect("queue first");
        fixture
            .service
            .send("pij-from".into(), seat.clone(), "second")
            .await
            .expect("queue second");

        let first = fixture
            .service
            .claim_inbox(&seat, false)
            .await
            .expect("first claim");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].message.body, "first");
        assert!(
            fixture
                .service
                .claim_inbox(&seat, false)
                .await
                .expect("second claim while first runs")
                .is_empty(),
            "the shared seat serial key structurally bounds GET to one claim"
        );

        fixture
            .service
            .acknowledge_inbox(&seat, first[0].job_id, &Default::default(), None)
            .await
            .expect("ack first");
        let second = fixture
            .service
            .claim_inbox(&seat, false)
            .await
            .expect("claim after ack");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].message.body, "second");
    }

    #[tokio::test]
    async fn waiting_inbox_attaches_live_before_checking_the_queue() {
        let fixture = fixture(FakeTransport::unreachable());
        register(
            &fixture,
            SeatDescriptor::new("pij-wait", Harness::Omp, "/abs/tree"),
        )
        .await;
        let service = Arc::clone(&fixture.service);
        let waiting =
            tokio::spawn(async move { service.claim_inbox(&SeatId::from("pij-wait"), true).await });
        tokio::task::yield_now().await;
        fixture
            .service
            .send("pij-from".into(), "pij-wait".into(), "wake up")
            .await
            .expect("queue and notify");

        let messages = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("wait must wake")
            .expect("inbox task")
            .expect("inbox result");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].message.body, "wake up");
    }

    #[tokio::test]
    async fn subscribe_live_never_replays_the_existing_spine() {
        let spine = Arc::new(FakeSpine::new());
        let bus = EventBus::new(Arc::clone(&spine) as Arc<dyn Spine>, 4).expect("bus");
        let event = |kind: &str| Event {
            seq: None,
            v: 1,
            at: 1,
            kind: kind.to_string(),
            seat: Some(SeatId::from("pij-live")),
            payload: "{}".to_string(),
        };
        bus.publish(event("old")).await.expect("old publish");
        let mut live = bus.subscribe_live(EventFilter::all());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), live.next())
                .await
                .is_err(),
            "live attach must not replay the old event"
        );
        bus.publish(event("new")).await.expect("new publish");
        assert_eq!(live.next().await.expect("future event").kind, "new");
    }

    /// Review F8 / R4-AMEND-4 — the DIRECT path claims before it injects, and a
    /// retry after an ambiguous failure is suppressed rather than delivered twice.
    ///
    /// First-attempt-online is the common case for a local send, so this was the
    /// duplicate window's likeliest path and the one my first two fixes missed.
    ///
    /// Mutation witness: delete the `note_delivered` claim and the second accept
    /// delivers again — two transport deliveries where one is required.
    #[tokio::test]
    async fn a_direct_delivery_is_claimed_before_injection_and_a_retry_is_suppressed() {
        let fixture = fixture(FakeTransport::reachable());
        register(&fixture, bound("pij-online")).await;

        let msg = || Msg {
            from: "pij-from".into(),
            to: "pij-online".into(),
            body: "hello".to_string(),
            msg_id: "m-direct-1".to_string(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };

        let first = fixture.service.accept(msg()).await.expect("first delivery");
        assert_eq!(
            first.outcome,
            DeliveryOutcome::Delivered {
                origin: DeliveryOrigin::InjectedToTransport
            }
        );

        let retry = fixture.service.accept(msg()).await.expect("retry");
        assert_eq!(
            retry.outcome,
            DeliveryOutcome::Delivered {
                origin: DeliveryOrigin::InjectedToTransport
            },
            "the retry replays the RECORDED origin rather than claiming a new delivery"
        );
        assert_eq!(
            fixture.transport.delivered().len(),
            1,
            "the recipient must be injected ONCE: a caller retry is not a second message"
        );
    }

    /// The prime's binding rider on R4-AMEND-4 — the FAILURE path.
    ///
    /// Claim-before-inject carries the inverse window and it is the worse one: a
    /// claim that lands while the injection does not turns the next retry into a
    /// replayed `Delivered` for a message that NEVER ARRIVED — a lost message
    /// wearing our most confident receipt. A synchronous failure must compensate.
    ///
    /// Mutation witness: remove the `forget_delivered` call in the error arm and
    /// the retry is suppressed, so the message is lost and reported delivered.
    #[tokio::test]
    async fn a_failed_injection_releases_its_claim_so_the_retry_still_delivers() {
        let fixture = fixture(FakeTransport::reachable().script_deliver_error());
        register(&fixture, bound("pij-flaky")).await;

        let msg = || Msg {
            from: "pij-from".into(),
            to: "pij-flaky".into(),
            body: "hello".to_string(),
            msg_id: "m-direct-2".to_string(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        };

        fixture
            .service
            .accept(msg())
            .await
            .expect_err("the transport failed, and the caller is told so");

        let retry = fixture.service.accept(msg()).await.expect("retry delivers");
        assert_eq!(
            retry.outcome,
            DeliveryOutcome::Delivered {
                origin: DeliveryOrigin::InjectedToTransport
            },
            "a claim whose delivery failed must NOT suppress the retry of a message nobody got"
        );
        assert_eq!(fixture.transport.delivered().len(), 1);
    }

    fn fyi_to(recipient: &str, id: &str) -> Msg {
        Msg {
            from: "pij-fyi-sender".into(),
            to: recipient.into(),
            body: format!("note {id}"),
            msg_id: id.to_string(),
            from_machine: None,
            in_reply_to: None,
            command: None,
        }
    }

    /// Every body queued for `seat`, without claiming.
    async fn queued_bodies(fixture: &Fixture, seat: &str) -> Vec<String> {
        let kinds = [delivery_kind(&SeatId::from(seat))];
        let mut bodies = Vec::new();
        while let Some((job, row)) = fixture.queue.claim(&kinds, "fyi-reader").await.unwrap() {
            let payload: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
            bodies.push(payload["body"].as_str().unwrap().to_string());
            fixture
                .queue
                .ack(job, pij_core::model::Outcome::Done)
                .await
                .unwrap();
        }
        bodies
    }

    /// A human seat's FYI is flushed into its pull queue by `hold_fyi` itself,
    /// whoever holds it (role replies, output notices, background notes call
    /// this directly, never the send route's warm flush): nothing waits for a
    /// turn a person never takes.
    #[tokio::test]
    async fn an_fyi_held_for_a_human_seat_is_queued_for_its_pull_at_once() {
        let fixture = fixture(FakeTransport::reachable());
        let mut seat = bound("pij-fyi-human");
        seat.harness = Harness::Human;
        seat.pane = Some("%human".into());
        register(&fixture, seat).await;
        let receipt = fixture
            .service
            .hold_fyi(fyi_to("pij-fyi-human", "fyi-1"))
            .await
            .expect("hold");
        assert!(matches!(receipt.outcome, DeliveryOutcome::Held { .. }));
        assert_eq!(
            fixture
                .queue
                .pending_fyi_count(&SeatId::from("pij-fyi-human"))
                .await
                .unwrap(),
            0,
            "nothing stays held for a person"
        );
        let queued = queued_bodies(&fixture, "pij-fyi-human").await;
        assert_eq!(queued.len(), 1, "{queued:?}");
    }

    /// Plan 158 review MEDIUM-1: an FYI claim that fails must never fail the send
    /// that would have carried it. The send goes out plain; the FYI stays pending.
    #[tokio::test]
    async fn a_failing_fyi_claim_never_fails_the_send() {
        let fixture = fixture(FakeTransport::reachable());
        let mut seat = bound("pij-fyi-claim-down");
        seat.pane = Some("%claim-down".into());
        register(&fixture, seat).await;
        fixture
            .service
            .hold_fyi(fyi_to("pij-fyi-claim-down", "fyi-1"))
            .await
            .expect("hold");
        fixture
            .spine
            .script_append_error("FYI claim receipt unavailable");

        let receipt = fixture
            .service
            .accept(Msg {
                body: "real work".to_string(),
                msg_id: "m-real".to_string(),
                ..fyi_to("pij-fyi-claim-down", "m-real")
            })
            .await
            .expect("a failed FYI claim must not fail the send");
        assert!(
            matches!(&receipt.outcome, DeliveryOutcome::Queued { reason, .. }
                if !reason.as_deref().unwrap_or_default().contains("carries")),
            "nothing rode along, and the receipt says so: {receipt:?}"
        );
        assert_eq!(
            queued_bodies(&fixture, "pij-fyi-claim-down").await,
            ["real work"],
            "sent plain, without the FYI"
        );
        assert_eq!(
            fixture
                .queue
                .pending_fyi_count(&SeatId::from("pij-fyi-claim-down"))
                .await
                .unwrap(),
            1,
            "the FYI waits for the next carrier"
        );
    }

    /// Plan 158 review LOW-1: a pane-bound direct send that would carry FYIs is
    /// queued as their durable carrier with the block appended, and the next
    /// send, with nothing held, goes direct again. The receipt says it is a
    /// normal, waking delivery carrying the held FYIs, never that it became an
    /// FYI (F116, F120: the old `fyi-ride-along` read as a downgrade).
    #[tokio::test]
    async fn a_pane_bound_send_carrying_fyis_is_queued_as_their_carrier() {
        let fixture = fixture(FakeTransport::reachable());
        let mut seat = bound("pij-fyi-paned");
        seat.pane = Some("%paned".into());
        register(&fixture, seat).await;
        fixture
            .service
            .hold_fyi(fyi_to("pij-fyi-paned", "fyi-1"))
            .await
            .expect("hold");
        let real = |id: &str| Msg {
            body: "real work".to_string(),
            ..fyi_to("pij-fyi-paned", id)
        };

        let carried = fixture
            .service
            .accept(real("m-carrier"))
            .await
            .expect("send");
        match &carried.outcome {
            DeliveryOutcome::Queued { reason, .. } => {
                assert_eq!(
                    reason.as_deref(),
                    Some(
                        "queued as a normal message (it wakes the seat when delivered); carries 1 held FYI"
                    )
                );
            }
            other => panic!("expected a queued carrier, got {other:?}"),
        }
        assert!(fixture.transport.delivered().is_empty(), "not sent direct");
        // Plan 218 AC2: the admission probe is the carrier's only resolution
        // before the drain worker's own (one probe, one delivery).
        assert_eq!(
            fixture.transport.calls(),
            ["can_deliver:pij-fyi-paned:m-carrier"]
        );
        let bodies = queued_bodies(&fixture, "pij-fyi-paned").await;
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0].starts_with(
                "real work\n\nAlso, 1 FYI was queued for you:\n1. [from pij-fyi-sender, "
            ) && bodies[0].ends_with("] note fyi-1"),
            "{:?}",
            bodies[0]
        );

        let plain = fixture.service.accept(real("m-plain")).await.expect("send");
        assert!(
            matches!(plain.outcome, DeliveryOutcome::Delivered { .. }),
            "{plain:?}"
        );
        assert_eq!(fixture.transport.delivered().len(), 1);
        assert_eq!(
            fixture.transport.calls()[1..],
            [
                "can_deliver:pij-fyi-paned:m-plain",
                "deliver:pij-fyi-paned:m-plain"
            ],
            "a direct send probes once, then delivers"
        );
    }

    /// Plan 158 review HIGH-2: a carrier whose delivery fails must not lose the
    /// FYIs it would have carried. Each one is still pending, or carried exactly
    /// once by a durable queued delivery.
    #[tokio::test]
    async fn a_failing_carrier_never_loses_its_fyis() {
        let fixture = fixture(FakeTransport::reachable().script_deliver_error());
        let mut seat = bound("pij-fyi-flaky");
        seat.pane = Some("%fyi".into());
        register(&fixture, seat).await;
        fixture
            .service
            .hold_fyi(fyi_to("pij-fyi-flaky", "fyi-1"))
            .await
            .expect("hold");

        let _ = fixture
            .service
            .accept(Msg {
                body: "real work".to_string(),
                msg_id: "m-real".to_string(),
                ..fyi_to("pij-fyi-flaky", "m-real")
            })
            .await;

        let pending = fixture
            .queue
            .pending_fyi_count(&SeatId::from("pij-fyi-flaky"))
            .await
            .unwrap();
        let carried = queued_bodies(&fixture, "pij-fyi-flaky")
            .await
            .iter()
            .filter(|body| body.contains("note fyi-1"))
            .count() as u64;
        let delivered = fixture
            .transport
            .delivered()
            .iter()
            .filter(|msg| msg.body.contains("note fyi-1"))
            .count() as u64;
        assert_eq!(
            pending + carried + delivered,
            1,
            "pending {pending}, queued {carried}, delivered {delivered}"
        );
    }

    fn native_seat(pane: Option<&str>) -> SeatDescriptor {
        let mut seat = SeatDescriptor::new("pij-native", Harness::Copilot, "/abs/tree");
        seat.proc = Some(ProcIdentity {
            pid: 137,
            proc_start: 1370,
        });
        seat.harness_session = Some("native-137".to_string());
        seat.pane = pane.map(str::to_string);
        seat.native_extension_delivery = true;
        seat
    }

    fn native_identity() -> super::NativeInboxIdentity {
        super::NativeInboxIdentity {
            native_session: Some("native-137".to_string()),
            pid: Some(137),
            proc_start: Some(1370),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_receiver_expiry_parks_pending_and_running_mail_despite_live_host() {
        for held in [false, true] {
            let fixture = fixture(FakeTransport::unreachable());
            let mut seat = native_seat(Some("%137"));
            seat.state = SystemState::Working;
            register(&fixture, seat.clone()).await;
            let first = fixture
                .service
                .send("pij-from".into(), seat.id.clone(), "first")
                .await
                .unwrap();
            let claim = fixture
                .service
                .claim_native_inbox(&seat.id, false, &native_identity())
                .await
                .unwrap()
                .claims
                .remove(0);
            let second = fixture
                .service
                .send("pij-from".into(), seat.id.clone(), "second")
                .await
                .unwrap();
            let lease = Duration::from_secs(fixture.service.extension_claim_lease_secs);
            if held {
                fixture.queue.defer(claim.job_id, lease * 2).await.unwrap();
                seat.semantic_state = Some(SemanticState::Hold);
                fixture.registry.put(seat.clone()).await.unwrap();
            }
            tokio::time::advance(lease).await;
            let held_send = fixture
                .service
                .send("pij-from".into(), seat.id.clone(), "after death")
                .await
                .unwrap();
            // F260: held for the receiver's renewal, never delivered into it.
            assert!(
                matches!(&held_send.outcome, DeliveryOutcome::Held { reason }
                    if reason.starts_with("native-receiver-lapsed") && reason.contains(seat.id.as_str())),
                "a live Copilot host cannot hide an expired receiver: {:?}",
                held_send.outcome
            );
            assert_eq!(
                fixture.registry.get(&seat.id).await.unwrap(),
                Some(seat.clone())
            );
            assert!(
                fixture
                    .queue
                    .peek(&[delivery_kind(&seat.id)])
                    .await
                    .unwrap()
                    .is_none()
            );
            let parked = fixture.service.peek_inbox(&seat.id).await.unwrap();
            assert_eq!(
                parked
                    .iter()
                    .map(|row| row.message.msg_id.as_str())
                    .collect::<Vec<_>>(),
                vec![
                    first.msg_id.as_str(),
                    second.msg_id.as_str(),
                    held_send.msg_id.as_str()
                ]
            );
            for row in parked {
                assert_eq!(row.state.as_deref(), Some("failed"));
                assert_eq!(
                    serde_json::to_value(row.outcome).unwrap(),
                    "undelivered:native-receiver-unavailable"
                );
            }
            assert!(
                fixture
                    .service
                    .acknowledge_inbox(&seat.id, claim.job_id, &native_identity(), None)
                    .await
                    .is_err(),
                "an expired running claim cannot manufacture consumption"
            );
            fixture
                .service
                .send("pij-from".into(), seat.id.clone(), "still dead")
                .await
                .unwrap();
            let events = fixture.spine.tail(None, Seq(0)).await.unwrap();
            let parked: Vec<Value> = events
                .iter()
                .filter(|event| event.kind == "delivery.parked")
                .map(|event| serde_json::from_str(&event.payload).unwrap())
                .collect();
            assert_eq!(
                parked.len(),
                4,
                "each body parks once, the held sends included"
            );
            for event in parked {
                assert_eq!(event["recipient"], seat.id.as_str());
                assert_eq!(event["reason"], "native-extension-unavailable");
                assert_eq!(event["outcome"], "undelivered:native-receiver-unavailable");
            }
            let outcome: Value = events
                .iter()
                .filter(|event| event.kind == "delivery.outcome")
                .map(|event| serde_json::from_str::<Value>(&event.payload).unwrap())
                .find(|payload| payload["msg_id"] == held_send.msg_id.as_str())
                .expect("the hold is published");
            assert_eq!(
                outcome["transport"], "extension-stream",
                "a native refusal names the native transport (F124)"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn native_receiver_renewal_preserves_busy_completion_despite_reported_hold() {
        let fixture = fixture(FakeTransport::unreachable());
        let mut seat = native_seat(Some("%137"));
        seat.state = SystemState::Working;
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        fixture
            .service
            .send("pij-from".into(), seat.id.clone(), "in flight")
            .await
            .unwrap();
        let claim = fixture
            .service
            .claim_native_inbox(&seat.id, false, &identity)
            .await
            .unwrap()
            .claims
            .remove(0);
        seat.semantic_state = Some(SemanticState::Hold);
        fixture.registry.put(seat.clone()).await.unwrap();
        let queued = fixture
            .service
            .send("pij-from".into(), seat.id.clone(), "held successor")
            .await
            .unwrap();
        assert!(matches!(queued.outcome, DeliveryOutcome::Queued { .. }));
        for observation in 1..=4 {
            tokio::time::advance(Duration::from_millis(
                fixture.service.extension_claim_lease_secs * 500,
            ))
            .await;
            let heartbeat = fixture
                .service
                .heartbeat_native_receiver(&seat.id, &identity, observation, observation, None)
                .await
                .unwrap();
            assert_eq!(heartbeat.state, "live");
            assert_eq!(
                heartbeat.lease_ms,
                fixture.service.extension_claim_lease_secs * 1_000
            );
            assert!(matches!(
                fixture
                    .service
                    .claim_manual_native_inbox(&seat.id, &identity)
                    .await,
                Err(PijError::NativeReceiverLive { .. })
            ));
            let page = fixture
                .service
                .claim_native_inbox(&seat.id, false, &identity)
                .await
                .unwrap();
            assert!(
                page.claims.is_empty(),
                "running claim retains serial ownership over the pending successor"
            );
            assert_eq!(page.held_reason, None);
            assert!(
                fixture
                    .queue
                    .claimed_delivery(claim.job_id)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        fixture
            .service
            .acknowledge_inbox(&seat.id, claim.job_id, &identity, None)
            .await
            .unwrap();
        let next = fixture
            .service
            .claim_native_inbox(&seat.id, false, &identity)
            .await
            .unwrap()
            .claims
            .remove(0);
        assert_eq!(next.message.msg_id, queued.msg_id);
        fixture
            .service
            .acknowledge_inbox(&seat.id, next.job_id, &identity, None)
            .await
            .unwrap();
        assert!(
            fixture
                .service
                .peek_inbox(&seat.id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn native_receiver_wrong_incarnation_cannot_renew_and_current_receiver_can_recover() {
        let fixture = fixture(FakeTransport::unreachable());
        let seat = native_seat(None);
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        fixture
            .service
            .claim_native_inbox(&seat.id, false, &identity)
            .await
            .unwrap();
        let half = Duration::from_millis(fixture.service.extension_claim_lease_secs * 500);
        tokio::time::advance(half).await;
        let wrong = NativeInboxIdentity {
            proc_start: Some(1371),
            ..identity.clone()
        };
        assert!(
            fixture
                .service
                .claim_native_inbox(&seat.id, false, &wrong)
                .await
                .is_err()
        );
        tokio::time::advance(half).await;
        let held = fixture
            .service
            .send("pij-from".into(), seat.id.clone(), "dead")
            .await
            .unwrap();
        assert!(matches!(held.outcome, DeliveryOutcome::Held { .. }));
        fixture
            .service
            .heartbeat_native_receiver(&seat.id, &identity, 1, 1, None)
            .await
            .unwrap();
        let sent = fixture
            .service
            .send("pij-from".into(), seat.id.clone(), "reconnected")
            .await
            .unwrap();
        // F260: the renewal returned the held body first; both arrive, in order.
        for expected in [&held.msg_id, &sent.msg_id] {
            let claim = fixture
                .service
                .claim_native_inbox(&seat.id, false, &identity)
                .await
                .unwrap()
                .claims
                .remove(0);
            assert_eq!(&claim.message.msg_id, expected);
            fixture
                .service
                .acknowledge_inbox(&seat.id, claim.job_id, &identity, None)
                .await
                .unwrap();
        }
    }

    // Regression from the reviewer's live-receiver theft and dead-window probes.
    #[tokio::test(start_paused = true)]
    async fn native_cli_live_lease_refuses_without_stealing_then_expiry_recovers_running_mail() {
        let fixture = fixture(FakeTransport::unreachable());
        let mut seat = native_seat(Some("%137"));
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        fixture
            .service
            .heartbeat_native_receiver(&seat.id, &identity, 0, 0, None)
            .await
            .unwrap();
        let sent = fixture
            .service
            .send("pij-from".into(), seat.id.clone(), "extension owns this")
            .await
            .unwrap();
        let before = fixture
            .queue
            .peek(&[delivery_kind(&seat.id)])
            .await
            .unwrap();
        let lease_ms = fixture.service.extension_claim_lease_secs * 1_000;
        assert_eq!(
            fixture
                .service
                .claim_manual_native_inbox(&seat.id, &identity)
                .await
                .unwrap_err(),
            PijError::NativeReceiverLive {
                seat: seat.id.clone(),
                expires_in_ms: lease_ms
            },
        );
        assert_eq!(
            fixture
                .queue
                .peek(&[delivery_kind(&seat.id)])
                .await
                .unwrap(),
            before
        );
        assert!(
            !fixture
                .spine
                .tail(None, Seq(0))
                .await
                .unwrap()
                .iter()
                .any(|event| event.kind == "delivery.parked")
        );

        let extension = fixture
            .service
            .claim_native_inbox(&seat.id, false, &identity)
            .await
            .unwrap();
        let claim = &extension.claims[0];
        assert_eq!(
            claim.message.msg_id, sent.msg_id,
            "manual refusal must not starve the extension"
        );
        // A dead receiver's running claim is inaccessible until its lease expires.
        // Self-reported Hold must not alter live-lease admission.
        seat.semantic_state = Some(SemanticState::Hold);
        fixture.registry.put(seat.clone()).await.unwrap();
        for step in 1..=3 {
            tokio::time::advance(Duration::from_millis(lease_ms / 4)).await;
            assert_eq!(
                fixture
                    .service
                    .claim_manual_native_inbox(&seat.id, &identity)
                    .await
                    .unwrap_err(),
                PijError::NativeReceiverLive {
                    seat: seat.id.clone(),
                    expires_in_ms: lease_ms - (lease_ms / 4) * step,
                },
            );
        }
        assert!(
            fixture
                .queue
                .claimed_delivery(claim.job_id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            !fixture
                .spine
                .tail(None, Seq(0))
                .await
                .unwrap()
                .iter()
                .any(|event| event.kind == "delivery.parked")
        );
        tokio::time::advance(Duration::from_millis(lease_ms - (lease_ms / 4) * 3)).await;
        let recovered = fixture
            .service
            .claim_manual_native_inbox(&seat.id, &identity)
            .await
            .unwrap();
        assert_eq!(recovered.claims.len(), 1);
        assert_eq!(recovered.claims[0].job_id, claim.job_id);
        assert_eq!(recovered.claims[0].message.msg_id, sent.msg_id);
        assert_eq!(recovered.claims[0].attempt, claim.attempt + 1);
        assert_eq!(
            fixture
                .spine
                .tail(None, Seq(0))
                .await
                .unwrap()
                .iter()
                .filter(|event| event.kind == "delivery.parked")
                .count(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn native_cli_recovers_parked_mail_without_reviving_extension_presence() {
        let fixture = fixture(FakeTransport::unreachable());
        let seat = native_seat(Some("%137"));
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        fixture
            .service
            .claim_native_inbox(&seat.id, false, &identity)
            .await
            .unwrap();
        let sent = fixture
            .service
            .send("pij-from".into(), seat.id.clone(), "manual recovery")
            .await
            .unwrap();
        let original = fixture
            .queue
            .peek(&[delivery_kind(&seat.id)])
            .await
            .unwrap()
            .unwrap()
            .0;
        tokio::time::advance(Duration::from_secs(
            fixture.service.extension_claim_lease_secs,
        ))
        .await;
        assert_eq!(
            fixture.service.reconcile_native_receivers().await.unwrap(),
            1
        );
        let claimed = fixture
            .service
            .claim_manual_native_inbox(&seat.id, &identity)
            .await
            .unwrap();
        assert_eq!(claimed.claims[0].job_id, original);
        assert_eq!(claimed.claims[0].message.msg_id, sent.msg_id);
        assert_eq!(claimed.claims[0].attempt, 1);
        assert_eq!(
            fixture.service.reconcile_native_receivers().await.unwrap(),
            0
        );
        fixture
            .service
            .acknowledge_inbox(&seat.id, original, &identity, None)
            .await
            .unwrap();
        assert!(
            fixture
                .service
                .peek_inbox(&seat.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            fixture
                .service
                .send("pij-from".into(), seat.id.clone(), "receiver still absent")
                .await
                .unwrap()
                .outcome,
            DeliveryOutcome::Held { .. }
        ));
        let events = fixture.spine.tail(None, Seq(0)).await.unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.kind == "delivery.parked")
                .count(),
            2,
            "the original park, then the held send's (F260)"
        );
    }

    /// F268: a renewal the spine failed to record leaves the stale `lapsed`
    /// latest, which reads as a lost extension (F261). The lapse stays told,
    /// so the next heartbeat tells `renewed` again, and it is recorded.
    #[tokio::test(start_paused = true)]
    async fn a_renewal_the_spine_did_not_record_is_told_at_the_next_heartbeat() {
        let fixture = fixture(FakeTransport::unreachable());
        let seat = native_seat(Some("%137"));
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        let heartbeat = || {
            fixture
                .service
                .heartbeat_native_receiver(&seat.id, &identity, 1, 1, None)
        };
        let edges = || async {
            fixture
                .spine
                .tail(None, Seq(0))
                .await
                .unwrap()
                .into_iter()
                .map(|event| event.kind)
                .filter(|kind| kind.starts_with("native.receiver."))
                .collect::<Vec<_>>()
        };
        heartbeat().await.unwrap();
        tokio::time::advance(Duration::from_secs(
            fixture.service.extension_claim_lease_secs,
        ))
        .await;
        fixture.service.reconcile_native_receivers().await.unwrap();
        assert_eq!(edges().await, [super::NATIVE_RECEIVER_LAPSED]);
        fixture.spine.script_append_error("the spine is full");
        heartbeat().await.unwrap();
        assert_eq!(
            edges().await,
            [super::NATIVE_RECEIVER_LAPSED],
            "not recorded"
        );
        heartbeat().await.unwrap();
        assert_eq!(
            edges().await,
            [
                super::NATIVE_RECEIVER_LAPSED,
                super::NATIVE_RECEIVER_RENEWED
            ]
        );
        heartbeat().await.unwrap();
        assert_eq!(edges().await.len(), 2, "told once");
    }

    /// F268 (B320-02): a renewal the spine did not record, then a real expiry
    /// before the heartbeat that would tell it again: the expiry is a lapse
    /// of its own, told, so the lapse follower decides it (F261). The owed
    /// `renewed` is told by the next heartbeat, once.
    #[tokio::test(start_paused = true)]
    async fn a_second_expiry_after_an_unrecorded_renewal_is_told_as_a_lapse() {
        let fixture = fixture(FakeTransport::unreachable());
        let seat = native_seat(Some("%137"));
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        let heartbeat = || {
            fixture
                .service
                .heartbeat_native_receiver(&seat.id, &identity, 1, 1, None)
        };
        let edges = || async {
            fixture
                .spine
                .tail(None, Seq(0))
                .await
                .unwrap()
                .into_iter()
                .map(|event| event.kind)
                .filter(|kind| kind.starts_with("native.receiver."))
                .collect::<Vec<_>>()
        };
        let lease = Duration::from_secs(fixture.service.extension_claim_lease_secs);
        heartbeat().await.unwrap();
        tokio::time::advance(lease).await;
        fixture.service.reconcile_native_receivers().await.unwrap();
        fixture.spine.script_append_error("the spine is full");
        heartbeat().await.unwrap();
        assert_eq!(
            edges().await,
            [super::NATIVE_RECEIVER_LAPSED],
            "not recorded"
        );
        tokio::time::advance(lease).await;
        fixture.service.reconcile_native_receivers().await.unwrap();
        assert_eq!(
            edges().await,
            [super::NATIVE_RECEIVER_LAPSED, super::NATIVE_RECEIVER_LAPSED],
            "the second expiry is told"
        );
        fixture.service.reconcile_native_receivers().await.unwrap();
        assert_eq!(edges().await.len(), 2, "once");
        heartbeat().await.unwrap();
        heartbeat().await.unwrap();
        assert_eq!(
            edges().await,
            [
                super::NATIVE_RECEIVER_LAPSED,
                super::NATIVE_RECEIVER_LAPSED,
                super::NATIVE_RECEIVER_RENEWED
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn native_receiver_deadline_wakes_before_periodic_reconciliation() {
        let fixture = fixture(FakeTransport::unreachable());
        let seat = native_seat(Some("%137"));
        register(&fixture, seat.clone()).await;
        fixture
            .service
            .claim_native_inbox(&seat.id, false, &native_identity())
            .await
            .unwrap();
        fixture
            .service
            .send("pij-from".into(), seat.id.clone(), "deadline body")
            .await
            .unwrap();
        let mut parked = fixture
            .service
            .event_bus
            .subscribe_live(EventFilter::kinds(["delivery.parked"]));
        let lease = Duration::from_secs(fixture.service.extension_claim_lease_secs);
        let tick = fixture.service.clone();
        let wake = fixture.service.clone();
        let scheduler = crate::lifecycle::TickLoop::start_validated_with_wake(
            crate::lifecycle::TickInterval::new(lease * 2).unwrap(),
            move || {
                let service = tick.clone();
                async move { service.reconcile_native_receivers().await.map(|_| ()) }
            },
            move || {
                let service = wake.clone();
                async move { service.wait_native_receiver_deadline().await }
            },
        );
        tokio::task::yield_now().await;
        tokio::time::advance(lease - Duration::from_millis(1)).await;
        assert!(
            fixture
                .queue
                .peek(&[delivery_kind(&seat.id)])
                .await
                .unwrap()
                .is_some()
        );
        tokio::time::advance(Duration::from_millis(1)).await;
        let event = tokio::time::timeout(Duration::from_millis(1), parked.next())
            .await
            .expect("receiver deadline must not wait for the later periodic tick")
            .unwrap();
        let payload: Value = serde_json::from_str(&event.payload).unwrap();
        assert_eq!(payload["reason"], "native-extension-unavailable");
        assert!(
            fixture
                .queue
                .peek(&[delivery_kind(&seat.id)])
                .await
                .unwrap()
                .is_none()
        );
        scheduler.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn external_pull_claim_and_ack_preserve_native_tuple_without_extension_attestation() {
        for harness in [Harness::Claude, Harness::Copilot, Harness::Codex] {
            let fixture = fixture(FakeTransport::unreachable());
            let mut seat = native_seat(None);
            seat.harness = harness;
            seat.native_extension_delivery = false;
            let liveness = FakeLiveness::new().with_proc(seat.proc.unwrap());
            register(&fixture, seat.clone()).await;
            let sent = fixture
                .service
                .send("sender".into(), seat.id.clone(), "exact body\n")
                .await
                .unwrap();
            assert!(
                !matches!(&sent.outcome, DeliveryOutcome::Queued { reason: Some(reason), .. } if reason == "native-extension-unavailable" || reason == "extension-stream")
            );
            let identity = native_identity();
            for wrong in [
                NativeInboxIdentity::default(),
                NativeInboxIdentity {
                    native_session: Some("other".into()),
                    ..identity.clone()
                },
                NativeInboxIdentity {
                    pid: Some(138),
                    ..identity.clone()
                },
                NativeInboxIdentity {
                    proc_start: Some(1371),
                    ..identity.clone()
                },
            ] {
                assert!(
                    fixture
                        .service
                        .claim_pull_inbox(&seat.id, false, None, &wrong, &liveness, None)
                        .await
                        .is_err()
                );
                assert_eq!(fixture.queue.live_len(), 1);
            }
            assert!(
                fixture
                    .service
                    .claim_pull_inbox(&seat.id, false, None, &identity, &FakeLiveness::new(), None)
                    .await
                    .is_err()
            );
            let page = fixture
                .service
                .claim_pull_inbox(&seat.id, false, None, &identity, &liveness, None)
                .await
                .unwrap();
            assert_eq!(page.claims.len(), 1);
            let claim = &page.claims[0];
            assert_eq!(claim.message.msg_id, sent.msg_id);
            assert_eq!(claim.message.body, "exact body\n");
            assert_eq!(claim.native_consumer.as_ref(), Some(&identity));
            assert!(
                fixture
                    .service
                    .acknowledge_inbox(&"other-seat".into(), claim.job_id, &identity, None)
                    .await
                    .is_err()
            );
            let wrong = NativeInboxIdentity {
                proc_start: Some(1371),
                ..identity.clone()
            };
            assert!(
                fixture
                    .service
                    .acknowledge_inbox(&seat.id, claim.job_id, &wrong, None)
                    .await
                    .is_err()
            );
            if harness == Harness::Copilot {
                assert!(
                    fixture
                        .service
                        .acknowledge_inbox(&seat.id, claim.job_id, &Default::default(), None)
                        .await
                        .is_err()
                );
                assert!(
                    fixture
                        .service
                        .native_typing_snapshot(&seat.id, &identity, 0)
                        .await
                        .is_err(),
                    "pull does not attest an extension"
                );
            }
            assert!(
                fixture
                    .queue
                    .claimed_delivery(claim.job_id)
                    .await
                    .unwrap()
                    .is_some()
            );
            fixture
                .service
                .acknowledge_inbox(&seat.id, claim.job_id, &identity, None)
                .await
                .unwrap();
            assert!(
                fixture
                    .service
                    .claim_pull_inbox(&seat.id, false, None, &identity, &liveness, None)
                    .await
                    .unwrap()
                    .claims
                    .is_empty()
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn paneless_wait_times_out_or_wakes_for_real_work_and_can_be_cancelled() {
        let fixture = fixture(FakeTransport::unreachable());
        let mut seat = native_seat(None);
        seat.native_extension_delivery = false;
        let liveness = FakeLiveness::new().with_proc(seat.proc.unwrap());
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        let started = tokio::time::Instant::now();
        let page = fixture
            .service
            .claim_pull_inbox(
                &seat.id,
                true,
                Some(Duration::from_millis(25)),
                &identity,
                &liveness,
                None,
            )
            .await
            .unwrap();
        assert!(page.claims.is_empty());
        assert!(tokio::time::Instant::now() - started >= Duration::from_millis(25));

        // Poll until subscribed, then cancel. No detached consumer may steal later work.
        {
            let waiting = fixture
                .service
                .claim_pull_inbox(&seat.id, true, None, &identity, &liveness, None);
            tokio::pin!(waiting);
            tokio::select! {
                biased;
                result = &mut waiting => panic!("infinite wait completed without work: {result:?}"),
                () = tokio::task::yield_now() => {}
            }
        }
        let waiting = fixture
            .service
            .claim_pull_inbox(&seat.id, true, None, &identity, &liveness, None);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            result = &mut waiting => panic!("infinite wait completed without work: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        let sent = fixture
            .service
            .send("sender".into(), seat.id.clone(), "wake")
            .await
            .unwrap();
        let page = waiting.await.unwrap();
        assert_eq!(page.claims.len(), 1);
        assert_eq!(page.claims[0].message.msg_id, sent.msg_id);
    }

    #[tokio::test]
    async fn paneless_wait_refuses_pushed_modes_and_rechecks_owner_after_wake() {
        let fixture = fixture(FakeTransport::unreachable());
        let identity = native_identity();
        for (pane, extension, relay) in [
            (Some("%137"), false, false),
            (None, true, false),
            (None, false, true),
        ] {
            let mut seat = native_seat(pane);
            seat.native_extension_delivery = extension;
            seat.relay = relay;
            let liveness = FakeLiveness::new().with_proc(seat.proc.unwrap());
            register(&fixture, seat.clone()).await;
            assert!(
                fixture
                    .service
                    .claim_pull_inbox(&seat.id, true, None, &identity, &liveness, None)
                    .await
                    .is_err()
            );
            if pane.is_some() && !extension {
                assert!(
                    fixture
                        .service
                        .claim_native_inbox(&seat.id, false, &identity)
                        .await
                        .is_err(),
                    "paned Copilot still needs native attestation"
                );
            }
        }
        let mut seat = native_seat(None);
        seat.native_extension_delivery = false;
        let liveness = FakeLiveness::new().with_proc(seat.proc.unwrap());
        register(&fixture, seat.clone()).await;
        let waiting = fixture
            .service
            .claim_pull_inbox(&seat.id, true, None, &identity, &liveness, None);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            result = &mut waiting => panic!("empty wait completed: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        seat.proc.as_mut().unwrap().proc_start += 1;
        register(&fixture, seat.clone()).await;
        fixture
            .service
            .send("sender".into(), seat.id.clone(), "new owner only")
            .await
            .unwrap();
        assert!(waiting.await.is_err());
        assert_eq!(fixture.queue.live_len(), 1);
    }

    #[tokio::test]
    async fn paneless_wait_ignores_reported_hold_and_never_rehomes_old_native_work() {
        let fixture = fixture(FakeTransport::unreachable());
        let mut seat = native_seat(None);
        seat.native_extension_delivery = false;
        seat.semantic_state = Some(SemanticState::Hold);
        let liveness = FakeLiveness::new().with_proc(seat.proc.unwrap());
        let identity = native_identity();
        register(&fixture, seat.clone()).await;
        fixture
            .service
            .send(
                "sender".into(),
                seat.id.clone(),
                "status does not suppress pull",
            )
            .await
            .unwrap();
        let page = fixture
            .service
            .claim_pull_inbox(&seat.id, true, None, &identity, &liveness, None)
            .await
            .unwrap();
        assert_eq!(page.claims.len(), 1);
        assert_eq!(page.claims[0].message.body, "status does not suppress pull");
        assert_eq!(
            fixture.registry.get(&seat.id).await.unwrap(),
            Some(seat.clone())
        );
        fixture
            .service
            .acknowledge_inbox(&seat.id, page.claims[0].job_id, &identity, None)
            .await
            .unwrap();
        fixture
            .service
            .send("sender".into(), seat.id.clone(), "original session only")
            .await
            .unwrap();
        seat.harness_session = Some("replacement-native-session".into());
        register(&fixture, seat.clone()).await;
        let replacement = NativeInboxIdentity {
            native_session: seat.harness_session.clone(),
            ..identity
        };
        let held = fixture
            .service
            .claim_pull_inbox(&seat.id, false, None, &replacement, &liveness, None)
            .await
            .unwrap();
        assert!(held.claims.is_empty());
        assert!(
            held.held_reason
                .unwrap()
                .starts_with("native-target-session:native-137")
        );
        assert_eq!(
            fixture.queue.live_len(),
            1,
            "old native context retains its queued body"
        );
    }

    #[tokio::test]
    async fn copilot_first_arrival_is_native_only_even_without_capability() {
        for attached in [false, true] {
            let fixture = fixture(FakeTransport::reachable());
            let mut seat = native_seat(Some("%137"));
            seat.native_extension_delivery = attached;
            register(&fixture, seat).await;
            let receipt = fixture
                .service
                .send("pij-from".into(), "pij-native".into(), "native body")
                .await
                .expect("durably queued");
            assert!(matches!(receipt.outcome, DeliveryOutcome::Queued { .. }));
            assert!(
                fixture.transport.delivered().is_empty(),
                "no transport fallback"
            );
            assert!(
                fixture.tmux.calls().is_empty(),
                "arrival must never consult or submit tmux"
            );
            assert_eq!(fixture.queue.live_len(), 1);
            fixture
                .service
                .claim_inbox(&"pij-native".into(), false)
                .await
                .expect_err("unattested caller cannot claim native work");
        }
    }

    #[tokio::test]
    async fn native_typing_snapshot_captured_blank_releases_recency_independent_of_status() {
        let blank: Value = serde_json::from_str(include_str!(
            "../../../harnesses/tests/fixtures/2026-09-05-copilot-v1.0.84-smoke03.json"
        ))
        .unwrap();
        let draft: Value = serde_json::from_str(include_str!(
            "../../../harnesses/tests/fixtures/2026-09-05-copilot-v1.0.84-live06-draft.json"
        ))
        .unwrap();
        let draft_capture = &draft["follow_up"]["pane_capture"];
        // The blank fixture's cursor is decoded from retained terminal output,
        // not a paired live observation; this is offline policy replay only.
        for (capture, cursor_x, cursor_y, is_blank) in [
            (blank["terminal"].as_str().unwrap(), 2, 45, true),
            (draft_capture["terminal"].as_str().unwrap(), 50, 45, false),
        ] {
            let fixture = fixture_with_gate(
                FakeTransport::unreachable(),
                FakeTmux::new()
                    .with_pane(Pane {
                        id: "%137".into(),
                        session: "s".into(),
                        window: "w".into(),
                        title: "Copilot".into(),
                        cursor_x: Some(cursor_x),
                        cursor_y: Some(cursor_y),
                    })
                    .with_attached_tap("%137")
                    .with_standing_capture(capture),
            );
            fixture
                .interaction
                .observe_composer("%137", "just submitted prompt");
            for held in [false, true] {
                let mut seat = native_seat(Some("%137"));
                seat.semantic_state = held.then_some(SemanticState::Hold);
                register(&fixture, seat.clone()).await;
                let snapshot = fixture
                    .service
                    .native_typing_snapshot(&seat.id, &native_identity(), 60_000)
                    .await
                    .unwrap();
                assert!(
                    !snapshot.semantic_hold,
                    "compatibility cannot turn self-status into a veto"
                );
                let super::NativeTypingObservation::Observed { retry_after_ms, .. } =
                    snapshot.observation
                else {
                    panic!("captured composer must be recognized");
                };
                if is_blank {
                    assert_eq!(
                        retry_after_ms, 0,
                        "submitted prompt must not delay a blank composer"
                    );
                } else {
                    assert!(
                        retry_after_ms > 0,
                        "a recent nonblank draft retains informational recency evidence"
                    );
                }
                assert_eq!(fixture.registry.get(&seat.id).await.unwrap(), Some(seat));
            }
        }
    }

    #[tokio::test]
    async fn native_typing_snapshot_expires_static_draft_and_renews_only_on_edit() {
        let mut fixture = fixture_with_gate(
            FakeTransport::unreachable(),
            typing_pane("%137")
                .script_tap(b"rendered output one".to_vec())
                .script_tap(b"rendered output two".to_vec()),
        );
        fixture.interaction = Arc::new(InteractionGate::with_typing_grace(
            fixture.tmux.clone(),
            Duration::from_secs(60),
            100,
        ));
        fixture.service = Arc::new(
            DeliveryService::new(
                fixture.registry.clone(),
                fixture.queue.clone(),
                fixture.transport.clone(),
                fixture.interaction.clone(),
                Arc::new(EventBus::new(fixture.spine.clone(), 16).expect("event bus")),
            )
            .expect("native consent fixture"),
        );
        register(&fixture, native_seat(Some("%137"))).await;
        fixture
            .service
            .send("pij-from".into(), "pij-native".into(), "held body")
            .await
            .expect("queue");
        let identity = native_identity();
        let seat = SeatId::from("pij-native");
        let snapshot = fixture
            .service
            .native_typing_snapshot(&seat, &identity, 100)
            .await
            .unwrap();
        assert!(matches!(
            snapshot.observation,
            super::NativeTypingObservation::Observed {
                retry_after_ms: 1..=100,
                ..
            }
        ));
        let calls_before = fixture.tmux.calls();
        let claim = fixture
            .service
            .claim_native_inbox(&seat, false, &identity)
            .await
            .unwrap();
        assert_eq!(
            claim.claims.len(),
            1,
            "plan 137: native delivery never touches the draft, so typing is not a gate"
        );
        assert_eq!(
            fixture.tmux.calls(),
            calls_before,
            "claim never observes or types into tmux"
        );
        let running = fixture
            .queue
            .claimed_delivery(claim.claims[0].job_id)
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        fixture.interaction.record_tap("%137");
        let aged = fixture
            .service
            .native_typing_snapshot(&seat, &identity, 100)
            .await
            .unwrap();
        assert!(
            matches!(
                aged.observation,
                super::NativeTypingObservation::Observed {
                    retry_after_ms: 0,
                    ..
                }
            ),
            "output/tap activity does not renew the unchanged draft's edit age"
        );
        assert!(
            !fixture
                .interaction
                .fresh_injection_verdict("%137")
                .await
                .unwrap()
                .composer_idle
        );
        fixture.tmux.arrange_clear_composer("%137");
        let edited = fixture
            .service
            .native_typing_snapshot(&seat, &identity, 100)
            .await
            .unwrap();
        assert!(
            matches!(
                edited.observation,
                super::NativeTypingObservation::Observed {
                    retry_after_ms: 0,
                    ..
                }
            ),
            "clearing a human draft resets the informational recency snapshot"
        );
        assert_eq!(
            fixture
                .queue
                .claimed_delivery(claim.claims[0].job_id)
                .await
                .unwrap(),
            running
        );
        assert!(
            fixture
                .tmux
                .calls()
                .iter()
                .all(|call| !call.starts_with("type")
                    && !call.starts_with("stage")
                    && !call.starts_with("commit")
                    && !call.starts_with("send_keys"))
        );
    }

    #[tokio::test]
    async fn native_typing_paneless_snapshot_is_informational_and_preserves_reported_status() {
        let fixture = fixture(FakeTransport::unreachable());
        let mut seat = native_seat(None);
        seat.semantic_state = Some(SemanticState::Hold);
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        let unavailable = fixture
            .service
            .native_typing_snapshot(&seat.id, &identity, 60_000)
            .await
            .unwrap();
        assert!(matches!(
            unavailable.observation,
            super::NativeTypingObservation::Unavailable { .. }
        ));
        let disabled = fixture
            .service
            .native_typing_snapshot(&seat.id, &identity, 0)
            .await
            .unwrap();
        assert!(matches!(
            disabled.observation,
            super::NativeTypingObservation::Observed {
                retry_after_ms: 0,
                ..
            }
        ));
        assert_eq!(fixture.registry.get(&seat.id).await.unwrap(), Some(seat));
        assert!(fixture.tmux.calls().is_empty());
        assert_eq!(fixture.queue.live_len(), 0);
    }

    #[tokio::test]
    async fn native_wait_revalidates_replacement_before_handoff() {
        let fixture = fixture(FakeTransport::unreachable());
        let seat = native_seat(None);
        register(&fixture, seat.clone()).await;
        let identity = native_identity();
        let service = Arc::clone(&fixture.service);
        let waiting = tokio::spawn(async move {
            service
                .claim_native_inbox(&"pij-native".into(), true, &identity)
                .await
        });
        tokio::task::yield_now().await;
        let mut replacement = seat;
        replacement.proc = Some(ProcIdentity {
            pid: 138,
            proc_start: 1380,
        });
        replacement.harness_session = Some("native-138".into());
        fixture
            .registry
            .put(replacement)
            .await
            .expect("replacement attested");
        fixture
            .service
            .attest_native_receiver(
                &"pij-native".into(),
                &super::NativeInboxIdentity {
                    native_session: Some("native-138".into()),
                    pid: Some(138),
                    proc_start: Some(1380),
                },
            )
            .await
            .expect("replacement receiver connected");
        fixture
            .service
            .send("pij-from".into(), "pij-native".into(), "new session only")
            .await
            .expect("queue");
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("bounded wake")
            .expect("task")
            .expect_err("old tuple refused");
        assert_eq!(
            fixture.queue.live_len(),
            1,
            "old consumer did not take new work"
        );
    }

    #[tokio::test]
    async fn copilot_compact_queues_for_the_pane_and_other_controls_refuse() {
        let fixture = fixture(FakeTransport::reachable());
        register(&fixture, native_seat(Some("%137"))).await;
        let compact = fixture
            .service
            .accept(Msg {
                from: "pij-from".into(),
                to: "pij-native".into(),
                body: String::new(),
                msg_id: "native-compact".into(),
                from_machine: None,
                in_reply_to: None,
                command: Some("compact".into()),
            })
            .await
            .expect("compact receipt");
        assert!(
            matches!(&compact.outcome, DeliveryOutcome::Queued { reason, .. } if reason.as_deref() == Some("pty")),
            "{:?}",
            compact.outcome
        );
        assert!(
            fixture
                .queue
                .peek(&[delivery_kind(&"pij-native".into())])
                .await
                .unwrap()
                .is_none(),
            "a control never lands on the native body kind"
        );
        assert!(
            fixture
                .queue
                .peek(&[control_kind(&"pij-native".into())])
                .await
                .unwrap()
                .is_some()
        );
        for command in ["new", "reload"] {
            let result = fixture
                .service
                .accept(Msg {
                    from: "pij-from".into(),
                    to: "pij-native".into(),
                    body: String::new(),
                    msg_id: format!("native-{command}"),
                    from_machine: None,
                    in_reply_to: None,
                    command: Some(command.into()),
                })
                .await
                .expect("explicit refusal receipt");
            assert!(matches!(result.outcome, DeliveryOutcome::Refused { .. }));
        }
        assert_eq!(fixture.queue.live_len(), 1, "only the compact is queued");
        assert!(fixture.tmux.calls().is_empty(), "admission never types");
        assert!(fixture.transport.delivered().is_empty());
    }

    /// F258, and review of #152 (P152-F003, F005). Both claim waits on an
    /// empty inbox are event-driven: twenty idle seconds cost each wait its
    /// first pass and one per [`CLAIM_WAIT_BACKSTOP`], where the native
    /// wait's old 500 ms tick made about forty. A message enqueued after
    /// `off`, while a during-turn claim already waits, is released at the
    /// hand-off with the turn-wait hold, never steered.
    #[tokio::test(start_paused = true)]
    async fn claim_waits_are_event_driven_and_recheck_the_switch_at_hand_off() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::AtomicBool;
        let fixture = fixture(FakeTransport::reachable());
        let mut seat = SeatDescriptor::new("pij-native", Harness::Copilot, "/abs/tree");
        seat.native_extension_delivery = true;
        seat.proc = Some(ProcIdentity {
            pid: 7,
            proc_start: 70,
        });
        seat.harness_session = Some("native-7".into());
        fixture.registry.put(seat.clone()).await.unwrap();
        let identity = NativeInboxIdentity {
            native_session: Some("native-7".into()),
            pid: Some(7),
            proc_start: Some(70),
        };
        let passes = || {
            fixture
                .registry
                .calls()
                .iter()
                .filter(|call| call.as_str() == "get:pij-native")
                .count()
        };
        let idle = Duration::from_secs(20);

        let before = passes();
        let waited = tokio::time::timeout(
            idle,
            fixture
                .service
                .claim_native_inbox(&seat.id, true, &identity),
        )
        .await;
        assert!(waited.is_err(), "nothing to claim");
        let native_passes = passes() - before;

        let steer = Arc::new(AtomicBool::new(true));
        let switch = Arc::clone(&steer);
        let gate = move || {
            let on = switch.load(Ordering::SeqCst);
            Box::pin(async move { Ok(on) })
                as Pin<Box<dyn Future<Output = pij_core::error::Result<bool>> + Send>>
        };
        let before = passes();
        let waited = tokio::time::timeout(
            idle,
            fixture
                .service
                .claim_native_inbox_during_turn(&seat.id, true, &identity, &gate),
        )
        .await;
        assert!(waited.is_err(), "nothing to claim");
        let turn_passes = passes() - before;
        // A pass reads the recipient twice (the loop, then its revalidation),
        // and each request twice before its first pass (the harness check and
        // the receiver attest): 2 + 2 x (1 + 20 s / 15 s) = 6. The old 500 ms
        // tick: about 80.
        let bound = 2 + 2 * (1 + (idle.as_secs() / CLAIM_WAIT_BACKSTOP.as_secs()) as usize);
        assert!(
            native_passes <= bound && turn_passes <= bound,
            "recipient reads in {idle:?} idle: native {native_passes}, during-turn {turn_passes}, bound {bound}"
        );

        let waiting = {
            let (service, seat, identity, gate) = (
                Arc::clone(&fixture.service),
                seat.id.clone(),
                identity.clone(),
                gate.clone(),
            );
            tokio::spawn(async move {
                service
                    .claim_native_inbox_during_turn(&seat, true, &identity, &gate)
                    .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        steer.store(false, Ordering::SeqCst);
        fixture
            .service
            .send("pij-peer".into(), seat.id.clone(), "after off")
            .await
            .unwrap();
        let page = waiting.await.unwrap().unwrap();
        assert!(page.claims.is_empty(), "not steered after off");
        assert_eq!(page.held_reason.as_deref(), Some(TURN_WAIT_HOLD));
        assert!(
            fixture
                .queue
                .peek(&[delivery_kind(&seat.id)])
                .await
                .unwrap()
                .is_some(),
            "released: still queued for the turn's end"
        );
    }

    /// Review of #310 (pij-noble-silkworm): a claim wait wakes on its OWN
    /// seat's events. Messages to another seat publish on the same bus, and
    /// the waiting seat makes no pass for any of them.
    #[tokio::test(start_paused = true)]
    async fn another_seats_messages_do_not_wake_a_claim_wait() {
        let fixture = fixture(FakeTransport::reachable());
        let native = |id: &str, pid: u32| {
            let mut seat = SeatDescriptor::new(id, Harness::Copilot, "/abs/tree");
            seat.native_extension_delivery = true;
            seat.proc = Some(ProcIdentity {
                pid,
                proc_start: u64::from(pid) * 10,
            });
            seat.harness_session = Some(format!("native-{pid}"));
            seat
        };
        let waiting = native("pij-waiting", 7);
        let other = native("pij-other", 8);
        fixture.registry.put(waiting.clone()).await.unwrap();
        fixture.registry.put(other.clone()).await.unwrap();
        let identity = NativeInboxIdentity {
            native_session: Some("native-7".into()),
            pid: Some(7),
            proc_start: Some(70),
        };
        let reads = || {
            fixture
                .registry
                .calls()
                .iter()
                .filter(|call| call.as_str() == "get:pij-waiting")
                .count()
        };
        let wait = {
            let (service, seat, identity) = (
                Arc::clone(&fixture.service),
                waiting.id.clone(),
                identity.clone(),
            );
            tokio::spawn(async move { service.claim_native_inbox(&seat, true, &identity).await })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let before = reads();
        for n in 0..5 {
            fixture
                .service
                .send(
                    "pij-peer".into(),
                    other.id.clone(),
                    &format!("not yours {n}"),
                )
                .await
                .unwrap();
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(reads(), before, "another seat's messages woke this wait");
        assert!(!wait.is_finished(), "still waiting, nothing of its own");
        fixture
            .service
            .send("pij-peer".into(), waiting.id.clone(), "yours")
            .await
            .unwrap();
        let page = wait.await.unwrap().unwrap();
        assert_eq!(page.claims.len(), 1, "{:?}", page.held_reason);
        assert_eq!(page.claims[0].message.body, "yours");
    }
}
