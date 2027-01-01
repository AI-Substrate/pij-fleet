//! The daemon: composition root #1.
//!
//! Wires `Arc<dyn Port>` from config, serves HTTP on loopback, and does nothing
//! else — wiring, never business logic. At hello depth it serves `/health` and
//! an NDJSON event stream; the verb surface arrives in later waves, and each
//! route's job is to do ONE cheap statement or enqueue a job (R4).

#![deny(missing_docs)]

pub mod admission;
pub mod auth;
mod auth_recovery;
pub mod background;
pub mod bg_routing;
pub mod cache_proxy;
pub mod carry;
pub mod cheap_return;
mod claude_bind;
pub mod codex_bind;
mod codex_socket;
pub mod community;
mod compaction_wake;
pub mod death_sweep;
pub mod delivery;
pub mod events;
pub mod federation;
pub mod fyi_notes;
mod idle_nudge;
pub mod lifecycle;
mod modal_stall;
pub mod pa_watchdog;
pub mod pairing;
pub mod pane_observer;
pub mod park_notice;
pub mod pointer;
pub mod reaper;
mod registration;
pub mod reported_context;
mod serve;
pub mod session_history;
pub mod session_warmup;
pub mod spawn_waits;
mod supervise;
pub mod transfers;

// u-orchestration's git-facts gatherer: IO belongs at the runtime root, and a
// ninth crate would have been a graph change for one module.
pub mod http;
#[path = "orchestration/repo.rs"]
pub mod orchestration_repo;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use pij_core::config::{AdapterChoice, Config};
use pij_core::error::{PijError, Result};
use pij_core::model::{Event, Harness, ProcIdentity, Seq};
use pij_core::orchestration::OrchestrationService;
use pij_core::ports::{
    HarnessPort, LivenessPort, Queue, Registry, SessionStatusPort, Spine, TmuxPort, Transport,
};
use pij_harnesses::proc::ProcLiveness;
use pij_harnesses::{HarnessRegistry, InteractionGate};
use pij_store::{SqliteQueue, SqliteRegistry, SqliteSpine};
use pij_testkit::fakes::{
    FakeHarness, FakeLiveness, FakeQueue, FakeRegistry, FakeSessionStatus, FakeTmux, FakeTransport,
};
use pij_tmux::TmuxAdapter;
use pij_transport::UdsTransport;

pub use auth::BootKey;

/// The build id reported in the event stream's Hello line.
pub const BUILD: &str = concat!("pij-rs ", env!("CARGO_PKG_VERSION"));

/// The git commit this daemon was built from (`git rev-parse --short=10 HEAD`),
/// stamped by `just rs-install` and `just bounce-rs`; `None` for other builds.
/// The PA digest compares seats' extension builds with it (F113).
pub const BUILD_COMMIT: Option<&str> = option_env!("PIJ_BUILD_COMMIT");

/// What `pij-rs --version` prints after the name: the package version and the
/// commit stamp, `0.1.0 (<commit>)`, or `0.1.0 (unstamped)`. The deploy build
/// (`harness/scripts/release-build.sh`) refuses to hand on a binary whose stamp
/// is not its checkout's commit (F226).
pub static VERSION: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "{} ({})",
        env!("CARGO_PKG_VERSION"),
        BUILD_COMMIT.unwrap_or("unstamped")
    )
});

/// The git tree ids of the extension sources this daemon was built with, in the
/// form the extensions report after ` tree:` in their `extension_build`
/// (ten characters of each id, `+`-joined), stamped by `just rs-install` and
/// `just bounce-rs`; `None` for other builds (F113). Content-addressed, so a
/// merge that does not touch an extension leaves its stamp unchanged.
pub const EXTENSION_TREE_COPILOT: Option<&str> = option_env!("PIJ_EXT_TREE_COPILOT");
/// The OMP (and Pi) extension's: its directory and the one file it imports
/// from outside it (`OUTSIDE_ROOTS` in `.omp/extensions/pij/adapters/extension-build.ts`).
pub const EXTENSION_TREE_OMP: Option<&str> = option_env!("PIJ_EXT_TREE_OMP");

/// The extension source trees a daemon was built with, by extension.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExtensionTrees {
    /// `.copilot/extensions/pij`.
    pub copilot: Option<String>,
    /// `.omp/extensions/pij` and its outside root.
    pub omp: Option<String>,
}

/// File naming the exact process that won the daemon bind.
pub const DAEMON_RUNTIME_FILE: &str = "daemon.runtime.json";

/// One shared grace period for admitted work and both store pools after producers stop,
/// and, separately, for HTTP requests in flight when the stop comes (F242): ample
/// for a local request, whose answer is a store or tmux call away; a stream never
/// ends, so after it the remaining connections are dropped and the stop goes on.
pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Durable process identity and launch facts used by `pij daemon bounce`.
///
/// The pid and start stamp are indivisible: signalling a pid without first
/// matching its start stamp can kill an unrelated process after pid reuse.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct DaemonRuntime {
    /// Process identity observed after this daemon won the bind.
    pub process: ProcIdentity,
    /// The resolved address this process owns.
    pub addr: SocketAddr,
    /// Machine alias used to distinguish local seats in a federated roster.
    pub machine: String,
    /// Whether the daemon was launched with all adapters fake.
    pub offline: bool,
}

/// Everything the routes are allowed to touch: ALL SEVEN ports.
///
/// Seven fields, not two. An earlier version wired only `registry` and `spine`
/// while `offline` was computed from all seven config choices, so selecting a
/// real transport reported `offline=false` while constructing no transport at
/// all — a composition root that lies about what it composed. Found in review.
#[derive(Clone)]
pub struct Services {
    /// Seat roster.
    pub registry: Arc<dyn Registry>,
    /// Append-only history.
    pub spine: Arc<dyn Spine>,
    /// Deferred work.
    pub queue: Arc<dyn Queue>,
    /// Message delivery.
    pub transport: Arc<dyn Transport>,
    /// tmux IO.
    pub tmux: Arc<dyn TmuxPort>,
    /// Shared human-interaction veto for every pane-facing delivery path.
    pub interaction: Arc<InteractionGate>,
    /// Panes whose tap the pane observer could not attach (F112), for the PA digest.
    pub tap_refusals: Arc<pane_observer::TapRefusals>,
    /// What the pane observer has done since start (F258), for `ping`.
    pub observer_counts: Arc<pane_observer::ObserverCounts>,
    /// Each Copilot seat's last lost-login decision (F212), on the monotonic clock.
    pub(crate) auth_recovery: Arc<auth_recovery::Ledger>,
    /// F190: native-session-boundary carries, one at a time.
    pub(crate) carries: Arc<carry::Carries>,
    pub(crate) plugins: Arc<http::plugins::Plugins>,
    /// The commit this daemon was built from ([`BUILD_COMMIT`]), shown in `ping`.
    pub build_commit: Option<String>,
    /// The extension trees this daemon was built with, for the PA digest's
    /// stale-extension check (F113).
    pub extension_trees: ExtensionTrees,
    /// Per-harness adapters, one per `Harness` variant.
    ///
    /// A registry rather than a single `Arc<dyn HarnessPort>`: the wave-0 shape
    /// assumed one fake, but a composite's `kind()` has no truthful value, so
    /// u-harness shipped five adapters and a lookup instead of one adapter
    /// pretending to be all of them.
    /// Wrapped in `Arc` at composition, not in the unit: `Services` is `Clone`
    /// because every route handler holds one, and the registry owns trait
    /// objects that cannot be. Shared ownership is a composition concern.
    pub harnesses: Arc<HarnessRegistry>,
    /// Process liveness.
    pub liveness: Arc<dyn LivenessPort>,
    /// Session facts from harness transcripts, for `pij state`'s `sessionStatus`.
    pub session_status: Arc<dyn SessionStatusPort>,
    /// Context sizes native extensions report at turn boundaries (plan 217):
    /// they fill `session_status`'s unknown context facts.
    pub reported_context: Arc<reported_context::ReportedContext>,
    /// Each seat's last size from the PA watchdog's round, read when a held
    /// large-seat notice flushes (F170).
    pub seat_sizes: Arc<fyi_notes::SeatSizes>,
    /// Launched spawns whose answer to their caller is not settled (F211):
    /// a seat that binds after its spawn failed or never answered is
    /// reported to its parent.
    pub spawn_waits: Arc<spawn_waits::SpawnWaits>,
    /// Usage-limit rejections from harness transcripts (plan 172 R3): the PA
    /// watchdog's limit-reset wake. Blocking; called off the reactor.
    pub usage_limits: Arc<dyn pij_core::usage_limit::UsageLimitSource>,
    /// The ONE delivery path.
    ///
    /// `/v1/send` used to enqueue a private payload shape of its own and
    /// synthesise a `Queued` receipt, which meant the route consulted no routing
    /// policy, no tombstone, no transport, and published no event — and the
    /// payload it wrote could not be decoded by the inbox that read the same
    /// queue. Two halves of one round trip, each tested against itself.
    /// Found by u-extension at compose.
    pub delivery: Arc<delivery::DeliveryService>,
    /// The event bus: publish once, fan out to every subscriber, with a durable
    /// leg on the spine so a subscriber can replay what it missed (u-events).
    ///
    /// Not behind an `AdapterChoice`: it is not one of the seven ports, it is a
    /// service composed FROM one (the spine). There was no `not_yet` refusal to
    /// delete here — its coder said so rather than inventing one.
    pub event_bus: Arc<events::EventBus>,
    /// Governance: batons, projects, streams, ordinals, roles — and the
    /// equivalence merge that stops one seat becoming six descriptors.
    ///
    /// Like the bus, not behind an `AdapterChoice`: it composes existing store
    /// and daemon IO rather than implementing an eighth port, so there was no
    /// refusal to delete.
    pub orchestration: Arc<OrchestrationService>,
    /// Shared asserted-role authority, joined onto local read projections.
    pub roles: Arc<http::role::RoleService>,
    /// Governance records and delivery-receipt projection on the event spine pool.
    pub governance: Arc<http::governance::GovernanceService>,
    /// Durable questions and answers on the shared publication and delivery paths.
    pub decisions: Arc<http::decisions::DecisionService>,
    /// Existing anomaly detector supplied by the shared governance records.
    pub anomalies: Arc<http::anomalies::AnomalyService>,
    /// Persistent detached commands and completion delivery.
    pub background: Arc<background::BackgroundService>,
    /// Row-consistent badge inputs and event freshness, without process fan-out.
    pub status: pij_store::status::SqliteStatus,
    store_pools: [pij_store::StorePool; 2],
    /// Machine-local spawn policy, shared with clients through daemon health.
    pub retired_harnesses: Arc<[Harness]>,
    /// Whether the idle-holder nudge runs ([`pij_core::config::Config::idle_nudge`]).
    pub idle_nudge: bool,
    /// Claude configuration homes whose `sessions/<pid>.json` records the
    /// daemon reads as each Claude process's own report of its conversation.
    pub claude_homes: Arc<[std::path::PathBuf]>,
    /// Where Telegram document sends are staged by content before queueing.
    pub telegram_attachments: PathBuf,
    /// F280: `<state>/harness-alts.toml`, read by a spawn with `--alt` and a
    /// revive of a seat with an alt, never on a tick.
    pub harness_alts: PathBuf,
    /// `pij send-file`'s folder, `<state>/transfers`: files waiting for their
    /// recipient on this machine.
    pub transfers: Arc<transfers::Transfers>,
    /// Which Codex thread each pane runs, read from the pane's own Codex
    /// process (plan 181): the binder's evidence and a Codex caller's check.
    pub codex_threads: Arc<dyn codex_bind::CodexThreads>,
    /// Private app-server sockets, one per launch.
    pub codex_sockets: PathBuf,
    /// ddocs as resolved once at daemon start (plan 190, ruling C10).
    pub ddocs: Arc<community::ddocs::Ddocs>,
    /// The community directory's single writer (plan 190).
    pub community: Arc<community::writer::CommunityWriter>,
    /// Role holding: assign, release and close-ends (plan 195).
    pub directory: Arc<community::directory::DirectoryService>,
    /// gh as resolved once at daemon start, for `pij delivered` (plan 196).
    pub gh: Arc<dyn community::gh::PullRequests>,
    /// How long a compact or close of a role holder waits for its memory turn
    /// (plan 201).
    pub memory_turn_bound: std::time::Duration,
    /// Seats with a memory turn pending: one at a time per seat (plan 201),
    /// each with what it holds and when its bound passes (F194).
    pub memory_turns: Arc<
        std::sync::Mutex<std::collections::BTreeMap<String, crate::http::memory_turn::PendingTurn>>,
    >,
    /// How long an idle must hold before it ends a memory turn (F207):
    /// [`http::memory_turn::SETTLE`]; tests shorten it.
    pub memory_turn_settle: std::time::Duration,
    /// Seats a held close has just tombstoned, by pane: each may still write
    /// its memory note for [`http::memory_turn::NOTE_GRACE`] (F207).
    pub memory_note_grace: Arc<
        std::sync::Mutex<std::collections::BTreeMap<String, crate::http::memory_turn::NoteGrace>>,
    >,
    /// Whether this daemon is running entirely on fakes.
    pub offline: bool,
    /// The cache-proxy status client and watch memory (plan 229); its URL is
    /// read once at daemon start.
    pub cache_proxy: Arc<cache_proxy::CacheProxy>,
}

impl Services {
    /// Opt-in watchdog rows, on the spine pool that holds the other
    /// orchestration records (roles, batons, streams).
    pub fn watchdogs(&self) -> pij_store::SqliteOrchestration {
        pij_store::SqliteOrchestration::new(self.store_pools[0].clone())
    }

    /// The default opt-in interval: the PA interval (`PIJ_RS_WATCHDOG_SECS`,
    /// else the configured 20 minutes).
    pub fn watchdog_default_secs(&self) -> u64 {
        let configured = pij_core::config::Config::default().watchdog_interval_secs;
        pa_watchdog::interval_secs(configured).unwrap_or(configured)
    }
}

/// A running daemon.
pub struct Daemon {
    /// Where it is actually listening — resolved, so a `:0` config becomes a
    /// real port a client can be told about.
    pub addr: SocketAddr,
    /// The second, non-loopback listener: absent, listening, or refused/failed
    /// with the reason (the daemon then serves loopback only).
    pub remote: http::RemoteListener,
    /// The per-boot bearer key.
    pub key: BootKey,
    event_bus: Arc<events::EventBus>,
    delivery: Arc<delivery::DeliveryService>,
    store_pools: [pij_store::StorePool; 2],
    /// Stops every listener; one signal, so no listener outlives another.
    shutdown: tokio::sync::watch::Sender<bool>,
    joined: tokio::task::JoinHandle<std::result::Result<(), String>>,
    listener_failure: tokio::sync::watch::Receiver<Option<String>>,
    /// Owned so it cannot outlive the boot that started it: a worker still
    /// forwarding for a daemon that has stopped serving is a process nobody can
    /// see and nothing can stop.
    federation_worker: federation::FederationWorker,
    drain_loop: lifecycle::TickLoop,
    bind_loop: lifecycle::TickLoop,
    background_loop: lifecycle::TickLoop,
    death_sweep_loop: lifecycle::TickLoop,
    pa_watchdog_loop: lifecycle::TickLoop,
    /// The cache-proxy watch (plan 229): one status read every 30 s.
    cache_proxy_loop: lifecycle::TickLoop,
    /// Owned so no tap outlives the daemon that attached it: `shutdown` joins an
    /// in-flight observation and DETACHES every pane. A tap left open is a
    /// `pipe-pane` writing into a sink nobody drains.
    pane_observer: pane_observer::PaneObserverLoop,
    /// Telegram / background / chore consumers. Owned so their claims stop with
    /// the daemon: a sidecar loop outliving its daemon would keep claiming queue
    /// rows a successor has already taken.
    sidecars: pij_sidecars::SidecarHandles,
    governance_shutdown: tokio::sync::oneshot::Sender<()>,
    /// Supervised: restarts after any failure and returns only on shutdown.
    governance_observer: tokio::task::JoinHandle<()>,
    /// One-shot warming of live seats' session cursors; aborted if still running.
    session_warmup: tokio::task::JoinHandle<()>,
    /// Sender notices for parked deliveries; aborted, then joined, at shutdown.
    park_notices: tokio::task::JoinHandle<()>,
    /// F261: decides each Copilot lease lapse (event-driven); aborted, then
    /// joined, at shutdown.
    extension_lost: tokio::task::JoinHandle<()>,
    /// Its tmux client, released FIRST at shutdown, alongside the stop of every
    /// worker and before the HTTP drain can hold anything, so `_pij` is handled
    /// before the control client goes (F238, F242).
    tmux: Arc<dyn TmuxPort>,
    /// Told first at shutdown that the daemon is stopping, so no spawn starts
    /// during the drain (F255).
    spawn_waits: Arc<spawn_waits::SpawnWaits>,
}

impl Daemon {
    /// Persist and broadcast one event through this daemon's configured spine.
    ///
    /// # Errors
    /// Store failures, or an event that already carries a sequence.
    pub async fn publish_event(&self, event: Event) -> Result<Seq> {
        self.event_bus.publish(event).await
    }

    /// Wait for a listener task to end before an orderly shutdown.
    pub async fn wait_for_listener_failure(&mut self) -> Option<String> {
        loop {
            if let Some(reason) = self.listener_failure.borrow().clone() {
                return Some(reason);
            }
            if self.listener_failure.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Ask the server to stop, and wait for it.
    ///
    /// # Errors
    /// [`PijError::Adapter`] when the server task panicked.
    pub async fn shutdown(self) -> Result<()> {
        // Signal HTTP and poll every worker shutdown together. Each worker's
        // shutdown future sends its stop before awaiting its join, so no slow
        // HTTP drain can leave queue workers claiming new rows in the meantime.
        // The tmux control client is released as soon as the pane observer
        // has detached its taps (F242, F267 step 3): its teardown never waits
        // behind the HTTP drain, which a stream holds for all of
        // SHUTDOWN_DRAIN_TIMEOUT.
        // F255: no spawn starts once the stop begins, and every launch already
        // past its check writes its row before anything else stops (R309-01:
        // its task holds the spawn lock until then, and `stop` takes it), with
        // tmux still up. Bounded: a wedged launch never wedges the stop, and
        // one that outlasts the bound is named (F264): its pane may then have
        // no row, and the next daemon cannot find it by its key. A keyed caller
        // cut off in its wait sends it again to the next daemon, which answers
        // with that row's seat.
        // F267: every phase logs as it starts and as it ends, with its time, so
        // a stop that hangs names the phase it hangs in.
        let launches = phase("spawn launches (SpawnWaits::stop)", async {
            tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, self.spawn_waits.stop()).await
        })
        .await;
        if launches.is_err() {
            eprintln!(
                "pij-rs: stopping without waiting longer for a spawn launch to write its row \
                 ({SHUTDOWN_DRAIN_TIMEOUT:?}): {}; if its pane exists with no seat row, close it \
                 by hand",
                self.spawn_waits
                    .launching()
                    .unwrap_or_else(|| "a launch that did not name itself".to_string())
            );
        }
        let _ = self.shutdown.send(true);
        // F267 step 3 (N324-02): a phase's task starts with its operation, so
        // its logged time is that operation's own, not what was left of it
        // when the join below began. The HTTP drain begins with the stop
        // just sent.
        let joined = self.joined;
        let served = spawn_phase("http drain (claim waits, streams)", async move {
            let result = joined.await.map_err(|error| PijError::Adapter {
                adapter: "daemon".to_string(),
                message: format!("the server task did not stop cleanly: {error}"),
            })?;
            result.map_err(|message| PijError::Adapter {
                adapter: "daemon/listener".to_string(),
                message,
            })
        });
        let _ = self.governance_shutdown.send(());
        self.session_warmup.abort();
        self.park_notices.abort();
        // A cancelled notice task is the expected join outcome; any admitted
        // publication it started is drained by the event-bus flush below. A park
        // that commits after this abort is not lost: the next boot's sweep
        // notifies it (`park_notice::LOOKBACK_MS`), and a notice admitted twice
        // is impossible because its id is derived from the parked job.
        let _ = phase("park notices", self.park_notices).await;
        // F261: a lapse decision cut here is decided by nobody. A restart it
        // had queued is a durable control; its recovery event is the brake
        // the next daemon reads.
        self.extension_lost.abort();
        let _ = phase("lapse follower", self.extension_lost).await;
        // F267 step 2: each phase runs in its own task, so one that blocks its
        // thread (a synchronous tmux launch, say) cannot hold the others back,
        // and each logs its own end. Polled together by one `join!`, they all
        // logged the end of the slowest (11305 ms each, 2026-11-21 11:41:48).
        // F267 step 3: the tmux control client is released once the pane
        // observer has detached its taps, so the detach reads over it rather
        // than forking each read (F242 still holds: the release never waits
        // behind the HTTP drain). The observer runs in a task of its own
        // inside this one, so its panic is its error and the release still
        // runs. A tmux read after the release (a worker's last tick, a request
        // still in flight) forks one client, as any read does without a
        // control client.
        let pane_observer = self.pane_observer;
        let tmux = Arc::clone(&self.tmux);
        let observed_then_released = spawn_task("tmux control release", async move {
            let observed = spawn_phase("pane observer", pane_observer.shutdown()).await;
            let released = timed(
                "tmux control release",
                tokio::task::spawn_blocking(move || tmux.release_control()),
            )
            .await;
            (observed, released)
        });
        let governance_observer = self.governance_observer;
        let (
            served,
            drained,
            bound,
            observed_then_released,
            forwarded,
            background,
            deaths,
            watchdog,
            proxy_watch,
            sidecars,
            governance,
        ) = tokio::join!(
            served,
            spawn_phase("delivery drain loop", self.drain_loop.shutdown()),
            spawn_phase("bind loop", self.bind_loop.shutdown()),
            observed_then_released,
            spawn_phase("federation worker", self.federation_worker.shutdown()),
            spawn_phase("background loop", self.background_loop.shutdown()),
            spawn_phase("death sweep", self.death_sweep_loop.shutdown()),
            spawn_phase("pa watchdog", self.pa_watchdog_loop.shutdown()),
            spawn_phase("cache-proxy watch", self.cache_proxy_loop.shutdown()),
            spawn_phase("sidecars", self.sidecars.shutdown()),
            spawn_phase("governance observer", async move {
                governance_observer
                    .await
                    .map_err(|error| PijError::Adapter {
                        adapter: "daemon/governance".to_string(),
                        message: format!("delivery observer task failed: {error}"),
                    })
            }),
        );
        // A release that panicked is the client's teardown lost, not the
        // stop's: the process exit ends the client either way.
        let observed = observed_then_released.and_then(|(observed, _released)| observed);
        // Join work we own first. Both this join and physical pool cleanup share
        // one deadline: leaked leases must never turn stop into another wedge.
        let deadline = tokio::time::Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
        let admitted = phase(
            "delivery and event flush",
            tokio::time::timeout_at(deadline, async {
                let admitted = self.delivery.flush().await;
                self.event_bus.flush().await;
                admitted
            }),
        )
        .await;
        let (spine_closed, background_closed) = phase("store close", async {
            tokio::join!(
                pij_store::migrate::close(&self.store_pools[0], deadline),
                pij_store::migrate::close(&self.store_pools[1], deadline),
            )
        })
        .await;
        if admitted.is_err() || !spine_closed || !background_closed {
            // Role-labelled counts may refer to the same configured pool.
            let checked_out = |pool: &pij_store::StorePool| {
                u64::from(pool.size()).saturating_sub(pool.num_idle() as u64)
            };
            eprintln!(
                "pij-rs shutdown drain expired after {}ms; spine_checked_out={} background_checked_out={}; continuing shutdown",
                SHUTDOWN_DRAIN_TIMEOUT.as_millis(),
                checked_out(&self.store_pools[0]),
                checked_out(&self.store_pools[1]),
            );
        }
        if let Ok(admitted) = admitted {
            admitted?;
        }
        served?.0?;
        drained?.0?;
        bound?.0?;
        observed?.0?;
        governance?.0?;
        background?.0?;
        deaths?.0?;
        watchdog?.0?;
        proxy_watch?.0?;
        sidecars?;
        forwarded?.0
    }
}

/// F267: one shutdown phase, logged as it starts and as it ends with its
/// time in ms. Two lines per phase per stop; nothing at run time.
async fn phase<T>(name: &str, work: impl std::future::Future<Output = T>) -> T {
    timed(name, work).await.0
}

async fn timed<T>(
    name: &str,
    work: impl std::future::Future<Output = T>,
) -> (T, std::time::Duration) {
    let started = std::time::Instant::now();
    eprintln!("pij-rs shutdown: {name}: started");
    let done = work.await;
    let took = started.elapsed();
    eprintln!(
        "pij-rs shutdown: {name}: ended after {}ms",
        took.as_millis()
    );
    (done, took)
}

/// F267 step 2: [`phase`] in its own task, started now: a phase that blocks
/// its thread holds back only itself, and its end is its own. Its output and
/// its own time; a phase that panicked is an error naming it.
fn spawn_phase<T: Send + 'static>(
    name: &'static str,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> impl std::future::Future<Output = Result<(T, std::time::Duration)>> {
    spawn_task(name, timed(name, work))
}

/// `work` in its own task, started now, owned by the returned future.
///
/// F267 step 3 (N324-01): dropping that future (a cancelled stop) aborts the
/// task at its next await, so a cancelled stop leaves no phase of itself
/// running on. A blocking call already on its thread (the control client's
/// release) still runs to its end: `spawn_blocking` work cannot be aborted.
fn spawn_task<T: Send + 'static>(
    name: &'static str,
    work: impl std::future::Future<Output = T> + Send + 'static,
) -> impl std::future::Future<Output = Result<T>> {
    let mut task = AbortOnDrop(tokio::spawn(work));
    async move {
        (&mut task.0).await.map_err(|error| PijError::Adapter {
            adapter: "daemon".to_string(),
            message: format!("the shutdown phase {name} did not finish: {error}"),
        })
    }
}

/// A task that ends when its handle is dropped (a no-op once it has ended).
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl std::fmt::Debug for Daemon {
    /// Hand-written because the worker handles are not `Debug` and a boot is a
    /// thing tests `expect_err` on. Prints what an operator would ask.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Daemon")
            .field("addr", &self.addr)
            .field("key", &self.key.path)
            .finish_non_exhaustive()
    }
}

/// Build the services this config asks for.
///
/// **Fake is the default**, so a fresh checkout boots with no database, no tmux
/// and no network. A real adapter is opted into per port, which means a test can
/// make exactly one thing real.
///
/// # Errors
/// [`PijError`] from whichever real adapter refuses to start.
pub async fn build_services(config: &Config, pane_signal_dir: &Path) -> Result<Services> {
    if config.adapters.registry.is_real() && !config.adapters.spine.is_real() {
        return Err(PijError::Adapter {
            adapter: "daemon/config".to_string(),
            message: "E-RS-BACKEND-PAIR: Real Registry requires Real Spine for atomic one-writer ordering; select both real or use coherent in-memory persistence".to_string(),
        });
    }
    // ONE pool, shared by every real store adapter (lynx's cross-government
    // comparison, wave-3 compose fix). This opened the store three times: three
    // connection pools, three sets of connections, three boot self-migrations
    // racing each other on first run — for one file.
    //
    // The trait split is unchanged and is the point: Registry, Spine and Queue
    // stay three ports with three implementations. What they share is the
    // CONNECTION, which is a resource, not a contract.
    let persistent_pool = if needs_store(config) {
        Some(pij_store::open(&config.store_path).await?)
    } else {
        None
    };
    let background_pool = match &persistent_pool {
        Some(pool) => pool.clone(),
        None => pij_store::open("").await?,
    };
    let pool = |name: &str| -> Result<pij_store::StorePool> {
        persistent_pool.clone().ok_or_else(|| PijError::Adapter {
            adapter: format!("daemon/{name}"),
            message: "a real adapter was selected but no store was opened".to_string(),
        })
    };

    // Fake persistence is explicitly one in-memory SQL sequence domain, so
    // atomic governance callbacks and ordinary events replay the same history.
    // A real queue may retain its independently configured persistent pool.
    let spine_pool = if config.adapters.spine.is_real() {
        pool("spine")?
    } else {
        pij_store::open("").await?
    };
    let raw_spine: Arc<dyn Spine> = Arc::new(SqliteSpine::new(spine_pool.clone()));
    let event_bus = Arc::new(events::EventBus::new(
        raw_spine,
        config.event_buffer_capacity,
    )?);
    let registry: Arc<dyn Registry> = match config.adapters.registry {
        AdapterChoice::Fake => Arc::new(events::PublishedFakeRegistry::new(
            Arc::new(FakeRegistry::new()),
            event_bus.clone(),
        )),
        AdapterChoice::Real => Arc::new(SqliteRegistry::new(pool("registry")?, event_bus.clone())),
    };
    let spine: Arc<dyn Spine> = event_bus.clone();
    let queue: Arc<dyn Queue> = match config.adapters.queue {
        AdapterChoice::Fake => Arc::new(FakeQueue::new(config.delivered_id_capacity)?),
        AdapterChoice::Real => Arc::new(
            SqliteQueue::new(
                pool("queue")?,
                config.claim_lease_secs,
                config.delivered_id_capacity,
            )?
            .with_native_hold_secs(config.native_hold_secs)
            .with_plugin_dir(
                pane_signal_dir
                    .parent()
                    .unwrap_or(Path::new("."))
                    .join("bg"),
            )
            .await,
        ),
    };

    // Every port is real-capable. The real socket transport remains closed for
    // unstamped seats, while the spawn path now truthfully stamps `Some(true)`
    // only when Claude's inbound-accept setting was emitted in its argv.
    let transport: Arc<dyn Transport> = match config.adapters.transport {
        AdapterChoice::Fake => Arc::new(FakeTransport::reachable()),
        // Plan 218: the peer's start is read in-process (no `ps`). Every
        // Claude home's sessions are searched, `~/.claude` always, so an
        // alt-home seat (`CLAUDE_CONFIG_DIR=~/.claude-alt`) is reached on its
        // socket too, whatever home this daemon's own environment names.
        AdapterChoice::Real => Arc::new(UdsTransport::new(
            pij_harnesses::claude_session_homes(),
            Arc::new(pij_harnesses::proc::observed_start),
        )?),
    };
    // The retired TS daemon's legacy tap root is no longer wired in: nothing
    // writes it, and checking it ran a whole-machine `ps` census on every
    // observer tick for a pane it matched (F112).
    let tmux: Arc<dyn TmuxPort> = match config.adapters.tmux {
        AdapterChoice::Fake => Arc::new(FakeTmux::new()),
        AdapterChoice::Real => Arc::new(match &config.tmux_server {
            Some(server) => TmuxAdapter::for_server(server, pane_signal_dir),
            None => TmuxAdapter::new(pane_signal_dir),
        }),
    };
    // One politeness gate, shared by direct delivery, queued retries, and the
    // pane observer that supplies its composer evidence.
    //
    // Plan 136: the gate and the register response answer with the SAME grace,
    // resolved once by `http::resolve_typing_grace_ms`. The idle window stays a
    // separate setting — an operator who chose `interaction_idle_ms` did not
    // choose this, and collapsing them would silently replace their number.
    let interaction = Arc::new(InteractionGate::with_typing_grace(
        Arc::clone(&tmux),
        Duration::from_millis(config.interaction_idle_ms),
        crate::http::resolve_typing_grace_ms(),
    ));
    // WIRED, wave 2 (u-harness). The refusal this replaces is gone.
    let harnesses = Arc::new(match config.adapters.harness {
        AdapterChoice::Fake => HarnessRegistry::new([
            Arc::new(FakeHarness::new(Harness::Claude)) as Arc<dyn HarnessPort>,
            Arc::new(FakeHarness::new(Harness::Copilot)),
            Arc::new(FakeHarness::new(Harness::Codex)),
            Arc::new(FakeHarness::new(Harness::Pi)),
            Arc::new(FakeHarness::new(Harness::Omp)),
        ])?,
        AdapterChoice::Real => HarnessRegistry::real(tmux.clone()),
    });
    // WIRED, wave 1 (u-liveness). The refusal this replaces is gone; the recipe
    // came from the unit's public doc comment, and the PM pastes it — one mind at
    // convergence, four worktrees at edit time.
    let liveness: Arc<dyn LivenessPort> = match config.adapters.liveness {
        AdapterChoice::Fake => Arc::new(FakeLiveness::new()),
        AdapterChoice::Real => Arc::new(ProcLiveness::new()),
    };
    let codex_threads: Arc<dyn codex_bind::CodexThreads> = match config.adapters.harness {
        AdapterChoice::Fake => Arc::new(codex_bind::NoCodexThreads),
        AdapterChoice::Real => Arc::new(codex_bind::PaneCodexThreads::new(
            Arc::clone(&tmux),
            Arc::clone(&liveness),
        )),
    };
    // Stateful: the real source keeps one transcript read position per seat, so
    // it is composed once here and shared by every request.
    let transcripts: Arc<dyn SessionStatusPort> = match config.adapters.session_status {
        AdapterChoice::Fake => Arc::new(FakeSessionStatus::new()),
        AdapterChoice::Real => Arc::new(pij_unisphere::UnisphereSessionStatus::with_roots(
            session_roots(),
        )),
    };
    let reported_context = Arc::new(reported_context::ReportedContext::default());
    let session_status: Arc<dyn SessionStatusPort> = Arc::new(
        reported_context::WithReportedContext::new(transcripts, Arc::clone(&reported_context)),
    );
    // Follows the session-status choice: a daemon that reads no transcripts
    // reads no quota records either.
    let usage_limits: Arc<dyn pij_core::usage_limit::UsageLimitSource> =
        match config.adapters.session_status {
            AdapterChoice::Fake => Arc::new(pij_core::usage_limit::NoUsageLimits),
            AdapterChoice::Real => Arc::new(pij_harnesses::ClaudeUsageLimits::new(
                pij_harnesses::claude_homes(),
            )),
        };

    let orchestration = Arc::new(OrchestrationService::new());

    let seat_sizes = Arc::new(fyi_notes::SeatSizes::default());
    let delivery = Arc::new(
        delivery::DeliveryService::new(
            Arc::clone(&registry),
            Arc::clone(&queue),
            Arc::clone(&transport),
            Arc::clone(&interaction),
            Arc::clone(&event_bus),
        )?
        .with_recovery_backends(config.adapters.queue, config.adapters.spine)
        .with_notes(Arc::new(fyi_notes::StoreNotes::new(
            Arc::clone(&registry),
            pij_store::SqliteOrchestration::new(spine_pool.clone()),
            Arc::clone(&seat_sizes),
        ))),
    );
    let roles = Arc::new(http::role::RoleService::new(
        Arc::clone(&registry),
        pij_store::SqliteOrchestration::new(spine_pool.clone()),
        Arc::clone(&event_bus),
    ));
    let decisions = Arc::new(http::decisions::DecisionService::new(
        pij_store::SqliteOrchestration::new(spine_pool.clone()),
        Arc::clone(&registry),
        Arc::clone(&event_bus),
        Arc::clone(&delivery),
        config.adapters.queue,
        config.adapters.spine,
    ));
    let anomalies = Arc::new(http::anomalies::AnomalyService::new(
        pij_store::SqliteOrchestration::new(spine_pool.clone()),
        Arc::clone(&registry),
        Arc::clone(&event_bus),
        Arc::clone(&liveness),
    ));
    let status = pij_store::status::SqliteStatus::new(
        spine_pool.clone(),
        config.adapters.registry.is_real() && config.adapters.spine.is_real(),
    );
    let store_pools = [spine_pool.clone(), background_pool.clone()];
    let bg_routing = Arc::new(bg_routing::DaemonColdRouting::new(
        Arc::clone(&registry),
        Arc::clone(&session_status),
        pij_store::SqliteOrchestration::new(spine_pool.clone()),
        Arc::clone(&queue),
    ));
    let directory_store = pij_store::SqliteOrchestration::new(spine_pool.clone());
    let governance = Arc::new(http::governance::GovernanceService::new(
        pij_store::SqliteOrchestration::new(spine_pool),
        Arc::clone(&event_bus),
        pane_signal_dir.join("governance-packets"),
    ));
    let background = Arc::new(background::BackgroundService::new(
        pij_store::background::SqliteBackground::new(background_pool),
        background::BackgroundPorts {
            registry: Arc::clone(&registry),
            liveness: Arc::clone(&liveness),
            delivery: Arc::clone(&delivery),
            event_bus: Arc::clone(&event_bus),
            routing: bg_routing,
        },
        pane_signal_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("bg"),
        config.bind_addr.clone(),
    ));

    let ddocs = Arc::new(community::ddocs::Ddocs::from_env());
    let community_writer = Arc::new(community::writer::CommunityWriter::new(
        Arc::clone(&ddocs) as Arc<dyn community::ddocs::Validator>,
        community::layout::schema_copies(),
        &community::writer::LOCK_RETRY,
    ));
    // Ruling C6: an assign drains the role's queued requests (plan 199).
    // It drains through the built services, so it is bound to them below.
    let role_queue = Arc::new(delivery::role_send::RoleQueueDrain::new());
    let directory = Arc::new(community::directory::DirectoryService::new(
        Arc::clone(&community_writer),
        directory_store,
        Arc::clone(&event_bus),
        Arc::clone(&role_queue) as Arc<dyn community::directory::AfterAssign>,
        Arc::clone(&tmux),
    ));
    let spawn_waits = Arc::new(spawn_waits::SpawnWaits::new(Arc::new(
        spawn_waits::ParentNotice::new(
            Arc::clone(&registry),
            Arc::clone(&event_bus),
            Arc::clone(&delivery),
        ),
    )));
    let services = Services {
        registry,
        spine,
        event_bus,
        orchestration,
        queue,
        transport,
        tmux,
        interaction,
        tap_refusals: Arc::new(pane_observer::TapRefusals::new()),
        observer_counts: Arc::new(pane_observer::ObserverCounts::new()),
        auth_recovery: Arc::new(auth_recovery::Ledger::new()),
        carries: Arc::default(),
        plugins: Arc::new(http::plugins::Plugins::new(
            pane_signal_dir.parent().unwrap_or(Path::new(".")),
        )),
        build_commit: BUILD_COMMIT.map(str::to_string),
        extension_trees: ExtensionTrees {
            copilot: EXTENSION_TREE_COPILOT.map(str::to_string),
            omp: EXTENSION_TREE_OMP.map(str::to_string),
        },
        harnesses,
        liveness,
        session_status,
        reported_context,
        seat_sizes,
        spawn_waits,
        usage_limits,
        delivery,
        roles,
        governance,
        decisions,
        anomalies,
        background,
        status,
        store_pools,
        retired_harnesses: config.retired_harnesses.clone().into(),
        idle_nudge: config.idle_nudge,
        claude_homes: pij_harnesses::claude_homes().into(),
        // Beside the sidecars' own state (`<state>/sidecars`), as `bg` is.
        telegram_attachments: pane_signal_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("sidecars")
            .join(pij_sidecars::telegram::ATTACHMENTS_DIR),
        harness_alts: pij_harnesses::alts::path(
            pane_signal_dir.parent().unwrap_or_else(|| Path::new(".")),
        ),
        transfers: Arc::new(transfers::Transfers::from_env(
            pane_signal_dir
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(transfers::DIR),
        )),
        codex_threads,
        codex_sockets: pane_signal_dir
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("codex"),
        ddocs,
        community: community_writer,
        directory,
        gh: Arc::new(community::gh::Gh::from_env()),
        memory_turn_bound: {
            let (bound, warning) = http::memory_turn::bound_from(
                std::env::var(http::memory_turn::BOUND_ENV).ok().as_deref(),
            );
            if let Some(warning) = warning {
                eprintln!("pij-rs: {warning}");
            }
            bound
        },
        memory_turns: Arc::default(),
        memory_turn_settle: http::memory_turn::SETTLE,
        memory_note_grace: Arc::default(),
        offline: config.is_fully_offline(),
        cache_proxy: Arc::new(cache_proxy::CacheProxy::from_env()),
    };
    role_queue.bind(services.clone());
    Ok(services)
}

/// Does this config select any adapter that needs the store open?
fn needs_store(config: &Config) -> bool {
    let a = &config.adapters;
    a.registry.is_real() || a.spine.is_real() || a.queue.is_real()
}

// `not_yet` is GONE. It was the refusal a `Real` adapter returned before its wave
// shipped — "this daemon will not pretend to have wired something it has not" —
// and with u-uds composed there is no port left that can be selected and not
// built. All seven are real-capable.
//
// The scaffold is deleted rather than kept "in case": a helper with no callers is
// a claim that some port might still be missing, and the next reader would have to
// check.

fn start_resilient_delivery_drain(
    drain: Arc<pointer::DrainWorker>,
    delivery: Arc<delivery::DeliveryService>,
    interval: lifecycle::TickInterval,
) -> lifecycle::TickLoop {
    let deadlines = Arc::clone(&delivery);
    lifecycle::TickLoop::start_validated_with_wake(
        interval,
        move || {
            let drain = Arc::clone(&drain);
            let delivery = Arc::clone(&delivery);
            async move {
                // SURVIVE errors, for the same reason the federation worker does
                // (review F2). TickLoop terminates on an Err, and a seat exiting
                // with queued mail is ROUTINE: one dead pane between the registry
                // read and the submit would have ended all below-socket delivery
                // for the daemon's lifetime — no pointers, no commands, no socket
                // bodies — silently, until someone restarted it.
                if let Err(error) = delivery.reconcile_native_receivers().await {
                    eprintln!("pij-rs native receiver reconciliation: {error}");
                }
                if let Err(error) = drain.drain_once().await {
                    eprintln!("pij-rs drain: {error}");
                }
                Ok(())
            }
        },
        move || {
            let delivery = Arc::clone(&deadlines);
            async move { delivery.wait_native_receiver_deadline().await }
        },
    )
}

fn start_resilient_binders(
    claude: Arc<claude_bind::ClaudeBinder>,
    codex: Arc<codex_bind::CodexBinder>,
    interval: lifecycle::TickInterval,
) -> lifecycle::TickLoop {
    lifecycle::TickLoop::start_validated(interval, move || {
        let claude = Arc::clone(&claude);
        let codex = Arc::clone(&codex);
        async move {
            if let Err(error) = claude.bind_once().await {
                eprintln!("pij-rs claude binder: {error}");
            }
            if let Err(error) = codex.bind_once().await {
                eprintln!("pij-rs codex binder: {error}");
            }
            Ok(())
        }
    })
}

fn write_runtime_record(state_dir: &Path, runtime: &DaemonRuntime) -> Result<PathBuf> {
    use std::io::Write;

    let bytes = serde_json::to_vec(runtime).map_err(|error| PijError::Adapter {
        adapter: "daemon/lifecycle".to_string(),
        message: format!("could not encode daemon runtime record: {error}"),
    })?;
    let path = state_dir.join(DAEMON_RUNTIME_FILE);
    let staged = state_dir.join(format!(
        ".{DAEMON_RUNTIME_FILE}.{}.{}.tmp",
        runtime.process.pid, runtime.process.proc_start
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staged)
        .map_err(|error| PijError::Adapter {
            adapter: "daemon/lifecycle".to_string(),
            message: format!("could not stage {}: {error}", staged.display()),
        })?;
    if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(&staged);
        return Err(PijError::Adapter {
            adapter: "daemon/lifecycle".to_string(),
            message: format!("could not write {}: {error}", staged.display()),
        });
    }
    std::fs::rename(&staged, &path).map_err(|error| {
        let _ = std::fs::remove_file(&staged);
        PijError::Adapter {
            adapter: "daemon/lifecycle".to_string(),
            message: format!("could not publish {}: {error}", path.display()),
        }
    })?;
    Ok(path)
}

fn local_addr(listener: &tokio::net::TcpListener) -> Result<SocketAddr> {
    listener.local_addr().map_err(|error| PijError::Adapter {
        adapter: "daemon".to_string(),
        message: format!("could not resolve the bound address: {error}"),
    })
}

async fn bind_one(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(addr).await
}

fn bind_failure(addr: SocketAddr, error: &std::io::Error) -> PijError {
    PijError::Adapter {
        adapter: "daemon".to_string(),
        message: format!("could not bind {addr} ({error}) — another daemon may already hold it"),
    }
}

/// Bind loopback (fatal on failure) and, when `requested` is not loopback, the
/// remote listener `check_bind` allows (best effort). A wildcard address
/// already covers loopback, so it is ONE listener when it binds.
async fn bind_listeners(
    requested: SocketAddr,
    paired: bool,
    insecure: Option<pij_core::config::InsecureOptIn>,
) -> Result<(
    tokio::net::TcpListener,
    Option<tokio::net::TcpListener>,
    http::RemoteListener,
)> {
    // 127.0.0.1 is ALWAYS bound (review F04): `--bind` only ever ADDS a
    // listener (::1, another loopback, a Tailscale address), never replaces
    // the IPv4 loopback every local client and hook defaults to.
    let loopback = SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), requested.port());
    if requested.ip() == loopback.ip() {
        let listener = bind_one(requested)
            .await
            .map_err(|error| bind_failure(requested, &error))?;
        return Ok((listener, None, http::RemoteListener::None));
    }
    let policy = http::check_bind(requested, paired, insecure);
    // The IPv4 wildcard already serves 127.0.0.1, and Linux refuses a second
    // listener on 127.0.0.1 beside it, so it is the one listener when it binds.
    if requested.ip() == std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED) {
        let remote = match policy {
            Err(refusal) => http::RemoteListener::Refused(refusal.to_string()),
            Ok(exposure) => match bind_one(requested).await {
                Ok(listener) => {
                    let addr = local_addr(&listener)?;
                    return Ok((
                        listener,
                        None,
                        http::RemoteListener::Listening { addr, exposure },
                    ));
                }
                Err(error) => {
                    http::RemoteListener::Failed(format!("could not bind {requested} ({error})"))
                }
            },
        };
        let listener = bind_one(loopback)
            .await
            .map_err(|error| bind_failure(loopback, &error))?;
        return Ok((listener, None, remote));
    }
    let listener = bind_one(loopback)
        .await
        .map_err(|error| bind_failure(loopback, &error))?;
    // Same port as loopback, so `:0` in tests yields one port on both.
    let remote_addr = SocketAddr::new(requested.ip(), local_addr(&listener)?.port());
    let remote = match policy {
        Err(refusal) => http::RemoteListener::Refused(refusal.to_string()),
        Ok(exposure) => match bind_one(remote_addr).await {
            Ok(remote_listener) => {
                let addr = local_addr(&remote_listener)?;
                return Ok((
                    listener,
                    Some(remote_listener),
                    http::RemoteListener::Listening { addr, exposure },
                ));
            }
            Err(error) => {
                http::RemoteListener::Failed(format!("could not bind {remote_addr} ({error})"))
            }
        },
    };
    Ok((listener, None, remote))
}

/// Boot the daemon: stage the key, BIND, build, publish, serve.
///
/// The ORDER is the security property, and it has been sharpened twice.
///
/// Review's first pass: staging before the bind and publishing after means a boot
/// that loses the port race cannot overwrite the running daemon's credential,
/// while the key is still in place before any request is answered (`bind` opens
/// the socket; nothing is served until `axum::serve`). See [`auth`].
///
/// **The second: BIND BEFORE ANY MUTATING STEP** (lynx's row-80 trap, ruled a
/// boot invariant by the prime). `build_services` opens the store, and opening
/// the store RUNS MIGRATIONS — which used to happen before the bind. A second
/// daemon starting against the same store therefore migrated the schema and only
/// then discovered it had lost the port race. Migrations are one-way: a newer
/// binary losing the race would still have upgraded the schema underneath the
/// running older daemon, which had already passed its own version check.
///
/// The bind is the cheapest possible test of "am I allowed to exist", so it goes
/// first. Staging the key stays above it because a staged key is inert — a unique
/// 0600 name nothing reads until `publish`.
///
/// # Errors
/// [`PijError::Adapter`] when the key cannot be written or the port refuses.
pub async fn boot(config: &Config, state_dir: PathBuf) -> Result<Daemon> {
    let state_dir = std::path::absolute(state_dir).map_err(|error| PijError::Adapter {
        adapter: "daemon".into(),
        message: format!("could not resolve daemon state directory: {error}"),
    })?;
    // 1. Stage the key 0600 under a unique name. NOT published, and NOT a
    //    mutation of any shared resource: a boot that fails below must not touch
    //    a running daemon's credential.
    let staged = auth::stage_key(&state_dir)?;
    let token = staged.token().to_string();

    // 1b. The pairing, validated BEFORE the bind (plan 164 rulings 2, 3): every
    //     peer key maps to one alias, no two peers share a key, none equals the
    //     local key. A refusal, so a bad pairing never costs a running daemon
    //     its port or its key.
    let auth_ring = http::AuthRing::new(
        token,
        config
            .peers
            .iter()
            .map(|peer| (peer.alias.clone(), peer.key.clone())),
    )
    .map_err(|error| PijError::Adapter {
        adapter: "daemon/pairing".to_string(),
        message: error.to_string(),
    })?;
    let requested: SocketAddr = config.bind_addr.parse().map_err(|_| PijError::Adapter {
        adapter: "daemon".to_string(),
        message: format!(
            "bind address {} is not IP:port; the bind policy needs an address it can classify",
            config.bind_addr
        ),
    })?;

    // 2. Bind. LOOPBACK is the step that fails when another daemon holds the
    //    port, and it comes before anything that changes state on disk. A
    //    non-loopback address is a SECOND listener (plan 164 prime ruling): the
    //    bind rule may refuse it and the OS may fail it, and either costs only
    //    that listener — local clients and hooks keep loopback, never an exit.
    let (listener, remote_listener, remote) =
        bind_listeners(requested, !config.peers.is_empty(), config.insecure_bind).await?;
    let addr = match &remote {
        // A wildcard listener already serves loopback; tell clients loopback.
        http::RemoteListener::Listening { addr, .. } if addr.ip().is_unspecified() => {
            SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), addr.port())
        }
        _ => local_addr(&listener)?,
    };

    // 3. This boot owns the port, so it may now touch the store. Migrations run
    //    here, exactly once, by the process that won.
    let pane_signal_dir = state_dir.join("pane-signals");
    let bound_config = Config {
        bind_addr: addr.to_string(),
        ..config.clone()
    };
    let services = build_services(&bound_config, &pane_signal_dir).await?;
    let control_tmux = Arc::clone(&services.tmux);
    // F283: Claude seats started by hand on an alt's home before this daemon
    // get that alt now, once, rather than at their next registration.
    let backfilled = registration::backfill_claude_alts(
        services.registry.as_ref(),
        &services.claude_homes,
        &services.harness_alts,
    )
    .await;
    if backfilled > 0 {
        eprintln!("pij-rs: recorded the alt of {backfilled} hand-started Claude seat(s)");
    }

    // 4. Resolve this machine's identity. FALLIBLE, and therefore BEFORE the
    //    publish: hostname lookup can fail and a configured alias can be empty.
    //    Review found this placed after the publish, which reopened the exact
    //    hole `auth` documents as closed — a boot that wins the bind and then
    //    fails identity resolution would exit having already overwritten a
    //    healthy daemon's credential. It depends on nothing from `services`, so
    //    there is no reason for it to be down here.
    let identity = lifecycle::MachineIdentity::resolve(config.machine_alias.as_deref())?;

    // 5. Federation and the drain worker. BOTH FALLIBLE, and therefore above the
    //    publish: peer-table validation rejects a duplicate or self-aliased
    //    alias, and DrainWorker rejects a zero cadence.
    //    A config error must never cost a running daemon its credential.
    let federation = Arc::new(
        federation::FederationService::new(
            identity.alias().to_string(),
            config.peers.clone(),
            Arc::clone(&services.queue),
            Arc::clone(&services.event_bus),
            federation::FederationPolicy {
                poll_interval: Duration::from_secs(config.federation_poll_interval_secs),
                max_retry_delay: Duration::from_secs(config.federation_retry_max_secs),
                event_buffer_capacity: config.event_buffer_capacity,
                first_attempt_wait: Duration::from_secs(config.federation_first_attempt_wait_secs),
            },
        )
        .map_err(|error| PijError::Adapter {
            adapter: "daemon/federation".to_string(),
            message: error.to_string(),
        })?,
    );

    // 6. The pane observer feeds the SAME `InteractionGate` used by first-attempt
    //    delivery and the drain worker. Unknown or active human input vetoes both
    //    paths; only two independently clear signals authorize injection.
    let pane_observer = Arc::new(
        pane_observer::PaneObserver::new(
            Arc::clone(&services.registry),
            Arc::clone(&services.tmux),
            Arc::clone(&services.interaction),
            pane_signal_dir,
            Duration::from_millis(config.pane_observer_interval_ms),
        )?
        .with_tap_refusals(Arc::clone(&services.tap_refusals))
        .with_counts(Arc::clone(&services.observer_counts)),
    );
    let claude_binder = Arc::new(
        claude_bind::ClaudeBinder::new(
            Arc::clone(&services.registry),
            Arc::clone(&services.liveness),
            Arc::clone(&services.event_bus),
            Arc::clone(&services.roles),
        )
        .with_spawn_waits(Arc::clone(&services.spawn_waits))
        .with_return_hook(delivery::role_send::return_hook(&services)),
    );
    let codex_binder = Arc::new(
        codex_bind::CodexBinder::new(
            Arc::clone(&services.registry),
            Arc::clone(&services.liveness),
            Arc::clone(&services.event_bus),
            Arc::clone(&services.roles),
            Arc::clone(&services.tmux),
        )
        .with_spawn_waits(Arc::clone(&services.spawn_waits))
        .with_return_hook(delivery::role_send::return_hook(&services)),
    );

    let drain = Arc::new(
        pointer::DrainWorker::new(
            Arc::clone(&services.registry),
            Arc::clone(&services.queue),
            Arc::clone(&services.transport),
            Arc::clone(&services.tmux),
            Arc::clone(&services.interaction),
            Arc::clone(&services.event_bus),
            pointer::PointerPolicy {
                cadence: Duration::from_secs(config.pointer_announce_cadence_secs),
                announcement_limit: config.pointer_announce_limit,
            },
        )?
        .with_recovery_backends(config.adapters.queue, config.adapters.spine)
        .with_notes(services.delivery.notes()),
    );

    // 7. Validate the scheduler while refusal is still safe. Starting a worker
    //    here would be wrong: it could deliver or move queue rows for a daemon
    //    whose later key publication fails. Validation is fallible; start below
    //    the point of no return is deliberately infallible.
    let delivery_interval =
        lifecycle::TickInterval::new(Duration::from_secs(config.delivery_interval_secs))?;
    let background_interval = lifecycle::TickInterval::new(Duration::from_millis(100))?;
    let death_interval = death_sweep::interval()?;
    let pa_watchdog_secs = pa_watchdog::interval_secs(config.watchdog_interval_secs)?;
    let pa_watchdog_tick = lifecycle::TickInterval::new(pa_watchdog::TICK)?;

    // 8. This record can be true only after bind: it says this exact process won
    //    the port. It must also precede daemon.key, the point of no return. A
    //    bounce compares BOTH pid and proc-start before signalling, so stale pid
    //    reuse cannot kill an unrelated process.
    let pid = std::process::id();
    let proc_start =
        ProcLiveness::new()
            .proc_start(pid)
            .await?
            .ok_or_else(|| PijError::Adapter {
                adapter: "daemon/lifecycle".to_string(),
                message: format!("could not observe this daemon process at pid {pid}"),
            })?;
    let runtime = DaemonRuntime {
        process: ProcIdentity { pid, proc_start },
        addr,
        machine: identity.alias().to_string(),
        offline: config.is_fully_offline(),
    };
    let runtime_path = write_runtime_record(&state_dir, &runtime)?;

    // 8b. Sidecars: Telegram, background commands, chores. CONSTRUCTED HERE,
    //     above the point of no return, because construction is FALLIBLE — it
    //     opens state directories and validates a Telegram config, and a
    //     refusal must never cost a running daemon its published key.
    //
    //     TELEGRAM IS OPT-IN, BY EXPLICIT PATH ONLY. There is deliberately no
    //     `$HOME/.pij/telegram.env` default: that is the LEGACY bridge's
    //     credential file, and defaulting to it means every dev daemon on this
    //     machine tries to seize the production Telegram poll. Telegram allows
    //     exactly one `getUpdates` consumer per bot, so an accidental default
    //     does not fail loudly — it steals a live service from the person using
    //     it, or is stolen from.
    //
    //     A HELD LOCK IS NOT A BOOT FAILURE. The bridge is one optional
    //     consumer; messaging, delivery, and every seat-facing path work
    //     without it. Refusing to boot the whole daemon because another process
    //     holds a Telegram poll would take the system down over an accessory.
    //     We refuse the LOOP, loudly, and serve.
    let telegram_env = std::env::var_os("PIJ_TELEGRAM_ENV").map(PathBuf::from);
    let sidecars = match pij_sidecars::Sidecars::new(
        Arc::clone(&services.queue),
        Arc::clone(&services.spine),
        Arc::clone(&services.registry),
        state_dir.join("sidecars"),
        telegram_env.as_deref(),
    ) {
        Ok(sidecars) => sidecars,
        Err(error) => {
            eprintln!(
                "pij-rs: telegram sidecar not started ({error}); every other path is unaffected"
            );
            pij_sidecars::Sidecars::new(
                Arc::clone(&services.queue),
                Arc::clone(&services.spine),
                Arc::clone(&services.registry),
                state_dir.join("sidecars"),
                None,
            )?
        }
    };

    // 9. Publish the key atomically. This is the point of no return: every
    //    operation above may refuse without rotating a running credential, and
    //    every operation below is already validated and cannot refuse.
    let key = match staged.publish() {
        Ok(key) => key,
        Err(error) => {
            let _ = std::fs::remove_file(&runtime_path);
            return Err(error);
        }
    };

    // After the bind is won and before anything is served: no claim can be in
    // flight, and a boot that lost the bind never touches a live daemon's rows.
    delivery::role_send::recover_requests(&services).await;
    // F211: a launch the spine shows was never settled lost its caller with
    // the last daemon; re-arm it, bound or not.
    spawn_waits::recover(
        &services.spawn_waits,
        services.registry.as_ref(),
        services.spine.as_ref(),
    )
    .await;

    let (governance_shutdown, governance_shutdown_rx) = tokio::sync::oneshot::channel();
    let governance_observer =
        tokio::spawn(Arc::clone(&services.governance).observe_deliveries(async {
            let _ = governance_shutdown_rx.await;
        }));

    let pane_observer = pane_observer.start();
    let federation_worker = Arc::clone(&federation).start();
    // `pij send-file`: once at start, delete files unclaimed for 24 h and
    // tell their senders. One read of the folder; no loop.
    {
        let (services, federation) = (services.clone(), Arc::clone(&federation));
        tokio::spawn(async move {
            if let Ok(now) = http::now_ms() {
                http::files_prune(&services, Some(&federation), now).await;
            }
        });
    }
    let bind_loop = start_resilient_binders(claude_binder, codex_binder, delivery_interval);
    let drain_loop =
        start_resilient_delivery_drain(drain, Arc::clone(&services.delivery), delivery_interval);
    // Infallible by construction: every refusal happened in step 8b.
    let sidecars = sidecars.start()?;
    let background = Arc::clone(&services.background);
    let background_failures = Arc::new(lifecycle::RepeatedFailureLog::default());
    let background_loop = lifecycle::TickLoop::start_validated(background_interval, move || {
        let background = Arc::clone(&background);
        let failures = Arc::clone(&background_failures);
        async move {
            for error in background.tick_log_lines(&failures).await {
                eprintln!("pij-rs: background reconciliation failed: {error}");
            }
            Ok(())
        }
    });
    let death_sweep_loop = death_sweep::start(Arc::new(services.clone()), death_interval);
    let pa_watchdog_loop = pa_watchdog::start(
        Arc::new(services.clone()),
        pa_watchdog_secs,
        pa_watchdog_tick,
    );
    let park_notices = tokio::spawn(park_notice::follow(services.clone()));
    let extension_lost = tokio::spawn(auth_recovery::follow_lapses(services.clone()));
    // F190: once at start, redo any native-session-boundary carry a crash or
    // an older daemon left unrecorded. One roster read; no loop.
    {
        let services = services.clone();
        tokio::spawn(async move { carry::redo_at_boot(&services).await });
    }
    let cache_proxy_loop = cache_proxy::start(Arc::new(services.clone()));
    let session_warmup = session_warmup::start(
        Arc::clone(&services.registry),
        Arc::clone(&services.session_status),
    );

    let event_bus = Arc::clone(&services.event_bus);
    let spawn_waits = Arc::clone(&services.spawn_waits);
    let delivery = Arc::clone(&services.delivery);
    let store_pools = services.store_pools.clone();
    let router = http::router_with_federation(
        services,
        http::HttpConfig {
            auth: auth_ring,
            machine_alias: identity.alias().to_string(),
        },
        federation,
    );
    let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
    let (listener_failure, listener_failure_rx) = tokio::sync::watch::channel(None);
    // Both listeners serve the SAME router and auth ring, but each accept
    // loop owns a task so one listener's service construction cannot stall the
    // other's calls to accept.
    let mut listeners = vec![listener];
    if let Some(remote_listener) = remote_listener {
        listeners.push(remote_listener);
    }
    let joined = tokio::spawn(supervise_listener_tasks(
        serve::spawn_listeners(
            listeners,
            router,
            serve::IDLE_CONNECTION_TIMEOUT,
            SHUTDOWN_DRAIN_TIMEOUT,
            shutdown_rx.clone(),
        ),
        shutdown_rx,
        listener_failure,
    ));

    Ok(Daemon {
        addr,
        remote,
        key,
        event_bus,
        delivery,
        tmux: control_tmux,
        store_pools,
        shutdown,
        joined,
        listener_failure: listener_failure_rx,
        federation_worker,
        drain_loop,
        bind_loop,
        background_loop,
        death_sweep_loop,
        pa_watchdog_loop,
        cache_proxy_loop,
        pane_observer,
        sidecars,
        governance_shutdown,
        governance_observer,
        session_warmup,
        park_notices,
        extension_lost,
        spawn_waits,
    })
}

/// [`session_roots`] as the session history reads them (plan 250).
pub fn history_roots() -> session_history::Roots {
    let roots = session_roots();
    session_history::Roots {
        claude_homes: roots.claude_homes,
        omp_sessions: roots.omp_sessions,
        copilot_sessions: roots.copilot_sessions,
    }
}

async fn supervise_listener_tasks(
    mut listeners: tokio::task::JoinSet<String>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    failure: tokio::sync::watch::Sender<Option<String>>,
) -> std::result::Result<(), String> {
    let mut failure_reason = None;
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() {
                    failure_reason = Some("HTTP listener shutdown signal closed".to_string());
                    break;
                }
            }
            completed = listeners.join_next() => {
                let reason = match completed {
                    Some(Ok(address)) => format!("HTTP listener {address} ended before shutdown"),
                    Some(Err(error)) => format!("HTTP listener task failed before shutdown: {error}"),
                    None => "all HTTP listener tasks ended before shutdown".to_string(),
                };
                eprintln!("pij-rs: {reason}; stopping daemon");
                failure.send_replace(Some(reason.clone()));
                failure_reason = Some(reason);
                break;
            }
        }
    }
    if failure_reason.is_some() && !*shutdown.borrow() {
        let _ = shutdown.wait_for(|stopping| *stopping).await;
    }
    while let Some(completed) = listeners.join_next().await {
        if let Err(error) = completed {
            let reason = format!("HTTP listener task failed during shutdown: {error}");
            eprintln!("pij-rs: {reason}");
            if failure_reason.is_none() {
                failure.send_replace(Some(reason.clone()));
                failure_reason = Some(reason);
            }
        }
    }
    failure_reason.map_or(Ok(()), Err)
}

/// Where every readable harness keeps its sessions on this machine: the one
/// definition `pij state` (the session-status port) and `pij fleet-report` share.
pub fn session_roots() -> pij_unisphere::SessionRoots {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    pij_unisphere::SessionRoots {
        claude_homes: pij_harnesses::claude_homes(),
        // OMP keeps every session under its agent dir, keyed by project.
        omp_sessions: home.as_ref().map(|home| home.join(".omp/agent/sessions")),
        codex_sessions: std::env::var_os("CODEX_HOME")
            .map(std::path::PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".codex")))
            .map(|codex| codex.join("sessions")),
        copilot_sessions: home
            .as_ref()
            .map(|home| home.join(".copilot/session-state")),
    }
}

#[cfg(test)]
mod store_shutdown_tests;

#[cfg(test)]
mod listener_supervision_tests {
    use std::time::Duration;

    use tokio::task::JoinSet;
    use tokio::time::timeout;

    use super::supervise_listener_tasks;

    #[tokio::test]
    async fn an_ended_listener_notifies_the_daemon_and_fails_the_supervisor() {
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let (failure, mut observed) = tokio::sync::watch::channel(None);
        let mut listeners = JoinSet::new();
        listeners.spawn(async { "test listener".to_string() });
        let supervisor = tokio::spawn(supervise_listener_tasks(listeners, shutdown, failure));

        let reason = timeout(Duration::from_secs(2), async {
            loop {
                if let Some(reason) = observed.borrow().clone() {
                    break reason;
                }
                observed
                    .changed()
                    .await
                    .expect("failure sender remains live");
            }
        })
        .await
        .expect("listener failure notification");
        assert!(reason.contains("test listener ended before shutdown"));

        let _ = stop.send(true);
        let result = timeout(Duration::from_secs(2), supervisor)
            .await
            .expect("supervisor exits after shutdown")
            .expect("supervisor task");
        assert_eq!(result, Err(reason));
    }
}
