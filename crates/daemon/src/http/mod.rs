//! Authenticated daemon HTTP protocol primitives.
//!
//! Each route does one cheap statement or one durable enqueue (R4). Auth wraps
//! the completed router, so adding an endpoint cannot accidentally bypass it.

pub mod anomalies;
pub(crate) mod auth;
mod auth_error;
pub(crate) mod background;
mod claims;
mod client;
mod codex_caller;
pub(crate) mod cold_wake;
pub mod decisions;
pub(crate) mod directory;
mod double_seat;
mod exposure;
mod files;
mod fyi;
pub mod governance;
mod identity;
mod lifecycle;
pub mod memory_turn;
mod output;
pub(crate) mod plugins;
mod pod;
mod report;
mod requests;
mod revive;
pub mod role;
mod role_send;
pub(crate) mod route_counts;
mod routes;
pub(crate) use routes::notify_primes;
mod shim;
mod spawn_role;
pub use directory::NAME_A_PROJECT;
pub use pod::spawn_retry;
pub use spawn_role::SPAWN_PROJECT_ROUTE;
pub mod steer;
mod turn_end;
mod types;
mod watchdog;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const INBOX_ACK_EVENT_KIND: &str = "delivery.inbox-ack";
const REVIVE_POSTMORTEM_EVENT_KIND: &str = "seat.revive-postmortem";
const DEFAULT_SPAWN_WAIT_SECONDS: u64 = 30;
const SPAWN_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How long `--trust-folder` lets a pressed key redraw the prompt before it
/// reads the highlight again and presses the next one (F215).
const TRUST_KEY_SETTLE: Duration = Duration::from_secs(1);

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Json, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use pij_core::delivery::{DEFAULT_TYPING_GRACE_MS, HeldEvent, ReleasedEvent};
use pij_core::error::{PijError, Result};
use pij_core::events::EventFilter;
use pij_core::model::{
    DeliveryOutcome, Envelope, ErrorKind, Event, Harness, Msg, ProcIdentity, Receipt,
    SeatDescriptor, SeatId, SemanticState, Seq,
};
use pij_core::names::memorable_pij_id_candidates;
use pij_core::ports::{Registry, RelatedSeats};
use pij_core::wire;
use pij_harnesses::{
    SpawnPlanInput, build_spawn_plan, observed_launch_command, usable_observer_executable,
};
use serde::{Deserialize, Serialize};
use tokio_stream::{Stream, StreamExt};

use crate::federation::{FederationSendError, FederationService, FirstAttempt};
use crate::registration::{RegistrationError, RegistrationService, requested_model_matches};
use crate::{BUILD, Services};
pub use auth::{AuthRing, AuthRingError};
pub use client::{PeerCallError, PeerEndpoint, get_from_peer, post_to_peer, stream_from_peer};
pub use exposure::{BindRefusal, Exposure, RemoteListener, boot_banner, check_bind};
pub use files::prune as files_prune;
pub use identity::{CallerContext, IdentityQuery, IdentityRequest, Phonehome};
pub use turn_end::{TURN_END, TurnEndRequest};
pub use types::{
    AsRole, CursorResetDetail, FederatedRoster, InboxAckRequest, InboxHeartbeatRequest,
    NativePrecedence, PeerStreamState, Registration, ReviveRequest, SendRequest, SpawnRequest,
    SpawnResponse, StateCard, StateRequest, StreamFrame, UnavailablePeer, UnsupportedField,
};

#[derive(Clone)]
pub(crate) struct AppState {
    services: Services,
    auth: AuthRing,
    machine_alias: String,
    typing_lock: Arc<tokio::sync::Mutex<()>>,
    /// Serialises the double-seat notice's dedupe read and write (plan 174).
    double_seat_lock: Arc<tokio::sync::Mutex<()>>,
    typing_grace_ms: u64,
    federation: Option<Arc<FederationService>>,
    registration: RegistrationService,
    /// Each seat's held deliveries, kept in step with its delivery events.
    held: HeldProjections,
    /// Requests served, by route (F222).
    route_counts: Arc<route_counts::RouteCounts>,
}

/// One seat's held deliveries as of its delivery events up to `after` (F209).
#[derive(Clone)]
struct HeldProjection {
    after: Seq,
    holds: BTreeMap<String, HeldEvent>,
}

impl Default for HeldProjection {
    /// Before every event: spine sequences start at 1.
    fn default() -> Self {
        Self {
            after: Seq(0),
            holds: BTreeMap::new(),
        }
    }
}

/// Per seat, so cards for different seats never wait on one another.
type HeldProjections = Arc<
    std::sync::Mutex<std::collections::HashMap<SeatId, Arc<tokio::sync::Mutex<HeldProjection>>>>,
>;

/// HTTP configuration supplied by the daemon composition root.
#[derive(Clone)]
pub struct HttpConfig {
    /// The validated local key plus one `(alias, key)` per paired machine.
    pub auth: AuthRing,
    /// This machine's configured alias, defaulted from hostname by lifecycle.
    pub machine_alias: String,
}

impl HttpConfig {
    /// A daemon paired with no machine: only the local key is accepted.
    pub fn local(local_key: String) -> Self {
        Self {
            auth: AuthRing::local(local_key),
            machine_alias: "local".to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Endpoint {
    Health,
    Register,
    Spawn,
    Revive,
    Send,
    Background,
    BackgroundTail,
    BackgroundKill,
    Inbox,
    InboxTyping,
    InboxAck,
    InboxHeartbeat,
    InboxRelease,
    Hold,
    Release,
    Seats,
    /// `GET /v1/seats/related` — the rows one registration reads about itself
    /// (F222): its requested id, its native session and its process, closed
    /// rows included. A native extension asks this instead of the whole roster.
    SeatsRelated,
    Events,
    /// Producer for the three sidecar consumers. The consumers are queue-backed,
    /// so a sidecar job must be ENQUEUED by something; without this route the
    /// only producer would be hand-written SQL, which proves nothing about the
    /// shipped surface.
    Sidecar,
    /// The whole `report` family, on one path.
    ///
    /// One endpoint rather than six because the shim routes by VERB and hands
    /// the daemon the caller's `argv` untouched; the leaf is the second token of
    /// that argv, not a second path.
    Report,
    /// The shim-originated `send` and `inbox`, on their own versioned paths
    /// (plan 119). Separate from [`Self::Send`] / [`Self::Inbox`] on purpose —
    /// those speak the `pij-rs` CLI's language (a caller-supplied `from` and
    /// `seat`), these speak the shim's (`{argv, caller}`) and DERIVE the acting
    /// seat. `shim.rs` carries the reason the two are not one route.
    ShimSend,
    /// Self-compaction through the same control admission as shim send.
    ShimCompactSelf,
    /// See [`Self::ShimSend`].
    ShimInbox,
    /// The acknowledgement half of a routed inbox read. See
    /// [`shim::shim_inbox_ack`] for why it is not `/v1/inbox/ack`.
    ShimInboxAck,
    /// Read rs seats in the frozen legacy session-row shape (plan 128).
    ShimSessions,
    /// Register this seat, with rs minting the name (plan 114, ac-1147).
    Adopt,
    /// Name the calling seat from the store it registered into (ac-1142).
    Whoami,
    /// Confirm the binding adopt already made (ac-1148).
    Phonehome,
    /// `pij state <id>` — read one seat's card back (plan 114, u-readback).
    ///
    /// POST rather than GET even though it reads nothing: wave 1's routing shim
    /// forwards the operator's argv ONLY on its POST branch
    /// (`.pi/extensions/pij/adapters/generation-router.ts:199-207`), so a GET row
    /// would reach this daemon as a bare URL with the `<id>` — this verb's only
    /// argument — dropped at the seam. Ruled POST-canonical by the plan-114 PM.
    State,
    /// `GET /v1/cards` — every local untombstoned seat's `state` card in one
    /// call (plan 188). A new route rather than a flag on `/v1/seats`: the
    /// roster is polled by federation fan-in and extension rosters that need
    /// none of a card's reads, and a card is a different shape from a row.
    Cards,
    /// Atomic claim of held FYIs by a typed-turn hook (plan 158).
    FyiClaim,
    /// Read one delivered FYI batch in full, as a digest names it (plan 159).
    FyiRead,
    /// Busy/idle publication from a harness's own turn events (plan 158, addendum 3).
    Activity,
    /// A Copilot seat's own extension reporting a lost login (F212).
    SeatAuthError,
    Role,
    Link,
    /// Opt-in watchdog control (`pij watchdog on|off|status`).
    Watchdog,
    /// Mid-turn steering, per seat (`pij steer on|off|status`, plan 214, C31).
    Steer,
    Close,
    Reap,
    Anomalies,
    Decisions,
    Answer,
    Project,
    Stream,
    Fence,
    Dispatch,
    Ack,
    Canary,
    Attest,
    Task,
    Node,
    Orchestration,
    Spine,
    /// `pij directory add` (plan 190): the community directory's writer.
    Directory,
    /// `pij pod` (PRD 008): pods started from a template.
    Pod,
    /// `pij output` (plan 200): a role's output, through the writer.
    Output,
    /// `pij outputs` (plan 200): a project's outputs by subject or role.
    Outputs,
    /// `pij claim` and `pij claim release` (plan 196).
    Claim,
    /// `pij claims` (plan 196).
    Claims,
    /// `pij delivered <pr>`, run once by the merger (plan 196, ruling C23).
    Delivered,
    /// Machine-local FYI plugin configuration, approval and execution.
    FyiPlugins,
    /// `pij requests` and `pij requests withdraw` (plan 212, F59).
    Requests,
    /// The `pij` block that ends a seat's reply, handed over by its harness at
    /// turn end (plan 226). See `turn_end.rs`.
    TurnEnd,
    /// `pij send-file` and `pij file list|accept|decline`: argv plus caller.
    Files,
    /// A paired machine's daemon streaming one file to a seat here
    /// (`pij send-file <seat>@<machine>`). The fourth peer route.
    FilesInbound,
    /// `pij bg emit`'s hook. Authenticated by its own per-job token (plan 163),
    /// so it is mounted OUTSIDE the bearer layer: see [`Self::auth`].
    BackgroundEmit,
}

impl Endpoint {
    const ALL: [Self; 67] = [
        Self::Health,
        Self::Register,
        Self::Spawn,
        Self::Revive,
        Self::Send,
        Self::Background,
        Self::BackgroundTail,
        Self::BackgroundKill,
        Self::Inbox,
        Self::InboxTyping,
        Self::InboxAck,
        Self::InboxHeartbeat,
        Self::InboxRelease,
        Self::Hold,
        Self::Release,
        Self::Seats,
        Self::SeatsRelated,
        Self::Events,
        Self::Sidecar,
        Self::Report,
        Self::Adopt,
        Self::Whoami,
        Self::Phonehome,
        Self::State,
        Self::Cards,
        Self::FyiClaim,
        Self::FyiRead,
        Self::Activity,
        Self::ShimSend,
        Self::ShimCompactSelf,
        Self::ShimInbox,
        Self::ShimInboxAck,
        Self::ShimSessions,
        Self::Role,
        Self::Link,
        Self::Watchdog,
        Self::Steer,
        Self::Close,
        Self::Reap,
        Self::Anomalies,
        Self::Decisions,
        Self::Answer,
        Self::Project,
        Self::Stream,
        Self::Fence,
        Self::Dispatch,
        Self::Ack,
        Self::Canary,
        Self::Attest,
        Self::Task,
        Self::Node,
        Self::Orchestration,
        Self::Spine,
        Self::Directory,
        Self::Pod,
        Self::Output,
        Self::Outputs,
        Self::Claim,
        Self::Claims,
        Self::Delivered,
        Self::FyiPlugins,
        Self::Requests,
        Self::TurnEnd,
        Self::SeatAuthError,
        Self::Files,
        Self::FilesInbound,
        Self::BackgroundEmit,
    ];

    const fn path(self) -> &'static str {
        match self {
            Self::Health => "/health",
            Self::Register => "/v1/register",
            Self::Spawn => "/v1/spawn",
            Self::Revive => "/v1/revive",
            Self::Send => "/v1/send",
            Self::Background => "/v1/bg",
            Self::BackgroundTail => "/v1/bg/{job}/tail",
            Self::BackgroundKill => "/v1/bg/{job}/kill",
            Self::Inbox => "/v1/inbox",
            Self::InboxTyping => "/v1/inbox/typing",
            Self::InboxAck => "/v1/inbox/ack",
            Self::InboxHeartbeat => "/v1/inbox/heartbeat",
            Self::InboxRelease => "/v1/inbox/release",
            Self::Hold => "/v1/hold",
            Self::Release => "/v1/release",
            Self::Seats => "/v1/seats",
            Self::SeatsRelated => "/v1/seats/related",
            Self::Events => "/v1/events",
            Self::Sidecar => "/v1/sidecar",
            Self::Report => "/v1/report",
            Self::Adopt => "/v1/adopt",
            Self::Whoami => "/v1/whoami",
            Self::Phonehome => "/v1/phonehome",
            Self::State => "/v1/state",
            Self::Cards => "/v1/cards",
            Self::FyiClaim => "/v1/fyi/claim",
            Self::FyiRead => "/v1/fyi/read",
            Self::Activity => "/v1/activity",
            Self::Role => "/v1/role",
            Self::Link => "/v1/link",
            Self::Watchdog => "/v1/watchdog",
            Self::Steer => "/v1/steer",
            Self::Close => "/v1/close",
            Self::Reap => "/v1/reap",
            Self::Anomalies => "/v1/anomalies",
            Self::Decisions => "/v1/decisions",
            Self::Answer => "/v1/answer",
            Self::Project => "/v1/project",
            Self::Stream => "/v1/stream",
            Self::Fence => "/v1/fence",
            Self::Dispatch => "/v1/dispatch",
            Self::Ack => "/v1/ack",
            Self::Canary => "/v1/canary",
            Self::Attest => "/v1/attest",
            Self::Task => "/v1/task",
            Self::Node => "/v1/node",
            Self::Orchestration => "/v1/orchestration",
            Self::Spine => "/v1/spine",
            Self::Directory => "/v1/directory",
            Self::Pod => "/v1/pod",
            Self::Output => "/v1/output",
            Self::Outputs => "/v1/outputs",
            Self::Claim => "/v1/claim",
            Self::Claims => "/v1/claims",
            Self::Delivered => "/v1/delivered",
            Self::FyiPlugins => "/v1/fyi-plugins",
            Self::Requests => "/v1/requests",
            Self::TurnEnd => "/v1/turn-end",
            Self::SeatAuthError => "/v1/seat/auth-error",
            Self::Files => "/v1/files",
            Self::FilesInbound => files::INBOUND_PATH,
            Self::BackgroundEmit => background::EMIT_PATH,
            // PLAN 119 — a DISTINCT, VERSIONED path for shim-originated calls, never
            // an overload of `/v1/send` / `/v1/inbox`. Those structs tolerate
            // unknown fields, so the additive shape would have an older daemon
            // accept an asserted `from` and silently discard the caller evidence
            // meant to constrain it. See `shim.rs`.
            Self::ShimSend => "/v1/shim/send",
            Self::ShimCompactSelf => "/v1/shim/compact-self",
            Self::ShimInbox => "/v1/shim/inbox",
            Self::ShimInboxAck => "/v1/shim/inbox/ack",
            Self::ShimSessions => "/v1/shim/sessions",
        }
    }

    const fn method(self) -> Method {
        match self {
            Self::Register
            | Self::Spawn
            | Self::Revive
            | Self::Send
            | Self::Background
            | Self::BackgroundKill
            | Self::InboxAck
            | Self::InboxHeartbeat
            | Self::InboxRelease
            | Self::Hold
            | Self::Release
            | Self::Sidecar
            | Self::Report => Method::POST,
            Self::Adopt | Self::Whoami | Self::Phonehome => Method::POST,
            Self::State | Self::FyiClaim | Self::FyiRead | Self::Activity => Method::POST,
            Self::Role
            | Self::Link
            | Self::Watchdog
            | Self::Steer
            | Self::Close
            | Self::Reap
            | Self::Anomalies
            | Self::Decisions
            | Self::Answer
            | Self::Project
            | Self::Stream
            | Self::Fence
            | Self::Dispatch
            | Self::Ack
            | Self::Canary
            | Self::Attest
            | Self::Task
            | Self::Node
            | Self::Orchestration
            | Self::Spine
            | Self::Directory
            | Self::Pod
            | Self::Output
            | Self::Outputs
            | Self::Claim
            | Self::Claims
            | Self::Delivered
            | Self::FyiPlugins
            | Self::Requests
            | Self::TurnEnd
            | Self::SeatAuthError
            | Self::Files
            | Self::FilesInbound
            | Self::BackgroundEmit => Method::POST,
            Self::ShimSend | Self::ShimCompactSelf | Self::ShimInbox | Self::ShimInboxAck => {
                Method::POST
            }
            Self::Health
            | Self::Inbox
            | Self::BackgroundTail
            | Self::InboxTyping
            | Self::Seats
            | Self::SeatsRelated
            | Self::Cards
            | Self::Events
            | Self::ShimSessions => Method::GET,
        }
    }

    /// Which credential guards this route. Every route is behind the bearer
    /// ring except the per-job-token hook, the one named exception.
    const fn auth(self) -> RouteAuth {
        match self {
            Self::BackgroundEmit => RouteAuth::JobToken,
            _ => RouteAuth::Bearer,
        }
    }

    /// What a PEER key may do here (plan 164 ruling 4): deliver a message, read
    /// the local roster, follow local events. Nothing else.
    ///
    /// Refused by default: this is a closed allowlist, so an endpoint added later
    /// is unreachable with a peer key until someone decides otherwise here.
    /// Roster and events are local-scope only, or one paired machine could read
    /// through this daemon into every machine it is paired with.
    fn peer_access(self, method: &Method) -> PeerAccess {
        match (self, method) {
            (Self::Send | Self::FilesInbound, &Method::POST) => PeerAccess::Allowed,
            (Self::Seats | Self::Events, &Method::GET) => PeerAccess::LocalScopeOnly,
            _ => PeerAccess::Refused,
        }
    }
}

/// The credential a route checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteAuth {
    /// The bearer ring (local key, or a paired machine's key under scope).
    Bearer,
    /// A per-job secret minted for one background job; no daemon or peer key.
    JobToken,
}

/// The answer [`Endpoint::peer_access`] gives for one method on one route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeerAccess {
    Allowed,
    /// Allowed only with `?scope=local`.
    LocalScopeOnly,
    Refused,
}

/// The stable code a peer key meets on any route outside its scope.
const PEER_SCOPE_CODE: &str = "E-RS-PEER-SCOPE";

fn local_scope_requested(query: Option<&str>) -> bool {
    query.is_some_and(|query| query.split('&').any(|pair| pair == "scope=local"))
}

/// Plan 164 ruling 4, enforced in ONE place: may this machine make this call?
///
/// A BRAKE: it can only refuse. Removing it lets a peer key reach more routes,
/// never different ones.
fn peer_scope_refusal(alias: &str, request: &axum::extract::Request) -> Option<Response> {
    let matched = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(axum::extract::MatchedPath::as_str);
    let access = matched
        .and_then(|path| {
            Endpoint::ALL
                .into_iter()
                .find(|endpoint| endpoint.path() == path)
        })
        .map_or(PeerAccess::Refused, |endpoint| {
            endpoint.peer_access(request.method())
        });
    let allowed = match access {
        PeerAccess::Allowed => true,
        PeerAccess::LocalScopeOnly => local_scope_requested(request.uri().query()),
        PeerAccess::Refused => false,
    };
    if allowed {
        return None;
    }
    let mut refusal = Envelope::<()>::refused(
        "auth",
        ErrorKind::Auth,
        format!(
            "{PEER_SCOPE_CODE}: paired machine `{alias}` may call only POST /v1/send, \
             POST /v1/files/inbound, GET /v1/seats?scope=local and GET /v1/events?scope=local; \
             {} {} is refused",
            request.method(),
            request.uri().path()
        ),
    );
    refusal.details = Some(serde_json::json!({"code": PEER_SCOPE_CODE, "machine": alias}));
    Some(envelope(StatusCode::FORBIDDEN, &refusal))
}

/// Build the local-only router used by the current composition root.
pub fn router(services: Services, token: String) -> Router {
    router_with_config(services, HttpConfig::local(token))
}

/// Build all daemon routes under one authentication ring.
///
/// # Composition recipe
///
/// In `crates/daemon/src/lib.rs`, build `HttpConfig` from an [`AuthRing`]
/// (the local per-boot token plus one `(alias, key)` per pairing in
/// `peers.toml`) and lifecycle's machine alias, then call
/// `router_with_federation`. Every peer key authenticates AS its alias, and
/// `require_bearer` refuses it on every route outside [`Endpoint::peer_access`].
/// Removing a pairing, then restarting, revokes exactly that machine.
///
/// Plan 136's routes are already composed here under the same bearer ring:
/// ```text
/// Endpoint::Hold => router.route(endpoint.path(), post(hold_inbox)),
/// Endpoint::Release => router.route(endpoint.path(), post(release_inbox)),
/// Envelope::ok("pij register", RegistrationResponse {
///     descriptor, binding, proc_source, typing_grace_ms: Some(state.typing_grace_ms),
/// })
/// ```
/// The outer daemon composition root needs no extra queue or worker: keep its
/// existing call to this router and its existing pointer drain cadence. Omp/Pi
/// are excluded by that worker's eligibility predicate, not by another timer.
pub fn router_with_config(services: Services, config: HttpConfig) -> Router {
    router_with_optional_federation(services, config, None)
}

/// Build daemon routes with remote-send admission enabled.
pub fn router_with_federation(
    services: Services,
    config: HttpConfig,
    federation: Arc<FederationService>,
) -> Router {
    router_with_optional_federation(services, config, Some(federation))
}

/// The typing grace this daemon serves, resolved ONCE per process.
///
/// Composition (plan 136): the register response and the interaction gate must
/// answer with the same number, or the extension holds for one window while the
/// send-keys gate defers for another and neither is wrong on its own. The
/// constant lives in `pij_core::delivery`; this function is the single place the
/// env override is read.
#[must_use]
pub fn resolve_typing_grace_ms() -> u64 {
    std::env::var("PIJ_TYPING_GRACE_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_TYPING_GRACE_MS)
}

/// The request counters' fixed table: every route template the router
/// serves, from the endpoint inventory (F222, P266-001).
fn route_counts_table() -> Arc<route_counts::RouteCounts> {
    Arc::new(route_counts::RouteCounts::new(
        Endpoint::ALL.map(Endpoint::path),
    ))
}

fn router_with_optional_federation(
    services: Services,
    config: HttpConfig,
    federation: Option<Arc<FederationService>>,
) -> Router {
    let registration = RegistrationService::new(
        Arc::clone(&services.registry),
        Arc::clone(&services.liveness),
        Arc::clone(&services.event_bus),
        pij_harnesses::claude_homes(),
        Arc::clone(&services.roles),
    )
    .with_native_delivery(Arc::clone(&services.delivery))
    .with_spawn_waits(Arc::clone(&services.spawn_waits))
    .with_return_hook(crate::delivery::role_send::return_hook(&services))
    .with_carry_hook(crate::carry::carry_hook(&services))
    .with_harness_alts(services.harness_alts.clone());
    let state = AppState {
        services,
        auth: config.auth,
        machine_alias: config.machine_alias,
        typing_lock: Arc::new(tokio::sync::Mutex::new(())),
        double_seat_lock: Arc::new(tokio::sync::Mutex::new(())),
        typing_grace_ms: resolve_typing_grace_ms(),
        federation,
        registration,
        held: HeldProjections::default(),
        route_counts: route_counts_table(),
    };
    let route_counts = Arc::clone(&state.route_counts);
    let mut router = Router::new();
    let mut job_token_routes = Vec::new();
    for endpoint in Endpoint::ALL {
        debug_assert_eq!(
            endpoint.method(),
            if matches!(
                endpoint,
                Endpoint::Register
                    | Endpoint::Spawn
                    | Endpoint::Revive
                    | Endpoint::Send
                    | Endpoint::Background
                    | Endpoint::BackgroundKill
                    | Endpoint::InboxAck
                    | Endpoint::InboxHeartbeat
                    | Endpoint::InboxRelease
                    | Endpoint::Hold
                    | Endpoint::Release
                    | Endpoint::Sidecar
                    | Endpoint::Report
                    | Endpoint::Adopt
                    | Endpoint::Whoami
                    | Endpoint::Phonehome
                    | Endpoint::State
                    | Endpoint::FyiClaim
                    | Endpoint::FyiRead
                    | Endpoint::Activity
                    | Endpoint::ShimSend
                    | Endpoint::ShimCompactSelf
                    | Endpoint::ShimInbox
                    | Endpoint::ShimInboxAck
                    | Endpoint::Role
                    | Endpoint::Link
                    | Endpoint::Watchdog
                    | Endpoint::Steer
                    | Endpoint::Close
                    | Endpoint::Reap
                    | Endpoint::Anomalies
                    | Endpoint::Decisions
                    | Endpoint::Answer
                    | Endpoint::Project
                    | Endpoint::Stream
                    | Endpoint::Fence
                    | Endpoint::Dispatch
                    | Endpoint::Ack
                    | Endpoint::Canary
                    | Endpoint::Attest
                    | Endpoint::Task
                    | Endpoint::Node
                    | Endpoint::Orchestration
                    | Endpoint::Spine
                    | Endpoint::Directory
                    | Endpoint::Pod
                    | Endpoint::Output
                    | Endpoint::Outputs
                    | Endpoint::Claim
                    | Endpoint::Claims
                    | Endpoint::Delivered
                    | Endpoint::FyiPlugins
                    | Endpoint::Requests
                    | Endpoint::TurnEnd
                    | Endpoint::SeatAuthError
                    | Endpoint::Files
                    | Endpoint::FilesInbound
                    | Endpoint::BackgroundEmit
            ) {
                Method::POST
            } else {
                Method::GET
            }
        );
        router = match endpoint {
            Endpoint::Health => router.route(endpoint.path(), get(health)),
            Endpoint::Register => router.route(endpoint.path(), post(register)),
            Endpoint::Spawn => router.route(endpoint.path(), post(spawn_seat)),
            Endpoint::Revive => router.route(endpoint.path(), post(revive::revive_seat)),
            Endpoint::Send => router.route(endpoint.path(), post(send)),
            Endpoint::Background => router.route(
                endpoint.path(),
                post(background::post).get(background::list),
            ),
            Endpoint::BackgroundTail => router.route(endpoint.path(), get(background::tail)),
            Endpoint::BackgroundKill => router.route(endpoint.path(), post(background::kill)),
            Endpoint::Inbox => router.route(endpoint.path(), get(inbox)),
            Endpoint::InboxTyping => router.route(endpoint.path(), get(inbox_typing)),
            Endpoint::InboxAck => router.route(endpoint.path(), post(ack_inbox)),
            Endpoint::InboxHeartbeat => router.route(endpoint.path(), post(heartbeat_inbox)),
            Endpoint::InboxRelease => router.route(endpoint.path(), post(operator_release_inbox)),
            Endpoint::Hold => router.route(endpoint.path(), post(hold_inbox)),
            Endpoint::Release => router.route(endpoint.path(), post(release_inbox)),
            Endpoint::Seats => router.route(endpoint.path(), get(seats).post(seats_post)),
            Endpoint::SeatsRelated => router.route(endpoint.path(), get(related_seats)),
            Endpoint::Events => router.route(endpoint.path(), get(events)),
            Endpoint::Sidecar => router.route(endpoint.path(), post(sidecar)),
            Endpoint::Report => router.route(endpoint.path(), post(report)),
            Endpoint::Adopt => router.route(endpoint.path(), post(identity::adopt)),
            // BOTH methods on purpose. The route table flips `whoami` to POST so
            // it can carry caller context, but a shim that has not been updated
            // still sends GET — and axum would answer that `405` with an EMPTY
            // body, which the shim reads as route-absence and falls back to
            // LEGACY. Serving both turns a silent re-homing into an answer.
            Endpoint::Whoami => router.route(
                endpoint.path(),
                get(identity::whoami_get).post(identity::whoami_post),
            ),
            Endpoint::Phonehome => router.route(endpoint.path(), post(identity::phonehome)),
            Endpoint::State => router.route(endpoint.path(), post(seat_state)),
            Endpoint::Cards => router.route(endpoint.path(), get(seat_cards)),
            Endpoint::FyiClaim => router.route(endpoint.path(), post(fyi::claim)),
            Endpoint::FyiRead => router.route(endpoint.path(), post(fyi::read)),
            Endpoint::Activity => router.route(endpoint.path(), post(fyi::activity)),
            Endpoint::Role => router.route(endpoint.path(), post(role::role)),
            Endpoint::Link => router.route(endpoint.path(), post(role::link)),
            Endpoint::Watchdog => router.route(endpoint.path(), post(watchdog::watchdog)),
            Endpoint::Steer => router.route(endpoint.path(), post(steer::steer)),
            Endpoint::Close => router.route(endpoint.path(), post(lifecycle::close)),
            Endpoint::Reap => router.route(endpoint.path(), post(lifecycle::reap)),
            Endpoint::Anomalies => router.route(
                endpoint.path(),
                get(anomalies::list_get).post(anomalies::list_post),
            ),
            Endpoint::Decisions => router.route(
                endpoint.path(),
                get(decisions::list_get).post(decisions::list_post),
            ),
            Endpoint::Answer => router.route(endpoint.path(), post(decisions::answer_post)),
            Endpoint::Project => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Stream => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Fence => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Dispatch => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Ack => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Canary => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Attest => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Task => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Node => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Orchestration => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Spine => router.route(endpoint.path(), post(governance::handle)),
            Endpoint::Directory => router.route(endpoint.path(), post(directory::handle)),
            Endpoint::Pod => router.route(endpoint.path(), post(pod::handle)),
            Endpoint::Output | Endpoint::Outputs => {
                router.route(endpoint.path(), post(output::handle))
            }
            Endpoint::FyiPlugins => router.route(endpoint.path(), post(plugins::handle)),
            Endpoint::Claim | Endpoint::Claims | Endpoint::Delivered => {
                router.route(endpoint.path(), post(claims::handle))
            }
            Endpoint::Requests => router.route(endpoint.path(), post(requests::handle)),
            Endpoint::TurnEnd => router.route(endpoint.path(), post(turn_end::handle)),
            Endpoint::SeatAuthError => router.route(endpoint.path(), post(auth_error::handle)),
            Endpoint::Files => router.route(endpoint.path(), post(files::handle)),
            Endpoint::FilesInbound => router.route(endpoint.path(), post(files::inbound)),
            Endpoint::ShimSend => router.route(endpoint.path(), post(shim::shim_send)),
            Endpoint::ShimCompactSelf => router.route(endpoint.path(), post(shim::shim_send)),
            Endpoint::ShimInbox => router.route(endpoint.path(), post(shim::shim_inbox)),
            Endpoint::ShimInboxAck => router.route(endpoint.path(), post(shim::shim_inbox_ack)),
            Endpoint::ShimSessions => router.route(endpoint.path(), get(shim::shim_sessions)),
            // Collected apart and merged after the bearer layer: its credential
            // is its own per-job token (plan 163), never a daemon or peer key.
            Endpoint::BackgroundEmit => {
                job_token_routes.push((endpoint.path(), post(background::emit)));
                router
            }
        };
        debug_assert_eq!(
            endpoint.auth() == RouteAuth::JobToken,
            matches!(endpoint, Endpoint::BackgroundEmit)
        );
    }
    let mut router = router.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        require_bearer,
    ));
    // Routed AFTER the layer (not merged: a merge would drop the bearer layer
    // from the fallback, turning a keyless 401 for an unknown path into a 404).
    for (path, method_router) in job_token_routes {
        router = router.route(path, method_router);
    }
    // Outermost, over every route including the job-token ones and the
    // fallback, so each request is counted once, refusals included (F222).
    router
        .layer(axum::middleware::from_fn_with_state(
            route_counts,
            route_counts::count_request,
        ))
        .with_state(state)
}

async fn require_bearer(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let presented = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if let Some(identity) = state.auth.authenticate(presented) {
        if let auth::AuthenticatedMachine::Peer(alias) = &identity
            && let Some(refusal) = peer_scope_refusal(alias, &request)
        {
            return refusal;
        }
        request.extensions_mut().insert(identity);
        return next.run(request).await;
    }
    envelope(
        StatusCode::UNAUTHORIZED,
        &Envelope::<()>::refused(
            "auth",
            ErrorKind::Auth,
            "missing or wrong bearer token — local clients read <state-dir>/daemon.key and send `Authorization: Bearer <key>`; paired machines use the key from their peers.toml",
        ),
    )
}

#[derive(serde::Serialize)]
struct Health<'a> {
    status: &'static str,
    build: &'static str,
    /// The commit this daemon was built from, when the build stamped one (F113).
    #[serde(skip_serializing_if = "Option::is_none")]
    commit: Option<&'a str>,
    offline: bool,
    machine: String,
    retired_harnesses: &'a [Harness],
    store: StoreHealth,
    /// This daemon's process id (plan 190, AC10). The spawn counter resets on
    /// restart, so two readings compare only when their pids match.
    pid: u32,
    /// The ddocs this daemon resolved at start, or null (plan 190, C10).
    ddocs: Option<String>,
    /// The gh `pij delivered` launches, resolved at start, or null (plan 196).
    gh: Option<String>,
    /// The processes this daemon has launched, by call site (plan 180).
    spawns: pij_core::spawns::SpawnCounts,
    /// Registration attempts by path, mode and outcome, with the ancestry
    /// `ps` reads they paid (plan 211).
    registrations: crate::registration::attempts::AttemptCounts,
    /// The cache proxy as the watch last read it, with the live Copilot seats
    /// proxied and plain (plan 229).
    cache_proxy: crate::cache_proxy::HealthView,
    /// Requests served since this daemon started, by route (F222).
    requests: route_counts::RequestCounts,
    /// The pane observer's passes, captures and replays since start (F258).
    pane_observer: crate::pane_observer::ObserverCountsView,
}

#[derive(serde::Serialize)]
struct StoreHealth {
    status: &'static str,
    timeout_ms: u64,
}

async fn health(State(state): State<AppState>) -> Response {
    let checked = state.services.status.check_health().await;
    let healthy = checked.is_ok();
    let data = Health {
        status: if healthy { "healthy" } else { "unhealthy" },
        build: BUILD,
        commit: state.services.build_commit.as_deref(),
        offline: state.services.offline,
        machine: state.machine_alias,
        retired_harnesses: &state.services.retired_harnesses,
        store: StoreHealth {
            status: if healthy { "healthy" } else { "unavailable" },
            timeout_ms: pij_store::migrate::STORE_WAIT_TIMEOUT.as_millis() as u64,
        },
        pid: std::process::id(),
        ddocs: state
            .services
            .ddocs
            .path()
            .map(|path| path.display().to_string()),
        gh: state
            .services
            .gh
            .path()
            .map(|path| path.display().to_string()),
        spawns: pij_core::spawns::snapshot(),
        registrations: state.registration.counts(),
        cache_proxy: state.services.cache_proxy.health(),
        requests: state.route_counts.snapshot(),
        pane_observer: state.services.observer_counts.snapshot(),
    };
    match checked {
        Ok(()) => envelope(StatusCode::OK, &Envelope::ok("pij ping", data)),
        Err(error) => {
            let mut response = Envelope::refused("pij ping", ErrorKind::Adapter, error.to_string());
            response.data = Some(data);
            envelope(StatusCode::SERVICE_UNAVAILABLE, &response)
        }
    }
}

#[derive(Deserialize)]
struct RegistrationRequest {
    #[serde(flatten)]
    claim: Registration,
    #[serde(
        default,
        rename = "HARNESS_SESSION_ID",
        alias = "harness_session",
        alias = "harnessSession"
    )]
    harness_session: Option<String>,
    #[serde(default)]
    native_extension_delivery: bool,
    /// Why the client is registering (plan 211): `explicit`, `receive`,
    /// `heartbeat`, `shim` or `lease-retry`. Advisory: it labels the attempt
    /// counters and decides nothing.
    #[serde(default)]
    attempt: Option<String>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum RegistrationBinding {
    Created,
    Rebound,
    Same,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum ProcSource {
    Harness,
    Pane,
}

struct PaneHarnessIdentity {
    proc: ProcIdentity,
    source: ProcSource,
    subtree: Vec<ProcIdentity>,
}

/// Daemon-derived selection and subtree evidence, never caller assertions.
/// Only register may select a claimed member; adopt does not carry a claim here.
async fn pane_harness_identity(
    state: &AppState,
    pane_pid: u32,
    harness: Harness,
) -> Result<Option<PaneHarnessIdentity>> {
    let candidate = tokio::task::spawn_blocking(move || {
        pij_tmux::harness_process_tree(pane_pid, harness, pij_harnesses::proc::local_start)
    })
    .await
    .map_err(|error| PijError::Adapter {
        adapter: "harness-process".to_string(),
        message: error.to_string(),
    })?;
    if let Some(observed) = candidate
        && state
            .services
            .liveness
            .proc_start(observed.identity.pid)
            .await?
            == Some(observed.identity.proc_start)
    {
        let source = if observed.identity.pid == pane_pid {
            ProcSource::Pane
        } else {
            ProcSource::Harness
        };
        return Ok(Some(PaneHarnessIdentity {
            proc: observed.identity,
            source,
            subtree: observed.subtree,
        }));
    }
    Ok(state
        .services
        .liveness
        .proc_start(pane_pid)
        .await?
        .map(|proc_start| {
            let proc = ProcIdentity {
                pid: pane_pid,
                proc_start,
            };
            PaneHarnessIdentity {
                proc,
                source: ProcSource::Pane,
                subtree: vec![proc],
            }
        }))
}

/// Registration-only metadata; it never becomes durable descriptor state.
#[derive(Deserialize, Serialize)]
struct RegistrationResponse {
    #[serde(flatten)]
    descriptor: SeatDescriptor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding: Option<RegistrationBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proc_source: Option<ProcSource>,
    /// The daemon-owned quiet interval after a human edit, in milliseconds
    /// (plan 136). The extension reads it here rather than restating 60000:
    /// one definition (`pij_core::delivery::DEFAULT_TYPING_GRACE_MS`), one
    /// resolver (`resolve_typing_grace_ms`), one answer.
    ///
    /// OPTIONAL ON THE WIRE, and deliberately so: this daemon always sends it,
    /// but a response captured before plan 136 has no such key, and a required
    /// field would make every old fixture fail to parse while a `default` would
    /// silently mint a grace of ZERO — a number nobody chose, meaning "never
    /// hold". Absent stays absent, and the extension's own fallback applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    typing_grace_ms: Option<u64>,
    /// The per-incarnation grant a native extension presents with its context
    /// reports on `/v1/activity` (plan 217, review S153-001). Only in this
    /// response; never in a roster or on the spine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_token: Option<String>,
}

/// The spine kind of a re-issued context grant (plan 217, F88).
pub const GRANT_REISSUED_KIND: &str = "context.grant.reissued";

/// Record that a registration is about to be handed a seat's standing
/// context grant, with everything the caller claimed and the connection it
/// came from. `true` only once the event is durable on the spine; on `false`
/// the caller withholds the grant (the registration itself stands).
#[allow(clippy::too_many_arguments)]
async fn audit_grant_reissue(
    state: &AppState,
    seat: &SeatDescriptor,
    claimed: &Registration,
    session: Option<&str>,
    attempt: Option<&str>,
    binding: RegistrationBinding,
    proc_source: Option<ProcSource>,
    origin: Option<std::net::SocketAddr>,
) -> bool {
    let at = match system_time_ms() {
        Ok(at) => at,
        Err(error) => {
            eprintln!(
                "pij register: {GRANT_REISSUED_KIND} for {}: {error}; grant withheld",
                seat.id
            );
            return false;
        }
    };
    let payload = serde_json::json!({
        "seat": seat.id,
        "claimed_id": claimed.id,
        "harness": claimed.harness,
        "folder": claimed.folder,
        "pane": claimed.pane,
        "pid": claimed.pid,
        "proc_start": claimed.proc_start,
        "session": session,
        "attempt": attempt,
        "binding": binding,
        "proc_source": proc_source,
        "origin": origin.map(|peer| peer.to_string()),
    });
    let event = pij_core::model::Event {
        seq: None,
        v: pij_core::wire::EVENT_VERSION,
        at,
        kind: GRANT_REISSUED_KIND.to_string(),
        seat: Some(seat.id.clone()),
        payload: payload.to_string(),
    };
    match state.services.event_bus.publish(event).await {
        Ok(_) => true,
        Err(error) => {
            eprintln!(
                "pij register: {GRANT_REISSUED_KIND} for {}: {error}; grant withheld",
                seat.id
            );
            false
        }
    }
}

/// Composition: the service returns `(descriptor, report)` from its committed
/// `put_reporting`; derive `created` on insert, `rebound` on a changed process,
/// otherwise `same`, and flatten the descriptor into this response only.
async fn register(
    State(state): State<AppState>,
    connection: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Json(mut request): Json<RegistrationRequest>,
) -> Response {
    use crate::registration::attempts::{Outcome, Path};
    let path = Path::from_client(request.attempt.as_deref());
    // Every parsed attempt counts once (plan 211; review of #148, F001): a
    // refusal here before the service is counted here, the rest by the service.
    let early = |claim: &Registration, outcome: Outcome| {
        let registration = state.registration.clone();
        let claim = claim.clone();
        async move { registration.count_early(path, &claim, outcome).await }
    };
    // A human seat is bound from its own pane by `adopt --human`; register
    // takes a harness process's claim, which a person's shell never makes.
    if Harness::parse(&request.claim.harness) == Some(Harness::Human) {
        early(&request.claim, Outcome::Refused).await;
        return refused(
            "pij register",
            "a human seat is not registered: run `pij adopt --human` in the person's tmux pane",
        );
    }
    // Vocabulary is a refusal, never a serde rejection (plan 166).
    if let Some(Err(reason)) = request
        .claim
        .role
        .as_deref()
        .map(pij_core::orchestration::check_seat_role)
    {
        early(&request.claim, Outcome::Refused).await;
        return role::RoleError::Invalid(reason).into_response("pij register");
    }
    // Native claims carry their own verified host tuple. Do not replace it with
    // the pane's shell PID while adding the ordinary registration provenance.
    let mut proc_source = request
        .native_extension_delivery
        .then_some(ProcSource::Harness);
    if !request.native_extension_delivery
        && let (Some(pane), Some(harness)) = (
            request.claim.pane.as_deref(),
            Harness::parse(&request.claim.harness),
        )
    {
        let observed = match state.services.tmux.pane_process(pane).await {
            Ok(observed) => observed,
            Err(error) => {
                early(&request.claim, Outcome::Error).await;
                return internal("pij register", error);
            }
        };
        if let Some(observed) = observed {
            match pane_harness_identity(&state, observed.pid, harness).await {
                Ok(Some(observed)) => {
                    if matches!(observed.source, ProcSource::Pane) && request.claim.pid.is_some() {
                        // The claim selects daemon-observed evidence; liveness
                        // alone cannot authorize an unrelated process in a pane.
                        let claim = request
                            .claim
                            .pid
                            .zip(request.claim.proc_start)
                            .map(|(pid, proc_start)| ProcIdentity { pid, proc_start });
                        if !claim.is_some_and(|claim| observed.subtree.contains(&claim)) {
                            early(&request.claim, Outcome::Refused).await;
                            return refused(
                                "pij register",
                                "claimed pid/proc_start is not in the daemon-observed pane process subtree; nothing was written",
                            );
                        }
                    } else {
                        request.claim.pid = Some(observed.proc.pid);
                        request.claim.proc_start = Some(observed.proc.proc_start);
                    }
                    proc_source = Some(observed.source);
                }
                Ok(None) => {
                    early(&request.claim, Outcome::Refused).await;
                    return refused(
                        "pij register",
                        "pane process disappeared before registration; nothing was written",
                    );
                }
                Err(error) => {
                    early(&request.claim, Outcome::Error).await;
                    return internal("pij register", error);
                }
            }
        }
    }
    let native = request.native_extension_delivery;
    // What the caller claimed, kept for the grant-reissue audit (plan 217).
    let claimed = request.claim.clone();
    let claimed_session = request.harness_session.clone();
    let attempt = request.attempt.clone();
    // Review S153-002 / F004: a native registration may replace the seat's
    // process and rotate its grant; it runs, with the rotation, as one owned
    // task inside the context critical section, so no size report applies in
    // between, even if this request is cancelled once the write is admitted.
    let reports = Arc::clone(&state.services.reported_context);
    let work = {
        let (registration, tmux, reports) = (
            state.registration.clone(),
            Arc::clone(&state.services.tmux),
            Arc::clone(&reports),
        );
        let (claim, session) = (request.claim, request.harness_session);
        async move {
            let registered = registration
                .register_via(path, claim, session, native.then_some(tmux.as_ref()))
                .await;
            // A failed grant leaves the seat without size reports, never
            // unregistered.
            let grant = match &registered {
                Ok((descriptor, _)) if native => reports
                    .grant(&descriptor.id, descriptor.proc)
                    .map_err(|error| eprintln!("pij register: {error}"))
                    .ok(),
                _ => None,
            };
            (registered, grant)
        }
    };
    let (registered, grant) = if native {
        match reports.exclusively(work).await {
            Ok(done) => done,
            Err(error) => return internal("pij register", error),
        }
    } else {
        work.await
    };
    match registered {
        Ok((descriptor, report)) => {
            let meta = descriptor.pane.is_none().then(|| {
                format!(
                    "verified external shim callers resolve this paneless seat from their native host/session automatically; other clients must pass id {0} explicitly or export PIJ_SESSION_ID={0}",
                    descriptor.id
                )
            });
            let binding = if report.inserted {
                RegistrationBinding::Created
            } else if report.previous_proc != descriptor.proc {
                RegistrationBinding::Rebound
            } else {
                RegistrationBinding::Same
            };
            // Convergence 135 + 136: ONE response type carries every additive
            // field. 135 added binding/proc_source here and 136 added
            // typing_grace_ms in `wire`; two structs serializing the same
            // response is how two answers to one question start drifting.
            // Registration does not prove the caller is this seat's host (F88,
            // PRD 003): a standing grant handed out again is audited with the
            // caller's evidence, and never the token, so a theft is visible.
            // An audit that did not persist withholds the reissued grant: the
            // registration stands, and the seat gets one on a later attempt.
            let context_token = match grant {
                Some((token, true)) => audit_grant_reissue(
                    &state,
                    &descriptor,
                    &claimed,
                    claimed_session.as_deref(),
                    attempt.as_deref(),
                    binding,
                    proc_source,
                    connection.map(|Extension(axum::extract::ConnectInfo(peer))| peer),
                )
                .await
                .then_some(token),
                Some((token, false)) => Some(token),
                None => None,
            };
            let mut answer = Envelope::ok(
                "pij register",
                RegistrationResponse {
                    descriptor,
                    binding: Some(binding),
                    proc_source,
                    typing_grace_ms: Some(state.typing_grace_ms),
                    context_token,
                },
            );
            answer.meta = meta;
            envelope(StatusCode::OK, &answer)
        }

        Err(RegistrationError::Refused(reason)) => refused("pij register", reason),
        Err(RegistrationError::InvalidSeatId(reason)) => seat_id_refused("pij register", reason),
        Err(RegistrationError::Retired { seat, reason }) => {
            retired_seat_refused("pij register", &seat, reason)
        }
        Err(
            ref error @ RegistrationError::PaneHeld {
                ref holder,
                ref pane,
                ref harness,
            },
        ) => pane_held_refused("pij register", holder, pane, harness, error.to_string()),
        Err(error @ RegistrationError::PaneHolderChild { .. }) => {
            pane_holder_child_refused("pij register", &error)
        }
        Err(RegistrationError::Retryable(reason)) => {
            let mut answer: Envelope<()> =
                Envelope::refused("pij register", ErrorKind::Refused, reason);
            answer.details = Some(serde_json::json!({ "retryable": true }));
            envelope(StatusCode::CONFLICT, &answer)
        }
        Err(error @ RegistrationError::NativeSessionHold(_)) => {
            let mut answer: Envelope<()> =
                Envelope::refused("pij register", ErrorKind::Refused, error.to_string());
            answer.details =
                Some(serde_json::json!({ "retryable": true, "hold": "native-session" }));
            envelope(StatusCode::CONFLICT, &answer)
        }
        Err(error @ RegistrationError::NativeHolderCurrent(_)) => {
            let mut answer: Envelope<()> =
                Envelope::refused("pij register", ErrorKind::Refused, error.to_string());
            answer.details =
                Some(serde_json::json!({ "retryable": true, "hold": "native-holder" }));
            envelope(StatusCode::CONFLICT, &answer)
        }
        Err(RegistrationError::Runtime(error)) => internal("pij register", error),
    }
}

/// The first memorable name this roster does not already hold.
///
/// Extracted from the route so it can be TESTED (review round 2 found the loop had
/// no coverage at all): the candidate order is deterministic per seed, so a test
/// pre-registers the first candidate and asserts allocation advances — which the
/// inline version could not express, because the seed was minted inside the route.
///
/// `Ok(None)` means the space is exhausted, which is a refusal rather than an
/// error: nothing failed, there is simply no name left.
async fn allocate_memorable_id(registry: &dyn Registry, seed: &str) -> Result<Option<SeatId>> {
    for candidate in memorable_pij_id_candidates(seed) {
        if registry.get(&candidate).await?.is_none() {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

/// Read and publish the tombstone that a revive is about to replace. Reading
/// registry truth here makes the ordering load-bearing: moving this call after
/// the overwrite fails because the post-mortem no longer exists.
async fn publish_revive_postmortem(state: &AppState, seat_id: &SeatId) -> Result<()> {
    let previous =
        state
            .services
            .registry
            .get(seat_id)
            .await?
            .ok_or_else(|| PijError::Adapter {
                adapter: "spawn".to_string(),
                message: format!("cannot preserve revive history for absent seat `{seat_id}`"),
            })?;
    if previous.tombstoned_at.is_none() {
        return Err(PijError::Adapter {
            adapter: "spawn".to_string(),
            message: format!("cannot preserve revive history for live seat `{seat_id}`"),
        });
    }
    let payload = serde_json::json!({
        "tombstoned_at": previous.tombstoned_at,
        "reason": previous.tombstone_reason,
        "role": previous.role,
        "semantic_state": previous.semantic_state,
    })
    .to_string();
    state
        .services
        .event_bus
        .publish(Event {
            seq: None,
            v: wire::EVENT_VERSION,
            at: system_time_ms()?,
            kind: REVIVE_POSTMORTEM_EVENT_KIND.to_string(),
            seat: Some(previous.id),
            payload,
        })
        .await?;
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) struct ExistingSeatPolicy {
    pub(crate) allow_absent: bool,
}

async fn spawn_seat(State(state): State<AppState>, Json(request): Json<SpawnRequest>) -> Response {
    if state.services.retired_harnesses.contains(&request.harness) && !request.allow_retired {
        let alternative = if request.harness == Harness::Omp {
            "use another harness"
        } else {
            "use omp"
        };
        return refused(
            "pij spawn",
            format!(
                "harness {} is retired on this machine; {alternative} (or pass --allow-retired)",
                request.harness
            ),
        );
    }
    launch_seat(
        &state,
        request,
        ExistingSeatPolicy { allow_absent: true },
        "pij spawn",
    )
    .await
}

/// Launch one seat under the spawn lock. Spawn and revive routes share this
/// transition so allocation, argv-derived stamps, rollback, and persistence
/// have exactly one owner.
pub(crate) async fn launch_seat(
    state: &AppState,
    request: SpawnRequest,
    existing_policy: ExistingSeatPolicy,
    command_name: &'static str,
) -> Response {
    let spawn_guard = state.services.spawn_waits.hold().await;
    launch_seat_locked(
        state,
        request,
        existing_policy,
        command_name,
        spawn_guard,
        None,
    )
    .await
}

/// The caller retains the same guard from revive observation through launch.
///
/// R309-01: the launch runs in its own task, which owns the guard. A request
/// that goes away (its connection cut by a stop's drain, or its client gone)
/// drops only its wait for the answer: the task still writes the row it
/// launched a pane for, holding the spawn lock until then, so a resend of the
/// same key and [`crate::spawn_waits::SpawnWaits::stop`] both wait for that
/// row. After the row, the task waits for the bind only while its caller is
/// there; once the caller goes, it stops waiting, and the unsettled watch
/// hands the seat to the parent (F211), as a dropped request always did.
async fn launch_seat_locked(
    state: &AppState,
    request: SpawnRequest,
    existing_policy: ExistingSeatPolicy,
    command_name: &'static str,
    spawn_guard: crate::spawn_waits::SpawnHold,
    revive_receipt: Option<revive::Receipt>,
) -> Response {
    let owner = state.clone();
    // Never sent: dropped with this request, it tells the task its caller went.
    let (caller, gone) = tokio::sync::oneshot::channel::<()>();
    let launch = tokio::spawn(async move {
        launch_owned(
            &owner,
            request,
            existing_policy,
            command_name,
            spawn_guard,
            revive_receipt,
            gone,
        )
        .await
    });
    let answer = launch.await;
    drop(caller);
    answer.unwrap_or_else(|error| internal(command_name, format!("the launch failed: {error}")))
}

async fn launch_owned(
    state: &AppState,
    request: SpawnRequest,
    existing_policy: ExistingSeatPolicy,
    command_name: &'static str,
    spawn_guard: crate::spawn_waits::SpawnHold,
    revive_receipt: Option<revive::Receipt>,
    gone: tokio::sync::oneshot::Receiver<()>,
) -> Response {
    // F255: once the daemon is stopping, no launch starts; the caller sends
    // it again to the next daemon. Checked under the spawn lock, so a launch
    // is either refused here or past its row write before the stop.
    if state.services.spawn_waits.stopping() {
        return stopping_refused(command_name);
    }
    if let Some(id) = request.id.as_ref()
        && id.as_str().trim().is_empty()
    {
        return refused(command_name, "--id must be non-empty when supplied");
    }
    // F127: a spawn's explicit id takes the closed grammar (every live id fits
    // it). A revive names an existing row and is looked up below.
    if existing_policy.allow_absent
        && let Some(Err(reason)) = request.id.as_ref().map(pij_core::model::check_seat_id)
    {
        return seat_id_refused(command_name, reason);
    }
    if !Path::new(&request.cwd).is_absolute() {
        return refused(
            command_name,
            "--cwd must be absolute so the descriptor cannot depend on daemon cwd",
        );
    }
    if !pij_core::admission::printable_path(&request.cwd) {
        return refused(
            command_name,
            "--cwd must not contain a control character or line break: pij names a seat's \
             folder in daemon-authored messages (F133)",
        );
    }
    // F267 step 2 (deer new-1): named only once the folder is known printable.
    spawn_guard.name(format!(
        "a spawn into {} not yet past its checks",
        request.cwd
    ));
    let wait_seconds = request.wait_seconds.unwrap_or(DEFAULT_SPAWN_WAIT_SECONDS);
    let no_wait = request.no_wait;
    let trust_folder = request.trust_folder;
    if trust_folder && no_wait {
        return refused(
            command_name,
            "--trust-folder answers a folder-trust prompt while the spawn waits; it can't be used with --no-wait",
        );
    }
    let mut request = request;
    // PRD 007 req-07: a spawn with a role reads it, fills its parameters and
    // builds its first turn before any launch; every refusal here launches
    // nothing.
    let starting = match request.as_role.take() {
        None => None,
        Some(as_role) => {
            match spawn_role::prepare(state, &mut request, as_role, command_name).await {
                Ok(prepared) => Some(prepared),
                Err(response) => return *response,
            }
        }
    };
    let placement = request.role.is_some();
    // Plan 166: a role is stamped from above. Refuse before any launch; the
    // daemon-resolved caller becomes the parent and the role's author.
    let governor = match request.role.as_deref() {
        None => None,
        Some(role) => {
            if let Err(reason) = pij_core::orchestration::check_placement_role(role) {
                return role::RoleError::Invalid(reason).into_response(command_name);
            }
            let caller = request.caller.take().unwrap_or_default();
            let actor =
                match identity::resolve_seat(state, command_name, caller.session_id, caller.pane)
                    .await
                {
                    identity::Resolved::Seat(seat, _) => seat.id,
                    identity::Resolved::Refusal(response) => return response,
                };
            if let Some(parent) = request.parent.as_ref().filter(|parent| **parent != actor) {
                return role::RoleError::Placement {
                    code: "E-RS-OWNERSHIP",
                    reason: format!(
                        "--parent {parent} is not the spawner {actor}; a role from above makes the spawner the parent"
                    ),
                    details: serde_json::json!({"operation": "spawn", "caller": actor, "claimed_parent": parent}),
                }
                .into_response(command_name);
            }
            request.parent = Some(actor.clone());
            Some(actor)
        }
    };

    let session = match request.session.as_deref() {
        Some(session) if !session.trim().is_empty() => session.to_string(),
        Some(_) => return refused(command_name, "--session must be non-empty"),
        None => {
            let Some(caller_pane) = request.caller_pane.as_deref() else {
                return refused(
                    command_name,
                    "no caller pane was supplied — pass --session <tmux> explicitly",
                );
            };
            let panes = match state.services.tmux.list_panes().await {
                Ok(panes) => panes,
                Err(error) => return internal(command_name, error),
            };
            let Some(pane) = panes.iter().find(|pane| pane.id == caller_pane) else {
                return refused(
                    command_name,
                    format!(
                        "caller pane `{caller_pane}` did not resolve to a tmux session — pass --session <tmux> explicitly"
                    ),
                );
            };
            pane.session.clone()
        }
    };
    if session == pij_tmux::CONTROL_SESSION {
        return control_session_refused(command_name);
    }
    // F280: an alt is read from the file now; a refusal launches nothing.
    let alt = match request.alt.as_deref() {
        None => None,
        Some(name) => match pij_harnesses::alts::resolve(
            &state.services.harness_alts,
            pij_harnesses::alts::home().as_deref(),
            request.harness,
            name,
        ) {
            Ok(alt) => Some(alt),
            Err(refusal) => return alt_refused(command_name, &refusal),
        },
    };

    // The caller's spawn guard keeps classification, observed launch, and the
    // descriptor write in one daemon-local critical section. F255: a keyed
    // spawn sent again finds its launch's row here, under the same guard, and
    // is answered with that seat; it never launches twice.
    let spawn_id = match request.spawn_id.take() {
        Some(key) => {
            if !is_spawn_id(&key) {
                return refused(
                    command_name,
                    "spawn_id must be `s-` and 32 lowercase hex digits, as pij mints it",
                );
            }
            let launched = match state.services.registry.list_launched(&key).await {
                Ok(launched) => launched,
                Err(error) => return internal(command_name, error),
            };
            if !launched.is_empty() {
                return answer_again(
                    state,
                    command_name,
                    request,
                    &key,
                    launched,
                    spawn_guard,
                    gone,
                )
                .await;
            }
            key
        }
        None => match mint_spawn_id() {
            Ok(spawn_id) => spawn_id,
            Err(error) => return internal(command_name, error),
        },
    };
    let (seat_id, displaced) = match request.id.clone() {
        Some(id) => match state.services.registry.get(&id).await {
            Ok(Some(existing)) if existing.tombstoned_at.is_none() => {
                let reason = if existing_policy.allow_absent {
                    format!(
                        "seat `{id}` already exists and is not tombstoned — choose another --id or tombstone it before respawning"
                    )
                } else {
                    format!("seat `{id}` is live, so it cannot be revived")
                };
                return refused(command_name, reason);
            }
            Ok(Some(existing)) => (id, Some(existing)),
            Ok(None) if existing_policy.allow_absent => (id, None),
            Ok(None) => {
                return refused(
                    command_name,
                    format!("seat `{id}` does not exist, so it cannot be revived"),
                );
            }
            Err(error) => return internal(command_name, error),
        },
        None if existing_policy.allow_absent => {
            match allocate_memorable_id(&*state.services.registry, &spawn_id).await {
                Ok(Some(id)) => (id, None),
                Ok(None) => {
                    return refused(
                        command_name,
                        "every memorable name is taken — pass an explicit --id",
                    );
                }
                Err(error) => return internal(command_name, error),
            }
        }
        None => return refused(command_name, "revive requires an existing seat id"),
    };
    spawn_guard.name(format!(
        "seat {seat_id} (spawn {spawn_id}, folder {})",
        request.cwd
    ));

    // Plan 229 (c-spawn-gate): a Copilot seat on a Claude model is wired to
    // the cache proxy only when its status route says ready and serves the
    // model; a seat spawned with --no-cache-proxy stays out on revive.
    let opted_out = request.no_cache_proxy
        || displaced
            .as_ref()
            .and_then(|seat| seat.cache_proxy.as_ref())
            .is_some_and(pij_core::model::SeatCacheProxy::opted_out);
    let (cache_proxy, copilot_provider) = state
        .services
        .cache_proxy
        .gate(request.harness, request.model.as_deref(), opted_out)
        .await;
    let plan = match build_spawn_plan(SpawnPlanInput {
        seat_id: seat_id.clone(),
        spawn_id: spawn_id.clone(),
        harness: request.harness,
        executable: request.executable,
        model: request.model,
        resolved_provider: None,
        effort: request.effort,
        accept_inbound: request.accept_inbound,
        resume: request.resume.clone(),
        copilot_provider,
        alt: alt.clone(),
    }) {
        Ok(plan) => plan,
        Err(error) => return refused(command_name, error),
    };
    if request.allow_retired && state.services.retired_harnesses.contains(&request.harness) {
        let at = match system_time_ms() {
            Ok(at) => at,
            Err(error) => return internal(command_name, error),
        };
        if let Err(error) = state
            .services
            .event_bus
            .publish(Event {
                seq: None,
                v: wire::EVENT_VERSION,
                at,
                kind: "spawn.retired-harness-override".to_string(),
                seat: Some(seat_id.clone()),
                payload: serde_json::json!({
                    "harness": request.harness,
                    "allow_retired": true,
                    "spawn_id": spawn_id,
                })
                .to_string(),
            })
            .await
        {
            return internal(command_name, error);
        }
    }
    let requested_model = plan.model.clone();
    let (status_path, log_path) = spawn_evidence_paths(&spawn_id);
    if let Some(parent) = status_path.parent()
        && let Err(error) = tokio::fs::create_dir_all(parent).await
    {
        return internal(command_name, error);
    }
    // F265: this key has no row, so any status or log at its paths is an
    // earlier rowless launch's (a raw HTTP caller can reuse a key); read as
    // this launch's, its exit would answer for a child that never ran. This
    // launch's own wrapper writes them afresh.
    for stale in [&status_path, &log_path] {
        match tokio::fs::remove_file(stale).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return internal(command_name, error);
            }
            _ => {}
        }
    }
    let wrapper_executable = match std::env::current_exe()
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
    {
        Some(path) => usable_observer_executable(&path),
        None => {
            return internal(
                command_name,
                PijError::Adapter {
                    adapter: "spawn".to_string(),
                    message: "the running pij-rs executable path is not valid UTF-8".to_string(),
                },
            );
        }
    };
    let mut command =
        match observed_launch_command(&plan, wrapper_executable, &status_path, &log_path) {
            Ok(command) => command,
            Err(error) => return internal(command_name, error),
        };
    let codex_socket = if plan.harness == Harness::Codex {
        let path = state
            .services
            .codex_sockets
            .join(format!("{spawn_id}.sock"));
        let Some(path) = path.to_str().filter(|s| s.len() < 104) else {
            return internal(
                command_name,
                "Codex socket requires a shorter UTF-8 state directory",
            );
        };
        command
            .args
            .splice(1..1, ["--codex-socket".into(), path.into()]);
        Some(path.to_owned())
    } else {
        None
    };
    let name = request
        .name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| seat_id.as_str().to_string());
    let pane = match state
        .services
        .tmux
        .new_window(&session, &name, &request.cwd, Some(&command))
        .await
    {
        Ok(pane) => pane,
        Err(error) => return internal(command_name, error),
    };
    // F211: from here a harness may come up whatever this request does next.
    // The launch is recorded before the row, so a restart at any later point
    // finds it; until the caller is answered with the seat, a binding is
    // handed to the parent, and dropping this request unanswered counts.
    let launch = crate::spawn_waits::Launch {
        spawn_id: spawn_id.clone(),
        seat: seat_id.clone(),
        pane: Some(pane.id.clone()),
        parent: request.parent.clone(),
    };
    if let Err(error) = publish_spawn_launched(state, &launch).await {
        eprintln!("pij-rs: spawn {spawn_id}: launch not recorded: {error}");
    }
    let watch = state.services.spawn_waits.watch(launch);
    if displaced.is_some()
        && let Err(error) = publish_revive_postmortem(state, &seat_id).await
    {
        let _ = state.services.tmux.kill(&pane.id).await;
        watch.withdrawn();
        return internal(command_name, error);
    }

    // Carry seat and launch intent into the fresh row; never carry possession.
    // `proc` remains absent until the new incarnation registers.
    let mut descriptor = SeatDescriptor::new(seat_id, plan.harness, request.cwd);
    descriptor.pane = Some(pane.id.clone());
    descriptor.parent = request.parent;
    descriptor.cross_session_inbound_accept = Some(plan.cross_session_inbound_accept);
    descriptor.spawn_id = Some(spawn_id);
    descriptor.codex_socket = codex_socket;
    descriptor.model = plan.model;
    descriptor.provider = plan.provider;
    descriptor.effort = plan.effort;
    descriptor.cache_proxy = cache_proxy;
    descriptor.alt = alt.map(|alt| pij_core::model::SeatAlt {
        name: alt.name,
        home: alt.claude_home,
    });
    // A resumed launch keeps its conversation key, so no later registration can
    // mistake the relaunch for a different conversation (plan 156 rule 3).
    descriptor.harness_session = request.resume;
    let written = match (governor, request.role) {
        (Some(actor), Some(role)) => state
            .services
            .roles
            .place(
                &actor,
                pij_store::Placement::Spawn(Box::new(descriptor.clone())),
                &role,
            )
            .await
            .map(|receipt| receipt.descriptor)
            .map_err(|error| error.to_string()),
        // A fresh launch row: for a revive it replaces the retired row, an
        // owner's close included, which only revive may lift (F149).
        _ => state
            .services
            .registry
            .put_lifting_owner_close(descriptor.clone(), false)
            .await
            .map(|_| descriptor.clone())
            .map_err(|error| error.to_string()),
    };
    let mut descriptor = match written {
        Ok(written) => written,
        Err(write_error) => {
            // No row was written, so nothing can bind: the pane goes.
            let message = match roll_back(state, &pane.id, watch, None).await {
                Ok(()) => format!(
                    "observed launch in pane {} but registry write failed ({write_error}); the pane was removed",
                    pane.id
                ),
                Err(rollback_error) => format!(
                    "observed launch in pane {} but registry write failed ({write_error}); rollback also failed ({rollback_error})",
                    pane.id
                ),
            };
            return internal(
                command_name,
                PijError::Adapter {
                    adapter: "spawn".to_string(),
                    message,
                },
            );
        }
    };
    // PRD 007 req-07: one writer commit records the first turn and the
    // holding before the seat receives anything. A refused commit rolls the
    // spawn back through the failed-row-write path. That is a POLICY, not a
    // brake: the commit's result decides whether the spawn survives.
    let details = match starting {
        Some(prepared) => match spawn_role::commit(state, prepared, &descriptor).await {
            Ok(receipt) => {
                // The assign stamped the seat role on the row; the receipt's
                // `data` is this snapshot, so it carries the same answer as
                // `details.role.seat_role` (finding ACC-SPAWNAS-ROLE-CONFLICT).
                if let Some(seat_role) = receipt["role"]["seat_role"].as_str() {
                    descriptor.role = Some(seat_role.to_string());
                }
                Some(receipt)
            }
            Err(refusal) => {
                let mut refusal = refusal;
                refusal.message = match roll_back(state, &pane.id, watch, Some(&descriptor.id))
                    .await
                {
                    Ok(()) => format!(
                        "{}; the seat {} was rolled back (its pane {} removed, its row tombstoned)",
                        refusal.message, descriptor.id, pane.id
                    ),
                    Err(rollback_error) => format!(
                        "{}; rolling the seat {} back also failed ({rollback_error})",
                        refusal.message, descriptor.id
                    ),
                };
                return spawn_role::step_refused(
                    command_name,
                    "the one writer commit (first turn and holding)",
                    &refusal,
                );
            }
        },
        None => match revive_receipt {
            Some(receipt) => Some(serde_json::json!(receipt)),
            None if existing_policy.allow_absent || placement => {
                Some(serde_json::json!({"warning": spawn_role::NO_ROLE}))
            }
            None => None,
        },
    };
    drop(spawn_guard);
    answer_launch(
        state,
        command_name,
        Waiting {
            descriptor,
            pane: pane.id,
            requested_model,
            trust_folder,
            no_wait,
            wait_seconds,
            details,
            watch,
            status_path,
            log_path,
            gone,
        },
    )
    .await
}

/// Roll a launch back: remove its own pane (by id, never by name or pattern),
/// withdraw its watch and, when its row was written, tombstone that row. The
/// one path for a failed row write and a refused role commit (PRD 007 req-07),
/// so the two cannot drift.
///
/// # Errors
/// What failed, after trying every step.
async fn roll_back(
    state: &AppState,
    pane: &str,
    watch: crate::spawn_waits::WaitGuard,
    written: Option<&SeatId>,
) -> std::result::Result<(), String> {
    let killed = state.services.tmux.kill(pane).await;
    watch.withdrawn();
    let tombstoned = match written {
        Some(seat) => state
            .services
            .registry
            .tombstone(seat, "spawn rolled back: its role commit was refused")
            .await
            .map(|_| ()),
        None => Ok(()),
    };
    let failed: Vec<String> = [killed.err(), tombstoned.err()]
        .into_iter()
        .flatten()
        .map(|error| error.to_string())
        .collect();
    if failed.is_empty() {
        Ok(())
    } else {
        Err(failed.join("; "))
    }
}

/// F255: a keyed spawn sent again after its answer was lost (a daemon bounce
/// cut it). `launched` is every row naming its key. The live one is answered
/// as the first send would have been: waited on until it binds, or at once
/// with `no_wait`. Nothing is launched. BRAKES, each of which only refuses:
/// no live row, or a row for a different request (harness, folder, parent or
/// explicit id), since a key repeats one request.
async fn answer_again(
    state: &AppState,
    command_name: &'static str,
    request: SpawnRequest,
    key: &str,
    launched: Vec<SeatDescriptor>,
    spawn_guard: crate::spawn_waits::SpawnHold,
    gone: tokio::sync::oneshot::Receiver<()>,
) -> Response {
    let Some(seat) = launched
        .iter()
        .find(|seat| seat.tombstoned_at.is_none())
        .cloned()
    else {
        let closed = launched.first().map_or("", |seat| seat.id.as_str());
        return refused(
            command_name,
            format!(
                "spawn {key} already launched seat {closed}, which has since closed; a spawn id \
                 launches once, so send the spawn with a new one"
            ),
        );
    };
    if seat.harness != request.harness
        || seat.folder != request.cwd
        || seat.parent != request.parent
        || request.id.as_ref().is_some_and(|id| *id != seat.id)
    {
        return refused(
            command_name,
            format!(
                "spawn {key} launched seat {} for a different request (its harness, folder, \
                 parent or id differ); a spawn id is sent again only with the request it keys",
                seat.id
            ),
        );
    }
    let (Some(launch), Some(pane)) = (crate::spawn_waits::Launch::of(&seat), seat.pane.clone())
    else {
        return refused(
            command_name,
            format!(
                "spawn {key} names seat {}, which has no pane to wait on",
                seat.id
            ),
        );
    };
    // R309-03: a launch already settled with a bound seat is never re-armed.
    let watch = state
        .services
        .spawn_waits
        .watch_again(launch, seat.proc.is_some());
    drop(spawn_guard);
    // Review of #345, N4: a resend of a spawn with a role answers with the
    // first send's seat; when that seat holds no such role (the first send's
    // role commit never landed), say so with the assign that gives it one.
    let details = match request.as_role.as_ref() {
        Some(as_role) => {
            let held = state
                .services
                .directory
                .store()
                .open_assignments(seat.id.as_str())
                .await
                .unwrap_or_default()
                .iter()
                .any(|row| row.role == as_role.role && row.instance == as_role.instance);
            (!held).then(|| {
                let address = if as_role.instance.is_empty() {
                    as_role.role.clone()
                } else {
                    format!("{}/{}", as_role.role, as_role.instance)
                };
                serde_json::json!({"warnings": [format!(
                    "this resend found seat {}, which the first send launched, holding no role {}: its role commit did not land. Give it the role: pij directory assign {} {} --why <text>",
                    seat.id,
                    pij_core::render::name(&as_role.role),
                    pij_core::directory::shell_word(&address),
                    seat.id
                )]})
            })
        }
        None => None,
    };
    let (status_path, log_path) = spawn_evidence_paths(key);
    answer_launch(
        state,
        command_name,
        Waiting {
            descriptor: seat,
            pane,
            requested_model: request.model,
            trust_folder: request.trust_folder,
            no_wait: request.no_wait,
            wait_seconds: request.wait_seconds.unwrap_or(DEFAULT_SPAWN_WAIT_SECONDS),
            details,
            watch,
            status_path,
            log_path,
            gone,
        },
    )
    .await
}

/// A launch whose row is written, as its spawn answers it.
struct Waiting {
    descriptor: SeatDescriptor,
    pane: String,
    requested_model: Option<String>,
    trust_folder: bool,
    no_wait: bool,
    wait_seconds: u64,
    details: Option<serde_json::Value>,
    watch: crate::spawn_waits::WaitGuard,
    status_path: PathBuf,
    log_path: PathBuf,
    /// Resolves when the request waiting on this answer goes away.
    gone: tokio::sync::oneshot::Receiver<()>,
}

/// Answer a launch: at once with `no_wait`, else once its seat binds, its
/// child exits, its pane goes, or the wait runs out; or stop waiting when
/// the caller goes (R309-01), leaving the watch unsettled (F211).
async fn answer_launch(state: &AppState, command_name: &'static str, waiting: Waiting) -> Response {
    let Waiting {
        descriptor,
        pane,
        requested_model,
        trust_folder,
        no_wait,
        wait_seconds,
        details,
        watch,
        status_path,
        log_path,
        gone,
    } = waiting;
    let answer = async move {
        if no_wait {
            let answer = spawn_success(command_name, descriptor, details);
            watch.answered("dispatched");
            return answer;
        }
        wait_for_bind(
            state,
            command_name,
            descriptor,
            pane,
            requested_model,
            trust_folder,
            wait_seconds,
            details,
            watch,
            status_path,
            log_path,
        )
        .await
    };
    // F264: a caller already gone wins over an answer ready at once (a
    // `--no-wait` dispatch), which would settle the launch as answered for
    // nobody and keep its seat from the parent.
    tokio::select! {
        biased;
        _ = gone => StatusCode::NO_CONTENT.into_response(),
        answer = answer => answer,
    }
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_bind(
    state: &AppState,
    command_name: &'static str,
    descriptor: SeatDescriptor,
    pane: String,
    requested_model: Option<String>,
    trust_folder: bool,
    wait_seconds: u64,
    details: Option<serde_json::Value>,
    watch: crate::spawn_waits::WaitGuard,
    status_path: PathBuf,
    log_path: PathBuf,
) -> Response {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_seconds);
    let mut last_output = String::new();
    let failed = |seat: SeatDescriptor,
                  exit_code: Option<i32>,
                  reason: String,
                  status: StatusCode,
                  last_output: String,
                  watch: crate::spawn_waits::WaitGuard| {
        let log_path = log_path.clone();
        async move {
            report_spawn_failure(
                state,
                command_name,
                &seat,
                SpawnFailure {
                    exit_code,
                    reason: &reason,
                    status,
                    last_output: &last_output,
                    log_path: &log_path,
                },
                watch,
            )
            .await
        }
    };
    let mut trust_key_at: Option<tokio::time::Instant> = None;
    loop {
        // One read of the whole screen: the log keeps its bottom rows, and a
        // folder-trust prompt (F215) is looked for in all of it, because
        // Claude draws its prompt at the top of a tall pane.
        if let Ok(screen) = state.services.tmux.capture(&pane, u32::MAX).await {
            let tail = last_lines(&screen, 20);
            if !tail.trim().is_empty() {
                last_output = tail;
            }
            if let Some(prompt) =
                pij_harnesses::trust::folder_trust_prompt(descriptor.harness, &screen)
            {
                let blocked = match (trust_folder, prompt.next_key()) {
                    (false, _) => Some(trust_prompt_refusal(&prompt, &descriptor, &pane)),
                    (true, None) => Some(format!(
                        "is waiting on {} for {}, and --trust-folder can't see which row is \
                         highlighted, so it pressed nothing; the pane is left live on the prompt",
                        prompt.label(),
                        descriptor.folder
                    )),
                    (true, Some(key)) => {
                        if trust_key_at.is_none_or(|at| at.elapsed() >= TRUST_KEY_SETTLE) {
                            trust_key_at = Some(tokio::time::Instant::now());
                            state
                                .services
                                .tmux
                                .press_key(&pane, key)
                                .await
                                .err()
                                .map(|error| {
                                    format!(
                                        "is waiting on {} for {}, and --trust-folder could not \
                                         press {}: {error}; the pane is left live on the prompt",
                                        prompt.label(),
                                        descriptor.folder,
                                        key.tmux_name()
                                    )
                                })
                        } else {
                            None
                        }
                    }
                };
                if let Some(reason) = blocked {
                    return failed(
                        descriptor,
                        None,
                        reason,
                        StatusCode::CONFLICT,
                        screen.trim_end().to_string(),
                        watch,
                    )
                    .await;
                }
            }
        }
        match state.services.registry.get(&descriptor.id).await {
            Ok(Some(bound)) if bound.proc.is_some() => {
                if requested_model_matches(requested_model.as_deref(), bound.model.as_deref(), true)
                {
                    let _ = tokio::fs::remove_file(&status_path).await;
                    // A revive that waits (`--cheap`) keeps its receipt too.
                    let answer = spawn_success(command_name, bound, details);
                    watch.answered("bound");
                    return answer;
                }
                let actual = bound.model.as_deref().unwrap_or("no-model");
                let footer_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
                loop {
                    if let Ok(output) = state.services.tmux.capture(&pane, 20).await
                        && !output.trim().is_empty()
                    {
                        let footer_visible = output.contains(actual);
                        last_output = output;
                        if footer_visible {
                            break;
                        }
                    }
                    if tokio::time::Instant::now() >= footer_deadline {
                        break;
                    }
                    let _held = route_counts::HeldSpan::start();
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                let reason = format!(
                    "model-mismatch: requested {}, actual {actual}",
                    requested_model.as_deref().unwrap_or("default")
                );
                return failed(
                    bound,
                    None,
                    reason,
                    StatusCode::BAD_GATEWAY,
                    last_output,
                    watch,
                )
                .await;
            }
            Ok(_) => {}
            Err(error) => {
                let reason = format!("could not read the seat's row while waiting: {error}");
                return failed(
                    descriptor,
                    None,
                    reason,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    last_output,
                    watch,
                )
                .await;
            }
        }
        match read_spawn_exit(&status_path).await {
            Ok(Some(exit_code)) => {
                return failed(
                    descriptor,
                    Some(exit_code),
                    "child exited before registration".to_string(),
                    StatusCode::BAD_GATEWAY,
                    last_output,
                    watch,
                )
                .await;
            }
            Ok(None) => {}
            Err(error) => {
                let reason = format!("could not read the launch's exit status: {error}");
                return failed(
                    descriptor,
                    None,
                    reason,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    last_output,
                    watch,
                )
                .await;
            }
        }
        let pane_exists = match state.services.tmux.list_panes().await {
            Ok(panes) => panes.iter().any(|listed| listed.id == pane),
            Err(error) => {
                let reason = format!("could not list tmux panes while waiting: {error}");
                return failed(
                    descriptor,
                    None,
                    reason,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    last_output,
                    watch,
                )
                .await;
            }
        };
        if !pane_exists {
            return failed(
                descriptor,
                None,
                "pane disappeared before registration and before an exit code was recorded"
                    .to_string(),
                StatusCode::BAD_GATEWAY,
                last_output,
                watch,
            )
            .await;
        }
        if tokio::time::Instant::now() >= deadline {
            let mut reason = format!("timed out after {wait_seconds}s waiting for registration");
            // Plan 181: say what holds a Codex seat off its prompt.
            if descriptor.harness == Harness::Codex {
                let seen =
                    pij_harnesses::codex::launch_blocker(&last_output).unwrap_or_else(|| {
                        "Codex is at its prompt, but no registration arrived".to_string()
                    });
                reason = format!("{reason}: {seen}");
            }
            return failed(
                descriptor,
                None,
                reason,
                StatusCode::GATEWAY_TIMEOUT,
                last_output,
                watch,
            )
            .await;
        }
        let _held = route_counts::HeldSpan::start();
        tokio::time::sleep(SPAWN_POLL_INTERVAL).await;
    }
}

/// Answer a spawn that failed after its pane was launched (F211). The answer
/// names the seat, its pane, its spawn id and how to close it, because the
/// harness may still be running or still coming up. Nothing is killed: the
/// daemon cannot tell a dead launch from a slow one, and the caller decides.
/// The watch settles only once the answer is built: an answer that says the
/// seat is bound hands it to the caller; one that says it is not leaves a
/// later (or concurrent) binding to be handed to the parent.
async fn report_spawn_failure(
    state: &AppState,
    command_name: &'static str,
    seat: &SeatDescriptor,
    failure: SpawnFailure<'_>,
    watch: crate::spawn_waits::WaitGuard,
) -> Response {
    let reason = failure.reason.to_string();
    let answer = match spawn_failure(state, command_name, seat, failure).await {
        Ok(response) => response,
        Err(error) => internal(
            command_name,
            format!(
                "{error}; {} is still running: {}",
                launched_as(seat),
                close_command(seat)
            ),
        ),
    };
    if seat.proc.is_some() {
        watch.answered("failed-bound");
    } else {
        watch.failed(&reason);
    }
    answer
}

/// `seat <id> in pane <pane> (spawn <spawn id>)`.
fn launched_as(seat: &SeatDescriptor) -> String {
    format!(
        "seat {} in pane {} (spawn {})",
        seat.id,
        seat.pane.as_deref().unwrap_or("unknown"),
        seat.spawn_id.as_deref().unwrap_or("unknown")
    )
}

/// [`crate::spawn_waits::close_command`] for a spawned row.
fn close_command(seat: &SeatDescriptor) -> String {
    crate::spawn_waits::close_command(&seat.id, seat.pane.as_deref())
}

/// F215: why a spawn stopped at a folder-trust prompt, and the safe answer.
/// The prompt is named by its fixed label and the folder from the request,
/// never by text read from the pane. The pane is left on the prompt, so an
/// answer there still registers the seat, and its parent hears of it (F211).
fn trust_prompt_refusal(
    prompt: &pij_harnesses::trust::TrustPrompt,
    seat: &SeatDescriptor,
    pane: &str,
) -> String {
    format!(
        "is waiting on {} for {}, which pij answers only with --trust-folder; the pane is \
         left live on the prompt. To trust the folder, in pane {pane} {}. The seat then \
         registers and its parent, if any, is told. Or spawn again with --trust-folder",
        prompt.label(),
        seat.folder,
        prompt.safe_answer()
    )
}

/// F211: the durable record that a spawn launched a pane for a seat, written
/// before the seat's row so a restart at any later point can recover it.
async fn publish_spawn_launched(
    state: &AppState,
    launch: &crate::spawn_waits::Launch,
) -> Result<()> {
    state
        .services
        .event_bus
        .publish(Event {
            seq: None,
            v: wire::EVENT_VERSION,
            at: system_time_ms()?,
            kind: crate::spawn_waits::LAUNCHED.to_string(),
            seat: Some(launch.seat.clone()),
            payload: serde_json::json!({
                "spawn_id": launch.spawn_id,
                "pane": launch.pane,
                "parent": launch.parent,
            })
            .to_string(),
        })
        .await
        .map(|_| ())
}

pub(crate) fn spawn_evidence_paths(spawn_id: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join("pij-rs-spawn");
    (
        root.join(format!("{spawn_id}.status")),
        root.join(format!("{spawn_id}.log")),
    )
}

pub(crate) async fn read_spawn_exit(path: &Path) -> Result<Option<i32>> {
    let value = match tokio::fs::read_to_string(path).await {
        Ok(value) => value,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(PijError::Adapter {
                adapter: "spawn".to_string(),
                message: format!(
                    "could not read child exit status {}: {error}",
                    path.display()
                ),
            });
        }
    };
    // F148: a status file created but not yet written is no exit yet; the
    // next poll reads it whole. Read as malformed, a child's exit became a
    // 500 instead of a 502 (Linux CI).
    if value.trim().is_empty() {
        return Ok(None);
    }
    let value = value
        .trim()
        .strip_prefix("exit_code=")
        .unwrap_or(value.trim());
    value
        .parse::<i32>()
        .map(Some)
        .map_err(|error| PijError::Adapter {
            adapter: "spawn".to_string(),
            message: format!(
                "child exit status {} was not an integer: {error}",
                path.display()
            ),
        })
}

fn spawn_success(
    command_name: &'static str,
    seat: SeatDescriptor,
    details: Option<serde_json::Value>,
) -> Response {
    let pid = seat.proc.map(|identity| identity.pid);
    let bound = pid.is_some();
    let mut answer = Envelope::ok(
        command_name,
        SpawnResponse {
            seat,
            dispatched: true,
            bound,
            pid,
        },
    );
    answer.details = details;
    envelope(StatusCode::OK, &answer)
}

struct SpawnFailure<'a> {
    exit_code: Option<i32>,
    reason: &'a str,
    status: StatusCode,
    last_output: &'a str,
    log_path: &'a Path,
}

async fn spawn_failure(
    state: &AppState,
    command_name: &'static str,
    seat: &SeatDescriptor,
    failure: SpawnFailure<'_>,
) -> Result<Response> {
    let SpawnFailure {
        exit_code,
        reason,
        status,
        last_output,
        log_path,
    } = failure;
    let wrapper_output = match tokio::fs::read_to_string(log_path).await {
        Ok(output) => output,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(PijError::Adapter {
                adapter: "spawn".to_string(),
                message: format!("could not read spawn log {}: {error}", log_path.display()),
            });
        }
    };
    let observed = if last_output.trim().is_empty() {
        wrapper_output.as_str()
    } else {
        last_output
    };
    let log = if observed.trim().is_empty() {
        "no child output was captured\n".to_string()
    } else {
        last_lines(observed, 20)
    };
    tokio::fs::write(log_path, &log)
        .await
        .map_err(|error| PijError::Adapter {
            adapter: "spawn".to_string(),
            message: format!("could not write spawn log {}: {error}", log_path.display()),
        })?;
    let spawn_id = seat.spawn_id.as_deref().unwrap_or("unknown");
    let pane = seat.pane.as_deref().unwrap_or("unknown");
    state
        .services
        .event_bus
        .publish(Event {
            seq: None,
            v: wire::EVENT_VERSION,
            at: system_time_ms()?,
            kind: "spawn.failed".to_string(),
            seat: Some(seat.id.clone()),
            payload: serde_json::json!({
                "spawn_id": spawn_id,
                "pane": pane,
                "exit_code": exit_code,
                "reason": reason,
                "log_path": log_path,
                "last_output": &log,
            })
            .to_string(),
        })
        .await?;
    let exit = exit_code.map_or_else(
        || "exit code unavailable".to_string(),
        |code| format!("exit code {code}"),
    );
    // F211: the caller learns which seat its failed spawn left, and how to end it.
    let close = close_command(seat);
    let meta = format!(
        "spawn.failed: seat {} in pane {pane} (spawn {spawn_id}) {reason} ({exit}); to close it: \
         {close}; log: {}; last output:\n{log}",
        seat.id,
        log_path.display()
    );
    let mut refusal = Envelope::<SpawnResponse>::refused(command_name, ErrorKind::Adapter, meta);
    refusal.details = Some(serde_json::json!({
        "dispatched": true,
        "bound": seat.proc.is_some(),
        "seat": seat.id,
        "pane": pane,
        "spawn_id": spawn_id,
        "pid": seat.proc.map(|identity| identity.pid),
        "reason": reason,
        "close": close,
    }));
    Ok(envelope(status, &refusal))
}
fn last_lines(value: &str, count: usize) -> String {
    let lines = value.lines().collect::<Vec<_>>();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

#[derive(Deserialize)]
struct SendBodyRequest {
    #[serde(flatten)]
    message: SendRequest,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    caller: Option<CallerContext>,
    /// `--reply wake|fyi|none` on a send to `role:<id>` (plan 199).
    #[serde(default)]
    reply: Option<String>,
    /// `--limit <duration>` on a send to `role:<id>` (plan 199).
    #[serde(default)]
    limit: Option<String>,
    /// `--project <slug>`: whose directory resolves `role:<id>` (plan 199).
    #[serde(default)]
    project: Option<String>,
}

async fn send(
    State(state): State<AppState>,
    Extension(caller): Extension<auth::AuthenticatedMachine>,
    Json(mut request): Json<SendBodyRequest>,
) -> Response {
    if request.message.from.0 == pij_core::BG_ACTOR {
        return refused(
            "pij send",
            "pij-bg is a daemon-owned sender; callers cannot impersonate it",
        );
    }
    // The sending machine comes from the KEY, never from the body (plan 164
    // ruling 3): a peer is stamped with its configured alias, and a local
    // caller cannot pose as a forward to slip past this daemon's rules.
    match &caller {
        auth::AuthenticatedMachine::Peer(alias) => {
            if request.command.is_some() {
                return refused(
                    "pij send",
                    "E-RS-CONTROL-IDENTITY: remote controls require a caller proven on the target daemon",
                );
            }
            if request.message.to.machine.is_some() {
                return refused(
                    "pij send",
                    format!(
                        "{PEER_SCOPE_CODE}: paired machine `{alias}` may deliver only to this daemon's own seats; it is never relayed onward"
                    ),
                );
            }
            if let Some(claimed) = request.message.from_machine.as_deref()
                && claimed != alias.as_ref()
            {
                return refused(
                    "pij send",
                    format!(
                        "from_machine `{claimed}` disagrees with the key's machine `{alias}`; check that both peers.toml files use the same aliases"
                    ),
                );
            }
            // The origin is its own field, never folded into the id (review
            // F02): every dedupe downstream keys on (from_machine, msg_id).
            request.message.from_machine = Some(alias.to_string());
            if let Some(refusal) = at_in_msg_id(&request.message.msg_id) {
                return refusal;
            }
        }
        auth::AuthenticatedMachine::Local => {
            if request.message.from_machine.is_some() {
                return refused(
                    "pij send",
                    "from_machine is stamped from a paired machine's key; a local caller cannot assert it",
                );
            }
            if let Some(refusal) = at_in_msg_id(&request.message.msg_id) {
                return refusal;
            }
        }
    }
    let reply = if request.message.from_machine.is_none() {
        match reply_sender(
            &state,
            "send",
            &request.message.from,
            request.message.in_reply_to.as_deref(),
            request.caller.as_ref(),
        )
        .await
        {
            Ok(evidence) => evidence,
            Err(response) => return *response,
        }
    } else {
        None
    };
    // A send to `role:<id>` resolves through the directory first (plan 199).
    if let Some(response) = role_send::route(
        &state,
        role_send::RoleSendCall {
            command: "pij send",
            from: &request.message.from,
            to: &request.message.to,
            body: &request.message.body,
            msg_id: &request.message.msg_id,
            in_reply_to: request.message.in_reply_to.as_deref(),
            fyi: request.message.fyi,
            control: request.command.is_some(),
            force: request.message.force,
            reason: request.message.reason.as_deref(),
            forwarded: request.message.from_machine.is_some(),
            project: request.project.clone(),
            options: crate::delivery::role_send::RoleOptions {
                reply: request.reply.clone(),
                limit: request.limit.clone(),
            },
            caller: request.caller.as_ref(),
        },
    )
    .await
    {
        // A holder's reply addressed to a role answers too, when the role send
        // was accepted; a refused receipt is HTTP 200 too (review of #152, F002).
        if role_send::accepted(&response) {
            answered_by(
                &state,
                &request.message.from,
                request.message.in_reply_to.as_deref(),
                reply,
            )
            .await;
        }
        return response;
    }
    if request.message.fyi {
        return hold_fyi(&state, request, reply).await;
    }
    if let Some(command) = request.command {
        if request.message.to.machine.is_some() {
            return refused(
                "pij send",
                "E-RS-CONTROL-IDENTITY: remote controls require a caller proven on the target daemon",
            );
        }
        return send_control(
            &state,
            "pij send",
            ControlRequest {
                to: Some(request.message.to.seat),
                asserted_from: Some(request.message.from),
                body: request.message.body,
                command,
                msg_id: request.message.msg_id,
                in_reply_to: request.message.in_reply_to,
                caller: request.caller,
            },
        )
        .await;
    }
    let request = request.message;
    if request.to.machine.is_some() {
        return send_remote(&state, "pij send", request, None).await;
    }
    // ONE delivery path. This route used to enqueue a payload shape of its own
    // and synthesise a Queued receipt, which meant it consulted no routing
    // policy, no tombstone and no transport, published no event, and wrote a
    // payload the inbox reading that same queue could not decode. Two halves of
    // one round trip, each proven against itself. Found by u-extension.
    let forwarded = request.from_machine.is_some();
    // A forwarded message obeys THIS daemon's rules (plan 164 ruling 6): the
    // sender's --force and --reason travel with it, and the audit names the
    // machine it came from.
    let cold_check = match cold_wake::guard(
        &state,
        "pij send",
        &request.from,
        &request.to.seat,
        &request.msg_id,
        cold_wake::Override {
            force: request.force,
            reason: request.reason.as_deref(),
            from_machine: request.from_machine.as_deref(),
        },
    )
    .await
    {
        Ok(label) => label,
        Err(response) => return *response,
    };
    let (reply_from, reply_to) = (request.from.clone(), request.in_reply_to.clone());
    let note_to = request.to.seat.clone();
    let msg = Msg {
        from: request.from,
        // Stamped above from the authenticated peer key, or absent locally.
        from_machine: request.from_machine,
        to: request.to.seat,
        body: request.body,
        msg_id: request.msg_id,
        in_reply_to: request.in_reply_to,
        command: None,
    };
    let accepted = if forwarded {
        state.services.delivery.accept_forwarded(msg).await
    } else {
        state.services.delivery.accept(msg).await
    };
    match accepted {
        Ok(mut receipt) => {
            receipt.cold_check = cold_check;
            if !forwarded && !matches!(receipt.outcome, DeliveryOutcome::Refused { .. }) {
                if let Some(note) =
                    answered_by(&state, &reply_from, reply_to.as_deref(), reply).await
                {
                    add_warning(&mut receipt, note);
                }
                note_turn_wait(&state, &note_to, &mut receipt).await;
            }
            envelope(StatusCode::OK, &Envelope::ok("pij send", receipt))
        }

        Err(error) => send_failure("pij send", error),
    }
}

/// A normal send queued for a seat that is mid-turn and cannot take it until
/// that turn ends gets a receipt note saying so, and why (plan 214, C31).
/// Seats that steer (OMP, Pi, socket Claude, native Copilot with steering on)
/// get none. One registry read and, for native Copilot, one setting read,
/// only when the receipt is queued.
pub(crate) async fn note_turn_wait(state: &AppState, to: &SeatId, receipt: &mut Receipt) {
    if !matches!(receipt.outcome, DeliveryOutcome::Queued { .. }) {
        return;
    }
    let Ok(Some(seat)) = state.services.registry.get(to).await else {
        return;
    };
    if seat.state != pij_core::model::SystemState::Working {
        return;
    }
    let why = match seat.harness {
        // A human seat has no turn: it pulls with `pij inbox --wait`.
        Harness::Omp | Harness::Pi | Harness::Human => return,
        Harness::Claude if seat.cross_session_inbound_accept == Some(true) => return,
        Harness::Copilot if seat.native_extension_delivery => {
            match state
                .services
                .governance
                .store()
                .mid_turn_steering(seat.id.as_str())
                .await
            {
                Ok(false) => {
                    "its mid-turn steering is off (`pij steer on` turns it back on), so if a pij \
                     message started this turn"
                }
                _ => return,
            }
        }
        Harness::Copilot => "this Copilot seat has no native pij extension to steer it in",
        Harness::Claude => {
            "this Claude seat has no inbound socket, so pij can only type at turn end"
        }
        Harness::Codex if seat.codex_socket.is_some() => return,
        Harness::Codex => "this Codex seat has no app-server socket",
    };
    let note = format!(
        "{} is mid-turn and {why}: this message may wait for that turn to end.",
        seat.id
    );
    add_warning(receipt, note);
}

/// The audit event for a reply that answered a role request (S152-001).
pub const REPLY_ANSWER_EVENT_KIND: &str = "request.answered_by_reply";

/// How a reply's sender was established, for the audit: the route, and what
/// bound the caller to a seat (`pane (derived)` or [`NATIVE_SESSION_BOUND`])
/// with the evidence it gave. A reply is never unbound (C32 (1)).
pub(crate) type ReplyEvidence = serde_json::Value;

/// What bound a paneless native seat's reply: its registered native session.
pub const NATIVE_SESSION_BOUND: &str = "native session (registered)";

/// Check a reply's sender before anything is sent (S152-001, F88; ruling C32).
/// Only a send whose `in_reply_to` names a role request, open or closed, is
/// checked; any other id keeps today's uncorrelated behaviour. The sender is
/// bound where the daemon already knows it (ruling C33): by the caller's pane,
/// or, for a paneless native-extension seat, by the native session it
/// registered with (F154: a Copilot seat outside tmux replies through its
/// native `pij_send`). A `from` that differs from the bound seat is refused
/// `E-RS-REPLY-SENDER`; context that cannot be resolved is refused as the
/// identity ladder refuses it; and a caller with no context, or only an
/// asserted session id, is refused `E-RS-REPLY-IDENTITY`, normal or FYI. The
/// native session is roster metadata any local client can read, so it binds
/// at registration strength only: the residual C32 accepts and C33 makes
/// permanent (the trust boundary is the user account).
pub(crate) async fn reply_sender(
    state: &AppState,
    route: &'static str,
    from: &SeatId,
    in_reply_to: Option<&str>,
    caller: Option<&CallerContext>,
) -> std::result::Result<Option<ReplyEvidence>, Box<Response>> {
    let Some(id) = in_reply_to else {
        return Ok(None);
    };
    // Unknown whether it is a request, so unknown whether it must bind.
    let store = state.services.governance.store();
    match store.role_request(id).await {
        Ok(Some(_)) => {}
        Ok(None) => match store.closed_role_request(id).await {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err(error) => return Err(Box::new(internal("pij send", error))),
        },
        Err(error) => return Err(Box::new(internal("pij send", error))),
    }
    let sender = |seat: &SeatId, by: &str| {
        Box::new(refused(
            "pij send",
            format!(
                "E-RS-REPLY-SENDER: this reply to request {id} says it is from {from}, but its caller \
                 is {seat} (by {by}); a reply answers a request only as the seat that sends it"
            ),
        ))
    };
    let unbound = |what: &str| {
        Box::new(refused(
            "pij send",
            format!(
                "E-RS-REPLY-IDENTITY: this reply to request {id} carries {what}, so pij cannot \
                 tell which seat sends it, and it never delivers a reply as {from} on a claim. \
                 Send it from {from}'s tmux pane, or from its native pij_send tool. Otherwise \
                 send the message without --in-reply-to (it is \
                 delivered, but answers nothing), and if {from} holds the request, mark it \
                 answered with pij output <kind> --role <role> --subject <address> --answers {id}"
            ),
        ))
    };
    let pane = caller.and_then(|caller| caller.pane.clone());
    let session = caller.and_then(|caller| caller.session_id.clone());
    if pane.is_none() && session.is_none() {
        return Err(unbound(
            "no caller identity context (no TMUX_PANE or PIJ_SESSION_ID)",
        ));
    }
    match identity::resolve_seat(state, "pij send", session.clone(), pane.clone()).await {
        identity::Resolved::Seat(seat, by) if seat.id != *from => {
            Err(sender(&seat.id, by.as_str()))
        }
        identity::Resolved::Seat(seat, identity::ResolvedBy::AssertedId)
            if native_session_binds(&seat, caller) =>
        {
            Ok(Some(serde_json::json!({
                "route": route,
                "bound": NATIVE_SESSION_BOUND,
                "pane": null,
                "session": session,
                "pid": seat.proc.map(|proc| proc.pid),
                "proc_start": seat.proc.map(|proc| proc.proc_start),
            })))
        }
        identity::Resolved::Seat(_, identity::ResolvedBy::AssertedId) => Err(unbound(
            "only an asserted session id (PIJ_SESSION_ID, no pane), which pij checks for existence only",
        )),
        identity::Resolved::Seat(seat, by) => Ok(Some(serde_json::json!({
            "route": route,
            "bound": by.as_str(),
            "pane": pane,
            "session": session,
            "pid": seat.proc.map(|proc| proc.pid),
            "proc_start": seat.proc.map(|proc| proc.proc_start),
        }))),
        // Known evidence that does not resolve (a pane that contradicts the
        // asserted id, an unregistered pane, a failed read) is refused, never
        // downgraded to an unbound reply (ruling C32 (2); S152-001).
        identity::Resolved::Refusal(response) => Err(Box::new(response)),
    }
}

/// A paneless native-extension seat named by the caller, whose registered
/// native session the caller also gives (F154; ruling C33).
fn native_session_binds(seat: &SeatDescriptor, caller: Option<&CallerContext>) -> bool {
    seat.native_extension_delivery
        && seat.pane.is_none()
        && seat.harness_session.as_deref().is_some_and(|registered| {
            caller.and_then(|caller| caller.harness_session.as_deref()) == Some(registered)
        })
}

/// A reply from a role request's holder answers it (plan 214, F68): the
/// stored holder only, once, with its audit event in the same transaction
/// (S152-001; ruling C32 (3)). Returns a receipt note when the send's
/// `in_reply_to` names a role request it did not answer, and why (F176): a
/// reply that silently answers nothing leaves its request's time limit
/// running. An `in_reply_to` naming an ordinary message gets no note.
pub(crate) async fn answered_by(
    state: &AppState,
    from: &SeatId,
    in_reply_to: Option<&str>,
    evidence: Option<ReplyEvidence>,
) -> Option<String> {
    // Evidence exists only when `in_reply_to` names a role request.
    let (Some(id), Some(evidence)) = (in_reply_to, evidence) else {
        return None;
    };
    let Ok(now_ms) = system_time_ms() else {
        return Some(format!(
            "request {} was not marked answered",
            pij_core::render::msg_id(id)
        ));
    };
    let mut payload = serde_json::json!({"request": id, "from": from});
    if let (Some(payload), serde_json::Value::Object(evidence)) =
        (payload.as_object_mut(), evidence)
    {
        payload.extend(evidence);
    }
    let audit = Event {
        seq: None,
        v: 1,
        at: now_ms,
        kind: REPLY_ANSWER_EVENT_KIND.into(),
        seat: Some(from.clone()),
        payload: payload.to_string(),
    };
    if crate::delivery::role_send::answer_by_reply(
        &state.services,
        from,
        Some(id),
        now_ms,
        Some(audit),
    )
    .await
    {
        return None;
    }
    Some(unanswered(state, from, id).await)
}

/// Why a reply to role request `id` answered nothing (F176). One read.
async fn unanswered(state: &AppState, from: &SeatId, id: &str) -> String {
    use pij_core::render;
    let shown = render::msg_id(id);
    let store = state.services.governance.store();
    match store.role_request(id).await {
        Ok(Some(request)) => match request.holder.as_deref() {
            Some(holder) if holder != from.as_str() => format!(
                "request {shown} is held by {}, so only its reply answers it; this one marks it nothing",
                render::seat(holder)
            ),
            None => format!("request {shown} has no holder yet, so this reply marks it nothing"),
            Some(_) if request.answered_at.is_some() => {
                format!("request {shown} was already answered")
            }
            Some(_) => format!(
                "request {shown} is {}, not delivered, so this reply marks it nothing",
                request.state.as_str()
            ),
        },
        Ok(None) => match store.closed_role_request(id).await {
            Ok(Some(_)) => format!("request {shown} is closed, so this reply marks it nothing"),
            _ => format!("request {shown} was not marked answered"),
        },
        Err(_) => format!("request {shown} was not marked answered"),
    }
}

/// Add `note` to a receipt's warning, after any earlier one.
pub(crate) fn add_warning(receipt: &mut Receipt, note: String) {
    receipt.warning = Some(match receipt.warning.take() {
        Some(earlier) => format!("{earlier}; {note}"),
        None => note,
    });
}

/// `@` is the address separator, so NO msg_id carries it, local or forwarded:
/// an id can never be read as, or collide with, a qualified `(origin, id)` a
/// client must hold in one string.
fn at_in_msg_id(msg_id: &str) -> Option<Response> {
    msg_id.contains('@').then(|| {
        refused(
            "pij send",
            "E-RS-ARG: msg_id cannot contain `@`, which separates a seat from its machine",
        )
    })
}

/// One remote send, from either the native or the shim route: durably queued
/// for the federation worker, answered inline with the peer's receipt or
/// refusal when it comes within the federation policy's first-attempt wait.
///
/// The receiver decides coldness and holds FYIs (plan 164 ruling 6); this
/// daemon only refuses a `--force` with no reason, which the receiver would
/// refuse anyway, so the sender hears it without a round trip.
pub(crate) async fn send_remote(
    state: &AppState,
    command: &str,
    request: SendRequest,
    answer: Option<shim::AnswerWait>,
) -> Response {
    let Some(federation) = state.federation.as_ref() else {
        return refused(
            command,
            "remote destinations require a pairing in peers.toml",
        );
    };
    if request.force
        && request
            .reason
            .as_deref()
            .is_none_or(|reason| reason.trim().is_empty())
    {
        return refused(
            command,
            format!(
                "{}: --force needs a non-empty --reason saying why the wake is worth it",
                pij_core::cold_wake::COLD_WAKE_CODE
            ),
        );
    }
    let machine = request.to.machine.clone().unwrap_or_default();
    match federation.send_remote(&request).await {
        Ok(FirstAttempt::Forwarded(receipt) | FirstAttempt::Queued(receipt)) => {
            shim::send_receipt(command, receipt, answer)
        }
        Ok(FirstAttempt::Refused { reason, details }) => {
            let mut refusal = Envelope::<()>::refused(command, ErrorKind::Refused, reason);
            let mut details = match details {
                Some(serde_json::Value::Object(map)) => map,
                _ => serde_json::Map::new(),
            };
            details.insert("machine".to_string(), serde_json::Value::String(machine));
            refusal.details = Some(serde_json::Value::Object(details));
            envelope(StatusCode::BAD_REQUEST, &refusal)
        }
        Err(FederationSendError::Refused(reason)) => refused(command, reason),
        Err(FederationSendError::Runtime(error)) => internal(command, error),
    }
}

/// `pij send --fyi` (plan 158): hold the message for the recipient's next real
/// turn. A remote recipient's FYI is held by ITS daemon: this one forwards it,
/// and a forwarded FYI is held here exactly as a local one.
/// Hold an FYI; once held, a correlated one answers its request as any reply
/// does, and its receipt says when it answered nothing (F176).
async fn hold_fyi(
    state: &AppState,
    request: SendBodyRequest,
    reply: Option<ReplyEvidence>,
) -> Response {
    if request.command.is_some() {
        return refused(
            "pij send",
            "--fyi holds a message; a control cannot be held",
        );
    }
    let request = request.message;
    if request.to.machine.is_some() {
        return send_remote(state, "pij send", request, None).await;
    }
    let msg = Msg {
        from: request.from,
        from_machine: request.from_machine,
        to: request.to.seat,
        body: request.body,
        msg_id: request.msg_id,
        in_reply_to: request.in_reply_to,
        command: None,
    };
    let warning = pij_core::fyi::hold_warning(&msg.body);
    let recipient = msg.to.clone();
    let (from, in_reply_to) = (msg.from.clone(), msg.in_reply_to.clone());
    match state.services.delivery.hold_fyi(msg).await {
        Ok(mut receipt) => {
            fyi::after_hold(state, &recipient, warning, &mut receipt).await;
            if !matches!(receipt.outcome, DeliveryOutcome::Refused { .. })
                && let Some(note) = answered_by(state, &from, in_reply_to.as_deref(), reply).await
            {
                add_warning(&mut receipt, note);
            }
            envelope(StatusCode::OK, &Envelope::ok("pij send", receipt))
        }
        Err(error) => send_failure("pij send", error),
    }
}

/// Both native and shim controls converge here before touching delivery.
pub(crate) struct ControlRequest {
    pub(crate) to: Option<SeatId>,
    pub(crate) asserted_from: Option<SeatId>,
    pub(crate) body: String,
    pub(crate) command: String,
    pub(crate) msg_id: String,
    pub(crate) in_reply_to: Option<String>,
    pub(crate) caller: Option<CallerContext>,
}

pub(crate) async fn send_control(
    state: &AppState,
    name: &str,
    request: ControlRequest,
) -> Response {
    use pij_core::control::{authorize_command, validate_command, validate_target};
    if request
        .to
        .as_ref()
        .is_some_and(|seat| seat.0 == pij_core::BG_ACTOR)
    {
        return refused(name, "pij-bg is a daemon-owned sender, not a recipient");
    }
    if let Err(reason) = validate_command(&request.command, &request.body) {
        return refused(name, reason);
    }
    let target = if let Some(to) = request.to.as_ref() {
        match state.services.registry.get(to).await {
            Ok(Some(target)) => {
                if let Err(reason) = validate_target(&request.command, &target) {
                    return refused(name, reason);
                }
                Some(target)
            }
            Ok(None) => {
                return send_failure(
                    name,
                    PijError::NoRegistryEntry {
                        seat: to.clone(),
                        store: "the daemon registry".to_string(),
                    },
                );
            }
            Err(error) => return internal(name, error),
        }
    } else {
        None
    };
    let Some(caller) = request.caller else {
        return refused(
            name,
            "E-RS-CONTROL-IDENTITY: a control requires an observable caller pane",
        );
    };
    let Some(pane) = caller.pane.filter(|pane| !pane.trim().is_empty()) else {
        return refused(
            name,
            "E-RS-CONTROL-IDENTITY: an asserted seat or process alone cannot authorize a control; supply the caller pane",
        );
    };
    let actor =
        match identity::resolve_seat(state, name, caller.session_id, Some(pane.clone())).await {
            identity::Resolved::Seat(seat, identity::ResolvedBy::Pane) => seat,
            identity::Resolved::Seat(_, _) => {
                return refused(name, "E-RS-CONTROL-IDENTITY: caller was not pane-derived");
            }
            identity::Resolved::Refusal(response) => return response,
        };
    if request
        .asserted_from
        .as_ref()
        .is_some_and(|from| from != &actor.id)
    {
        return refused(
            name,
            "E-RS-CONTROL-IDENTITY: body sender disagrees with the pane-derived caller",
        );
    }
    let pane_process = match state.services.tmux.pane_process(&pane).await {
        Ok(Some(process)) => process,
        Ok(None) => return refused(name, "E-RS-CONTROL-IDENTITY: caller pane no longer exists"),
        Err(error) => return internal(name, error),
    };
    let observed = match pane_harness_identity(state, pane_process.pid, actor.harness).await {
        Ok(observed) => observed,
        Err(error) => return internal(name, error),
    };
    if !actor.proc.is_some_and(|identity| {
        observed
            .as_ref()
            .is_some_and(|observed| observed.subtree.contains(&identity))
    }) {
        return refused(
            name,
            "E-RS-CONTROL-IDENTITY: caller's recorded process is not live in its pane",
        );
    }
    let target = target.as_ref().unwrap_or(&actor);
    if let Err(reason) = validate_target(&request.command, target)
        .and_then(|()| authorize_command(&request.command, &actor.id, target))
    {
        return refused(name, reason);
    }
    let msg = Msg {
        from: actor.id.clone(),
        from_machine: None,
        to: target.id.clone(),
        body: String::new(),
        command: Some(request.command),
        msg_id: request.msg_id,
        in_reply_to: request.in_reply_to,
    };
    // Plan 201: a role holder writes its memory before it is compacted, and
    // so does a seat that released one in this context (F130). A turn already
    // pending refuses first, whatever the seat's holdings say (#245 review).
    if msg.command.as_deref() == Some("compact") {
        let answer = |held: Result<serde_json::Value, Box<Response>>| match held {
            Ok(held) => envelope(StatusCode::OK, &Envelope::ok(name, held)),
            Err(refusal) => *refusal,
        };
        if let Some(held) =
            memory_turn::pending_answer(state, name, target, memory_turn::Action::Compact, None)
        {
            return answer(held);
        }
        if let Some(turn) =
            memory_turn::turn_for(state, &target.id, memory_turn::Action::Compact).await
        {
            return answer(memory_turn::hold(
                state,
                name,
                target.clone(),
                turn,
                memory_turn::Then::Compact(msg),
            ));
        }
    }
    let unarmed = matches!(msg.command.as_deref(), Some("reload" | "new"))
        && state
            .services
            .reported_context
            .control(&target.id, target.proc)
            == Some(false);
    match admit_control(state, msg).await {
        Ok(mut receipt) => {
            // F199: the seat reported it cannot run this yet, so its extension
            // will refuse it; the sender learns that, and the human step, now.
            // A warning, never a refusal: the seat decides, and may be armed by
            // the time it claims the command.
            if unarmed {
                let note = unarmed_control_step(target);
                receipt.warning = Some(match receipt.warning.take() {
                    Some(earlier) => format!("{earlier}\n{note}"),
                    None => note,
                });
            }
            envelope(StatusCode::OK, &Envelope::ok(name, receipt))
        }
        Err(error) => send_failure(name, error),
    }
}

/// F199: an OMP or Pi seat runs `reload` and `new` only from a control context
/// a human arms by running `/pij` in it. What to do about one that has not.
pub(crate) fn unarmed_control_step(seat: &SeatDescriptor) -> String {
    let place = seat.pane.as_deref().map_or_else(
        || "in its session".to_string(),
        |pane| {
            format!(
                "in that seat's pane (tmux pane {})",
                pij_core::directory::shell_word(pane)
            )
        },
    );
    format!(
        "{}'s control context is unarmed: it runs reload and new only after a human runs /pij \
         in it. Run /pij {place}, then resend.",
        pij_core::render::seat(seat.id.as_str())
    )
}

/// Admit one authorized control: the single place a control enters delivery,
/// so a compact held for a memory turn takes the same path when it runs.
pub(crate) async fn admit_control(
    state: &AppState,
    msg: Msg,
) -> Result<pij_core::model::Receipt, PijError> {
    let compact = msg.command.as_deref() == Some("compact");
    let target = msg.to.clone();
    if compact {
        // Plan 222: a holder this compaction leaves idle is woken once. The
        // row is committed BEFORE the compact is admitted (P9), by a write
        // that completes even if this caller is dropped, so no compact is
        // ever admitted untracked. A failed write refuses the compact.
        crate::compaction_wake::record(&state.services, &target, &msg.msg_id, system_time_ms()?)
            .await?;
    }
    let receipt = state.services.delivery.accept_control(msg).await?;
    if compact {
        // Held for the first turn after the compact (plan 202), here so a compact
        // the memory turn held gets it too. Keyed to the compact's recipient and
        // id: a replay holds nothing new, and another seat's compact with the same
        // id still gets its own.
        let id = format!("routes-after-compact:{target}:{}", receipt.msg_id);
        routes::deliver(
            &state.services,
            &target,
            None,
            routes::Trigger::Compact,
            Some(id),
        )
        .await;
    }
    Ok(receipt)
}

/// Map a delivery failure onto the wire, once.
///
/// Shared by `/v1/send` and `/v1/shim/send` so the two paths cannot answer the
/// same failure differently — a second copy of this match is a second thing to
/// keep in agreement, and a caller that changed generation would see a
/// different status for an identical refusal.
pub(crate) fn send_failure(command: &str, error: PijError) -> Response {
    match error {
        PijError::Adapter { adapter, message } if adapter == "daemon/virtual-sender" => {
            refused(command, message)
        }
        error @ PijError::SeatIsGone { .. } => envelope(
            StatusCode::GONE,
            &Envelope::<()>::refused(command, ErrorKind::Refused, error.to_string()),
        ),
        error @ PijError::NoRegistryEntry { .. } => envelope(
            StatusCode::NOT_FOUND,
            &Envelope::<()>::refused(command, ErrorKind::NotFound, error.to_string()),
        ),
        error @ PijError::SelfAddressed { .. } => envelope(
            StatusCode::BAD_REQUEST,
            &Envelope::<()>::refused(command, ErrorKind::Refused, error.to_string()),
        ),
        error => internal(command, error),
    }
}
#[derive(Deserialize)]
struct InboxQuery {
    seat: SeatId,
    #[serde(default)]
    wait: bool,
    #[serde(default)]
    peek: bool,
    native_session: Option<String>,
    pid: Option<u32>,
    proc_start: Option<u64>,
    /// The receiver asks during a turn its own claim started (plan 214, C31):
    /// with the seat's steering off, nothing is claimed and it waits for the
    /// turn to end.
    #[serde(default)]
    during_turn: bool,
}

/// The hold a receiver gets for a claim during a turn when its seat's
/// mid-turn steering is off (plan 214, C31).
pub use crate::delivery::TURN_WAIT_HOLD;
pub use revive::CHEAP_MODEL;

/// Read one inbox message. The default path claims it for explicit client ack;
/// `peek=true` is observation-only and never changes queue state.
async fn inbox(State(state): State<AppState>, Query(query): Query<InboxQuery>) -> Response {
    if query.peek {
        let result = state
            .services
            .delivery
            .peek_inbox(&query.seat)
            .await
            .map(|claims| crate::delivery::NativeInboxPage {
                claims,
                held_reason: None,
            });
        return native_inbox_reply(&state, &query.seat, result).await;
    }
    let identity = crate::delivery::NativeInboxIdentity {
        native_session: query.native_session,
        pid: query.pid,
        proc_start: query.proc_start,
    };
    // C31: the switch is read with the claim, never polled: one primary-key
    // read per claim, reported to the receiver as `details.mid_turn_steer`.
    let steer = match state
        .services
        .governance
        .store()
        .mid_turn_steering(query.seat.as_str())
        .await
    {
        Ok(steer) => steer,
        Err(error) => return internal("pij inbox", error),
    };
    if query.during_turn && !steer {
        let page = Ok(crate::delivery::NativeInboxPage {
            claims: Vec::new(),
            held_reason: Some(TURN_WAIT_HOLD.to_string()),
        });
        return native_inbox_reply_steering(&state, &query.seat, page, Some(steer)).await;
    }
    if !query.during_turn {
        let result = state
            .services
            .delivery
            .claim_native_inbox(&query.seat, query.wait, &identity)
            .await;
        return native_inbox_reply_steering(&state, &query.seat, result, Some(steer)).await;
    }
    // Re-read at the hand-off, so a claim that waits sees `off` set meanwhile.
    let store = state.services.governance.store().clone();
    let seat = query.seat.clone();
    let steering = move || {
        let (store, seat) = (store.clone(), seat.clone());
        Box::pin(async move { store.mid_turn_steering(seat.as_str()).await })
            as std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send>>
    };
    let result = state
        .services
        .delivery
        .claim_native_inbox_during_turn(&query.seat, query.wait, &identity, &steering)
        .await;
    let steer = !matches!(&result, Ok(page) if page.held_reason.as_deref() == Some(TURN_WAIT_HOLD));
    native_inbox_reply_steering(&state, &query.seat, result, Some(steer)).await
}

#[derive(Deserialize)]
struct InboxTypingQuery {
    seat: SeatId,
    native_session: Option<String>,
    pid: Option<u32>,
    proc_start: Option<u64>,
}

/// Observe native typing without claiming, deferring, releasing, or acknowledging work.
async fn inbox_typing(
    State(state): State<AppState>,
    Query(query): Query<InboxTypingQuery>,
) -> Response {
    let identity = crate::delivery::NativeInboxIdentity {
        native_session: query.native_session,
        pid: query.pid,
        proc_start: query.proc_start,
    };
    match state
        .services
        .delivery
        .native_typing_snapshot(&query.seat, &identity, state.typing_grace_ms)
        .await
    {
        Ok(snapshot) => envelope(StatusCode::OK, &Envelope::ok("pij inbox", snapshot)),
        Err(error) => inbox_failure(error),
    }
}

async fn native_inbox_reply(
    state: &AppState,
    seat: &SeatId,
    result: Result<crate::delivery::NativeInboxPage>,
) -> Response {
    native_inbox_reply_steering(state, seat, result, None).await
}

/// [`native_inbox_reply`], carrying the seat's mid-turn steering (plan 214).
async fn native_inbox_reply_steering(
    state: &AppState,
    seat: &SeatId,
    result: Result<crate::delivery::NativeInboxPage>,
    steer: Option<bool>,
) -> Response {
    let reason = match state.services.delivery.native_receiver_reason(seat).await {
        Ok(reason) => reason,
        Err(error) => return internal("pij inbox", error),
    };
    match result {
        Ok(page) => {
            let mut response = native_inbox_envelope(page, reason);
            if let Some(steer) = steer {
                response
                    .details
                    .get_or_insert_with(|| serde_json::json!({}))["mid_turn_steer"] =
                    serde_json::json!(steer);
            }
            envelope(StatusCode::OK, &response)
        }
        Err(error) => inbox_failure_with_reason(error, reason),
    }
}

fn receiver_diagnostic<T>(answer: &mut Envelope<T>, reason: Option<&str>) {
    if let Some(reason) = reason {
        answer.details.get_or_insert_with(|| serde_json::json!({}))["native_receiver_reason"] =
            serde_json::json!(reason);
        match &mut answer.meta {
            Some(meta) if !meta.contains(reason) => {
                meta.push_str("; ");
                meta.push_str(reason);
            }
            None => answer.meta = Some(reason.to_string()),
            Some(_) => {}
        }
    }
}

#[cfg(test)]
fn native_inbox_response(page: crate::delivery::NativeInboxPage, reason: Option<&str>) -> Response {
    envelope(StatusCode::OK, &native_inbox_envelope(page, reason))
}

fn native_inbox_envelope(
    page: crate::delivery::NativeInboxPage,
    reason: Option<&str>,
) -> Envelope<Vec<crate::delivery::InboxClaim>> {
    let mut answer = Envelope::ok("pij inbox", page.claims);
    answer.meta = page
        .held_reason
        .map(|reason| format!("native-consumer-held:{reason}"));
    receiver_diagnostic(&mut answer, reason);
    answer
}

fn inbox_failure(error: PijError) -> Response {
    inbox_failure_with_reason(error, None)
}

fn inbox_failure_with_reason(error: PijError, reason: Option<&str>) -> Response {
    match &error {
        PijError::NativeReceiverLive { expires_in_ms, .. } => {
            let mut answer: Envelope<serde_json::Value> =
                Envelope::refused("pij inbox", ErrorKind::Refused, error.to_string());
            answer.details = Some(serde_json::json!({
                "code": "native-receiver-lease-live",
                "retryable": true,
                "expires_in_ms": expires_in_ms,
            }));
            receiver_diagnostic(&mut answer, reason);
            envelope(StatusCode::CONFLICT, &answer)
        }
        PijError::GovernanceRefused { code, record } if code == "E-RS-INBOX-AUTHORITY-SPLIT" => {
            let mut answer: Envelope<serde_json::Value> =
                Envelope::refused("pij inbox", ErrorKind::Refused, error.to_string());
            answer.details = Some(serde_json::json!({
                "code":code, "authority":serde_json::from_str::<serde_json::Value>(record).ok(),
            }));
            envelope(StatusCode::CONFLICT, &answer)
        }
        PijError::Adapter { adapter, .. } if adapter == "daemon/native-inbox" => {
            refused("pij inbox", error)
        }
        _ => internal("pij inbox", error),
    }
}

/// True while this exact message's latest hold has no newer release or terminal outcome.
async fn is_held(state: &AppState, seat: &SeatId, msg_id: &str) -> Result<bool> {
    let Some(held) = state
        .services
        .event_bus
        .latest_matching_message(seat, "delivery.held", msg_id)
        .await?
    else {
        return Ok(false);
    };
    let released = state
        .services
        .event_bus
        .latest_matching_message(seat, "delivery.released", msg_id)
        .await?;
    if released.is_some_and(|released| released.seq >= held.seq) {
        return Ok(false);
    }
    let Some(outcome) = state
        .services
        .event_bus
        .latest_matching_message(seat, "delivery.outcome", msg_id)
        .await?
    else {
        return Ok(true);
    };
    if outcome.seq <= held.seq {
        return Ok(true);
    }
    if terminal_outcome_message(&outcome.payload)?.as_deref() == Some(msg_id) {
        return Ok(false);
    }
    // A later pending outcome cannot undo an earlier terminal outcome. Only
    // this ambiguous case needs replay, bounded to facts after the latest hold.
    for event in state
        .services
        .spine
        .tail(Some(seat), held.seq.unwrap_or(Seq(0)))
        .await?
    {
        if event.kind == "delivery.outcome"
            && terminal_outcome_message(&event.payload)?.as_deref() == Some(msg_id)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn terminal_outcome_message(payload: &str) -> Result<Option<String>> {
    #[derive(Deserialize)]
    struct OutcomeEvent {
        msg_id: String,
        outcome: DeliveryOutcome,
    }

    let event: OutcomeEvent = serde_json::from_str(payload).map_err(|error| PijError::Adapter {
        adapter: "daemon/http".to_string(),
        message: format!("decode delivery outcome event: {error}"),
    })?;
    Ok(match event.outcome {
        DeliveryOutcome::Delivered { .. } | DeliveryOutcome::Refused { .. } => Some(event.msg_id),
        DeliveryOutcome::Queued { .. } | DeliveryOutcome::Held { .. } => None,
    })
}

async fn publish_typing_event<T: Serialize>(
    state: &AppState,
    kind: &str,
    seat: &SeatId,
    payload: &T,
) -> Result<()> {
    let payload = serde_json::to_string(payload).map_err(|error| PijError::Adapter {
        adapter: "daemon/http".to_string(),
        message: format!("encode typing event: {error}"),
    })?;
    state
        .services
        .event_bus
        .publish(Event {
            seq: None,
            v: wire::EVENT_VERSION,
            at: system_time_ms()?,
            kind: kind.to_string(),
            seat: Some(seat.clone()),
            payload,
        })
        .await?;
    Ok(())
}

#[derive(Deserialize)]
struct HoldRequest {
    job_id: pij_core::model::JobId,
    #[serde(flatten)]
    event: HeldEvent,
}

#[derive(Deserialize)]
struct ReleaseRequest {
    job_id: pij_core::model::JobId,
    #[serde(flatten)]
    event: ReleasedEvent,
}

/// Return a recently claimed inbox row to the durable queue, without acknowledging.
///
/// Held means PENDING/unclaimed (prime ruling 2026-09-05), not a long-lived claim.
/// The next eligible read may re-offer it; the extension must re-hold an existing
/// msg_id idempotently while typing continues. The note never owns the body.
async fn hold_inbox(State(state): State<AppState>, Json(request): Json<HoldRequest>) -> Response {
    if request.event.reason != "human-typing" {
        return refused("pij hold", "hold reason must be human-typing");
    }
    let _transition = state.typing_lock.lock().await;
    let (recipient, msg_id) = match state
        .services
        .queue
        .defer(request.job_id, Duration::from_millis(state.typing_grace_ms))
        .await
    {
        Ok(pij_core::ports::DeferOutcome::Deferred { recipient, msg_id }) => (recipient, msg_id),
        Ok(pij_core::ports::DeferOutcome::NotLive { reason }) => {
            return envelope(
                StatusCode::OK,
                &Envelope::ok(
                    "pij hold",
                    serde_json::json!({
                        "msg_id": request.event.msg_id, "held": false, "noop": true, "reason": reason,
                    }),
                ),
            );
        }
        Err(error) => return internal("pij hold", error),
    };
    // Bearer identity is machine-grade: the queue, not the request, attributes the event.
    let event = HeldEvent {
        seat: recipient,
        msg_id,
        ..request.event
    };
    let held = match is_held(&state, &event.seat, &event.msg_id).await {
        Ok(held) => held,
        Err(error) => return internal("pij hold", error),
    };
    if !held
        && let Err(error) = publish_typing_event(&state, "delivery.held", &event.seat, &event).await
    {
        return internal("pij hold", error);
    }
    envelope(
        StatusCode::OK,
        &Envelope::ok(
            "pij hold",
            serde_json::json!({
                "msg_id": event.msg_id, "held": true,
            }),
        ),
    )
}

/// Record the extension's release declaration independently of queue mutation.
/// Only the normal inbox ack attests ReaderRead; a release clears readback even
/// when a restarted extension already claimed or acknowledged the durable row.
async fn release_inbox(
    State(state): State<AppState>,
    Json(request): Json<ReleaseRequest>,
) -> Response {
    let _transition = state.typing_lock.lock().await;
    let outcome = state.services.queue.release_deferred(request.job_id).await;
    // ATTRIBUTION COMES FROM THE QUEUE, NOT THE CALLER — the same rule `hold`
    // states at its own publish site, and the reason is the same: bearer identity
    // is machine-grade, so a request may name a seat or msg_id it does not own.
    // Both readers of this event key on (seat, msg_id) — `is_held` and
    // `active_holds` — so a mismatched key leaves a phantom hold in
    // `state --json` forever and a seat long-polling through its own release.
    // Reviewer f2 (2026-09-05): release published `request.event` verbatim and
    // discarded the recipient the queue had just returned.
    let event = match &outcome {
        Ok(pij_core::ports::ReleaseOutcome::Released { recipient, msg_id }) => ReleasedEvent {
            seat: recipient.clone(),
            msg_id: msg_id.clone(),
            ..request.event.clone()
        },
        // No live row means no authority to correct with; the declaration is
        // still published, carrying what the caller asserted and nothing more.
        _ => request.event.clone(),
    };
    // Publish after the queue attempt so an awakened inbox sees the new eligibility.
    // This event is the extension's declaration, including on named queue no-ops.
    if let Err(error) = publish_typing_event(&state, "delivery.released", &event.seat, &event).await
    {
        return internal("pij release", error);
    }
    let data = match outcome {
        Ok(pij_core::ports::ReleaseOutcome::Released { msg_id, .. }) => serde_json::json!({
            "msg_id": msg_id, "released": true,
        }),
        Ok(pij_core::ports::ReleaseOutcome::NotDeferred) => serde_json::json!({
            "msg_id": request.event.msg_id, "released": false, "noop": true, "reason": "not-deferred",
        }),
        Ok(pij_core::ports::ReleaseOutcome::NotLive { reason }) => serde_json::json!({
            "msg_id": request.event.msg_id, "released": false, "noop": true, "reason": reason,
        }),
        Err(error) => return internal("pij release", error),
    };
    envelope(StatusCode::OK, &Envelope::ok("pij release", data))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InboxReleaseRequest {
    seat: SeatId,
    job_id: pij_core::model::JobId,
    evidence: String,
    #[serde(default)]
    caller: CallerContext,
}

async fn operator_release_inbox(
    State(state): State<AppState>,
    request: std::result::Result<
        Json<InboxReleaseRequest>,
        axum::extract::rejection::JsonRejection,
    >,
) -> Response {
    const COMMAND: &str = "pij inbox release";
    let Json(request) = match request {
        Ok(request) => request,
        Err(error) => return refused(COMMAND, error.to_string()),
    };
    if request.evidence.trim().is_empty() {
        return refused(COMMAND, "release requires nonempty evidence");
    }
    let actor = match identity::resolve_seat(
        &state,
        COMMAND,
        request.caller.session_id,
        request.caller.pane,
    )
    .await
    {
        identity::Resolved::Seat(actor, _) => actor,
        identity::Resolved::Refusal(response) => return response,
    };
    let target = match state.services.registry.get(&request.seat).await {
        Ok(Some(target)) if target.tombstoned_at.is_none() => target,
        Ok(_) => return refused(COMMAND, "release requires a current recipient"),
        Err(error) => return internal(COMMAND, error),
    };
    if let Err(error) = state
        .services
        .delivery
        .release_inbox_head(
            &target.id,
            request.job_id,
            &format!("{}: {}", actor.id, request.evidence),
            actor.id.clone(),
            state.services.roles.clone(),
        )
        .await
    {
        let mut answer: Envelope<serde_json::Value> =
            Envelope::refused(COMMAND, ErrorKind::Refused, error.to_string());
        let code = match &error {
            PijError::GovernanceRefused { code, .. }
                if matches!(
                    code.as_str(),
                    "E-RS-INBOX-AUTHORITY-SPLIT" | "E-RS-OWNERSHIP"
                ) =>
            {
                code.as_str()
            }
            _ => "E-RS-INBOX-NOT-RUNNING-HEAD",
        };
        answer.details = Some(serde_json::json!({"code":code}));
        return envelope(
            if code == "E-RS-OWNERSHIP" {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::CONFLICT
            },
            &answer,
        );
    }
    envelope(
        StatusCode::OK,
        &Envelope::ok(
            COMMAND,
            serde_json::json!({
                "job_id":request.job_id, "seat":target.id,
                "state":"failed", "outcome":"undelivered:operator-released",
            }),
        ),
    )
}

#[derive(serde::Serialize)]
struct InboxAckAudit<'a> {
    job_id: pij_core::model::JobId,
    authenticated_machine: &'a str,
    evidence_grade: &'static str,
    outcome: pij_core::model::DeliveryOrigin,
}

/// Holding a body claim is not an acknowledgement or a delivery event.
async fn heartbeat_inbox(
    State(state): State<AppState>,
    Json(request): Json<InboxHeartbeatRequest>,
) -> Response {
    let identity = crate::delivery::NativeInboxIdentity {
        native_session: request.native_session,
        pid: request.pid,
        proc_start: request.proc_start,
    };
    let precedence = request.native_precedence;
    let Some(job_id) = request.job_id else {
        let (Some(observed_at), Some(observed_seq)) = (request.observed_at, request.observed_seq)
        else {
            return refused(
                "pij inbox",
                "native receiver heartbeat requires observed_at and observed_seq",
            );
        };
        return match state
            .services
            .delivery
            .heartbeat_native_receiver(
                &request.seat,
                &identity,
                observed_at,
                observed_seq,
                precedence,
            )
            .await
        {
            Ok(heartbeat) => envelope(StatusCode::OK, &Envelope::ok("pij inbox", heartbeat)),
            Err(error) => inbox_failure(error),
        };
    };
    if identity.native_session.is_some()
        || identity.pid.is_some()
        || identity.proc_start.is_some()
        || request.observed_at.is_some()
        || request.observed_seq.is_some()
        || precedence.is_some()
    {
        return refused("pij inbox", "native receiver heartbeat must omit job_id");
    }
    match state
        .services
        .delivery
        .heartbeat_inbox(&request.seat, job_id)
        .await
    {
        Ok(job_state) => envelope(
            StatusCode::OK,
            &Envelope::ok(
                "pij inbox",
                serde_json::json!({"job_id": job_id, "state": job_state}),
            ),
        ),
        Err(error) => inbox_failure(error),
    }
}

/// Record `ReaderRead` only after the queue authority commits the named job.
///
/// Bearer auth attests to a machine, not `request.seat`; attribution therefore
/// comes from the acknowledged job's serial key. The event carries the committed
/// outcome and is never minted for an invalid job or failed ledger write.
async fn ack_inbox(
    State(state): State<AppState>,
    Extension(authenticated): Extension<auth::AuthenticatedMachine>,
    Json(request): Json<InboxAckRequest>,
) -> Response {
    if let Some(outcome) = request.delivery_outcome.as_deref() {
        if outcome != "undelivered:harness-swallowed" || request.control_outcome.is_some() {
            return refused(
                "pij inbox",
                "delivery_outcome must be undelivered:harness-swallowed for a body claim",
            );
        }
        return match state
            .services
            .delivery
            .fail_inbox(&request.seat, request.job_id)
            .await
        {
            Ok(()) => envelope(StatusCode::OK, &Envelope::ok("pij inbox", request.job_id)),
            Err(error) => inbox_failure(error),
        };
    }
    let acknowledged = match state
        .services
        .delivery
        .acknowledge_inbox(
            &request.seat,
            request.job_id,
            &request.native,
            request.control_outcome.as_ref(),
        )
        .await
    {
        Ok(acknowledged) => acknowledged,
        Err(error) => return inbox_failure(error),
    };
    let payload = match serde_json::to_string(&InboxAckAudit {
        job_id: request.job_id,
        authenticated_machine: authenticated.label(),
        evidence_grade: "machine",
        outcome: acknowledged.origin,
    }) {
        Ok(payload) => payload,
        Err(error) => return internal("pij inbox", error),
    };
    let at = match system_time_ms() {
        Ok(at) => at,
        Err(error) => return internal("pij inbox", error),
    };
    if let Err(error) = state
        .services
        .event_bus
        .publish(pij_core::model::Event {
            seq: None,
            v: wire::EVENT_VERSION,
            at,
            kind: INBOX_ACK_EVENT_KIND.to_string(),
            seat: Some(acknowledged.recipient),
            payload,
        })
        .await
    {
        return internal("pij inbox", error);
    }

    envelope(StatusCode::OK, &Envelope::ok("pij inbox", request.job_id))
}

/// `pij state <id>` — read one seat's card back from the store it lives in.
///
/// The readback half of ac-1142: `report now` writes a card where the seat
/// lives, and this reads it back from the same place. Its answer is a
/// projection of the registry row plus one liveness observation; it writes
/// nothing and enqueues nothing.
///
/// # Every refusal carries an envelope
///
/// A bare 404 is not available to this route. Wave 1's shim classifies
/// `404/405 with an undecodable body` as ROUTE-ABSENCE and falls back to legacy
/// (`.pi/extensions/pij/core/generation-routing.ts:353-363`), so a bare 404 here
/// would not read as "no such seat" — it would read as "rs does not implement
/// `state`", and the caller would be silently served from the OTHER store. That
/// is the split-brain this plan exists to prevent, arriving through the error
/// path. Both refusals below are `Envelope::refused`, and
/// `state_refusal_is_not_classifiable_as_route_absence` pins it.
async fn seat_state(State(state): State<AppState>, Json(request): Json<StateRequest>) -> Response {
    let Some(id) = request.seat() else {
        return envelope(
            StatusCode::BAD_REQUEST,
            &Envelope::<StateCard>::refused(
                "pij state",
                ErrorKind::Refused,
                "state names no seat: send `{\"id\":\"<seat>\"}` or an argv carrying one",
            ),
        );
    };
    let seat = match state
        .services
        .status
        .read(
            state.services.registry.as_ref(),
            pij_store::status::StatusRows::One(&id),
        )
        .await
        .map(|rows| {
            rows.into_iter()
                .next()
                .map(pij_store::status::SeatStatus::into_projection)
        }) {
        Ok(Some(seat)) => seat,
        Ok(None) => {
            return envelope(
                StatusCode::NOT_FOUND,
                &Envelope::<StateCard>::refused(
                    "pij state",
                    ErrorKind::NotFound,
                    format!("no seat `{id}` in this store"),
                ),
            );
        }
        Err(error) => return internal("pij state", error),
    };
    let seat = match state.services.roles.project_seat(seat).await {
        Ok(seat) => seat,
        Err(error) => return internal("pij state", error),
    };
    let mut projection = match seat_card(&state, seat, None).await {
        Ok(projection) => projection,
        Err(error) => return internal("pij state", error),
    };
    // One seat only (plan 196, performance review of #131): `/v1/cards` is read
    // often, by status lines and the PA, and never pays for the deliveries.
    match state
        .services
        .governance
        .store()
        .deliveries_for_pm(
            projection.card.id.as_str(),
            pij_store::claims::CARD_DELIVERIES,
        )
        .await
    {
        Ok(deliveries) => projection.card.deliveries = deliveries,
        Err(error) => return internal("pij state", error),
    }
    envelope(StatusCode::OK, &Envelope::ok("pij state", projection))
}

/// `GET /v1/cards` — every local, untombstoned seat's `pij state` card in one
/// call (plan 188).
///
/// The same seats `/v1/seats` lists by default, each projected by
/// [`seat_card`], the function `/v1/state` uses, so the two cannot drift. One
/// roster read and one role read serve every seat; each card's own reads are
/// indexed lookups bounded by that seat's rows, and the cards are built a few
/// at a time. Two things differ from `/v1/state`, so that one seat cannot cost
/// every seat's card: each session-status read is bounded at
/// [`LIST_STATUS_WAIT`], and a seat whose card fails is named in `unavailable`
/// rather than failing the call (review of #105, S1 and S2).
async fn seat_cards(State(state): State<AppState>) -> Response {
    let listed = state
        .services
        .status
        .read(
            state.services.registry.as_ref(),
            pij_store::status::StatusRows::Live,
        )
        .await;
    let mut seats = match listed {
        Ok(rows) => rows
            .into_iter()
            .map(pij_store::status::SeatStatus::into_projection)
            .collect::<Vec<_>>(),
        Err(error) => return internal("pij cards", error),
    };
    if let Err(error) = state.services.roles.join_roles(&mut seats).await {
        return internal("pij cards", error);
    }
    let permits = Arc::new(tokio::sync::Semaphore::new(CARD_READS_IN_FLIGHT));
    let mut reads = tokio::task::JoinSet::new();
    let mut tasks = BTreeMap::new();
    for (index, seat) in seats.into_iter().enumerate() {
        let (state, permits, id) = (state.clone(), Arc::clone(&permits), seat.id.clone());
        let task = reads.spawn(async move {
            let _permit = permits.acquire_owned().await;
            seat_card(&state, seat, Some(LIST_STATUS_WAIT)).await
        });
        tasks.insert(task.id(), (index, id));
    }
    // Indexed by roster position, so the answer keeps seat-id order whatever
    // order the cards finish in. A seat whose card cannot be read is named in
    // `unavailable` with its error: one bad row never costs every seat's card.
    let mut slots: BTreeMap<usize, std::result::Result<StateProjection, UnavailableCard>> =
        BTreeMap::new();
    while let Some(read) = reads.join_next_with_id().await {
        let (task, outcome) = match read {
            Ok((task, card)) => (task, card.map_err(|error| error.to_string())),
            Err(error) => (error.id(), Err(format!("card read failed: {error}"))),
        };
        let Some((index, id)) = tasks.remove(&task) else {
            continue;
        };
        slots.insert(
            index,
            outcome.map_err(|error| UnavailableCard { id, error }),
        );
    }
    let mut projection = CardsProjection {
        cards: Vec::new(),
        unavailable: Vec::new(),
    };
    for slot in slots.into_values() {
        match slot {
            Ok(card) => projection.cards.push(card),
            Err(unavailable) => projection.unavailable.push(unavailable),
        }
    }
    envelope(StatusCode::OK, &Envelope::ok("pij cards", projection))
}

/// Cards `/v1/cards` builds at once. The store pool has four connections; a
/// few cards in flight keep them busy without queueing every seat on them.
/// This bounds the WAITS: a session fold that overruns [`LIST_STATUS_WAIT`]
/// finishes detached after its card frees the slot, so folds are not bounded.
const CARD_READS_IN_FLIGHT: usize = 4;

#[derive(Serialize)]
struct CardsProjection {
    cards: Vec<StateProjection>,
    /// Seats whose card could not be read, each with why. Always present: an
    /// empty list and a missing key are different answers.
    unavailable: Vec<UnavailableCard>,
}

/// One seat `/v1/cards` could not read, shaped like a roster's unavailable peer.
#[derive(Serialize)]
struct UnavailableCard {
    id: SeatId,
    error: String,
}

/// One seat's `pij state` card, from its role-projected roster row.
///
/// Shared by `/v1/state` and `/v1/cards`. Every store read here is bounded by
/// the seat's own rows (plan 188): the card and the state note are each one
/// newest-of-a-kind lookup on `(seat, kind)`, and the held deliveries read only
/// the seat's delivery events. None of them reads the spine end to end. The PR
/// deliveries naming the seat as PM (plan 196) are read by `/v1/state` alone.
///
/// `session_wait` bounds the seat's session-status read: `None` waits as
/// `/v1/state` always has; the bulk read passes [`LIST_STATUS_WAIT`] so one
/// slow transcript cannot hold every seat's card.
async fn seat_card(
    state: &AppState,
    seat: SeatDescriptor,
    session_wait: Option<Duration>,
) -> Result<StateProjection> {
    let id = seat.id.clone();
    // Liveness is OBSERVED, never inferred from the row. `pij_core::liveness`
    // owns the three-way verdict (active / dead / recycled); re-deriving it here
    // from `proc_start` would be a second implementation of the one rule that
    // stops a recycled pid reading as a live seat.
    let liveness = match seat.proc {
        Some(proc) => match pij_core::liveness::alive(proc, state.services.liveness.as_ref()).await
        {
            Ok(verdict) => Some(verdict),
            Err(error) => return Err(error),
        },
        None => None,
    };

    // The card, read through the SAME service the write path uses
    // (`report` above builds it identically). Consuming `ReportService` rather
    // than re-deriving a projection is what keeps the read and the write
    // agreeing about staleness, the card limit, and which spine event is
    // "latest" — a second implementation here would drift from the first
    // silently, and the drift would only ever show up as an operator reading a
    // card that the writer thinks says something else.
    let clock = system_time_ms()?;
    let reports = pij_core::report::ReportService::new(
        state.services.registry.as_ref(),
        state.services.spine.as_ref(),
        move || clock,
        pij_core::report::ReportConfig::default(),
    );
    let card = reports.card(&id).await?;
    // The NOTE lives on the state history record, not the descriptor: the
    // descriptor carries the declared state, the record carries why. Reading
    // only the descriptor would report a blocked seat with no reason, which is
    // the half of the answer nobody needs.
    let state_record = reports.latest_state(&id).await?;
    let read = session_status_block(state.services.session_status.as_ref(), &seat, clock);
    let session_status = match session_wait {
        None => read.await,
        // The source detaches a read that runs over and keeps its cursor, so
        // the next call finds it warm; this card names the timeout.
        Some(wait) => tokio::time::timeout(wait, read).await.unwrap_or_else(|_| {
            pij_core::session_status::SessionStatusBlock::Failed {
                error: format!("no answer within {} ms", wait.as_millis()),
            }
        }),
    };
    let size =
        pij_core::cold_wake::seat_size(seat.state, &session_status, clock, seat.model.as_deref());
    let size_lines = pij_core::cold_wake::size_lines(&session_status, &size);
    // F195: the receiver lease, read in memory before the seat moves into the card.
    let lapse = state
        .services
        .delivery
        .lapsed_native_receivers(std::slice::from_ref(&seat))
        .await
        .pop()
        .map(|(_, renewed)| renewed);
    // F199: whether this incarnation reported it can run reload/new.
    let control = state.services.reported_context.control(&id, seat.proc);
    let control_line = (control == Some(false)).then(|| unarmed_control_step(&seat));
    let mut projection = state_card(seat, liveness, &state.machine_alias, card, state_record);
    projection.card.control_context =
        control.map(|armed| if armed { "armed" } else { "unarmed" }.to_string());
    projection.card.control_context_line = control_line;
    projection.card.session_status = Some(session_status);
    projection.card.size = size;
    projection.card.size_lines = size_lines;
    projection.card.held = active_holds(state, &id).await?;
    projection.card.delivery_deferrals = state.services.queue.delivery_deferrals(&id).await?;
    projection.card.pending_fyis = state.services.delivery.pending_fyi_count(&id).await?;
    projection.card.dialog = state
        .services
        .watchdogs()
        .standing_modal_stalls(Some(&id))
        .await?
        .first()
        .map(pij_core::modal_stall::ModalStall::view);
    projection.card.native_receiver_reason = state
        .services
        .delivery
        .native_receiver_reason(&id)
        .await?
        .map(str::to_string);
    if projection.card.native_receiver_reason.is_some() {
        projection.card.native_receiver_line =
            Some(receiver_lapse_line(&projection.card.liveness, lapse));
    }
    Ok(projection)
}

/// F195: `pij state`'s line for a native Copilot seat whose receiver lease has
/// lapsed. Its process can still be `liveness` (outbound sends keep working),
/// so the card says both, and since when. `lapse` is the in-memory read:
/// `Some(Some(ago))` since this incarnation last renewed, `Some(None)` not
/// since the daemon started, `None` when that read raced a lapse (no "since").
fn receiver_lapse_line(liveness: &str, lapse: Option<Option<Duration>>) -> String {
    let since = match lapse {
        Some(Some(ago)) => format!(", last renewed {} ago", receiver_age(ago)),
        Some(None) => ", not renewed by this process since the daemon started".to_string(),
        None => String::new(),
    };
    format!(
        "native receiver: lapsed{since}. The process is {liveness}, but sends to this seat are \
         held (F260) until its extension registers again."
    )
}

/// F195: `pij list`'s STATE suffix for the same lapse.
fn receiver_lapse_label(renewed: Option<Duration>) -> String {
    renewed.map_or_else(
        || "receiver lapsed".to_string(),
        |ago| format!("receiver lapsed {}", receiver_age(ago)),
    )
}

fn receiver_age(ago: Duration) -> String {
    pij_core::cold_wake::human_duration(u64::try_from(ago.as_millis()).unwrap_or(u64::MAX))
}

/// Read one seat's session facts into the `sessionStatus` block.
///
/// A source failure fills the block and never fails the card, because the rest
/// of `pij state` stays true without it. A TTL the seat's records do not carry
/// is filled from the rungs below them (F214, `fill_cache_ttl`): the seat's
/// cache-proxy route, then the versioned table. Both are in-memory reads of the
/// descriptor, so the block costs no more than the source's read.
pub(crate) async fn session_status_block(
    source: &dyn pij_core::ports::SessionStatusPort,
    seat: &SeatDescriptor,
    now_ms: u64,
) -> pij_core::session_status::SessionStatusBlock {
    use pij_core::session_status::{
        SessionStatusBlock, SessionStatusReply, SessionTarget, TtlSeat, fill_cache_ttl,
    };
    let Some(session) = seat.harness_session.clone() else {
        return SessionStatusBlock::Unbound;
    };
    let target = SessionTarget {
        seat: seat.id.clone(),
        harness: seat.harness,
        session,
    };
    let started = std::time::Instant::now();
    let reply = source.status(&target).await;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match reply {
        Ok(SessionStatusReply::Status(mut status)) => {
            fill_cache_ttl(
                &mut status,
                &TtlSeat {
                    harness: seat.harness,
                    proxied: seat.cache_proxy.as_ref().is_some_and(|proxy| {
                        proxy.state == pij_core::model::CacheProxyRoute::Proxied
                    }),
                    model: seat.model.as_deref(),
                    provider: seat.provider.as_deref(),
                },
            );
            SessionStatusBlock::Known {
                cache_state: pij_core::session_status::cache_state(&status, now_ms),
                status: Box::new(status),
                elapsed_ms,
            }
        }
        Ok(SessionStatusReply::Unsupported) => SessionStatusBlock::Unsupported {
            harness: seat.harness,
        },
        Ok(SessionStatusReply::NotFound { detail }) => SessionStatusBlock::NotFound { detail },
        Err(error) => SessionStatusBlock::Failed {
            error: error.to_string(),
        },
    }
}

/// The spine kinds that decide whether a delivery is held right now.
const HOLD_EVENT_KINDS: [&str; 3] = ["delivery.held", "delivery.released", "delivery.outcome"];

/// The seat's held deliveries now. Its projection is kept per seat and moved
/// on by only the delivery events added since the last read, so a card's cost
/// follows what is new, never the seat's whole delivery history (F209: every
/// `/v1/cards` request replayed 42,915 rows across 120 seats). A read that
/// fails to decode keeps the projection where it was, so the next read
/// retries the same rows.
async fn active_holds(state: &AppState, seat: &SeatId) -> Result<Vec<HeldEvent>> {
    #[derive(Deserialize)]
    struct ProjectedHold {
        #[serde(flatten)]
        held: HeldEvent,
        job_id: Option<pij_core::model::JobId>,
    }
    let slot = Arc::clone(
        state
            .held
            .lock()
            .expect("held projections")
            .entry(seat.clone())
            .or_default(),
    );
    let mut kept = slot.lock().await;
    // Only this seat's delivery events, on the `(seat, kind, seq)` index, past
    // the last one applied (plan 188 for the seat and kind seek).
    let events = state
        .services
        .spine
        .all_matching_after(seat, &HOLD_EVENT_KINDS, kept.after)
        .await?;
    if !events.is_empty() {
        let mut next = kept.clone();
        for event in events {
            match event.kind.as_str() {
                "delivery.held" => {
                    // Job diagnostics are projected from live rows, not sampled history.
                    // A terminal job must disappear even if it has no release event.
                    let projection: ProjectedHold =
                        serde_json::from_str(&event.payload).map_err(|error| {
                            PijError::Adapter {
                                adapter: "daemon/http".to_string(),
                                message: format!("decode held event: {error}"),
                            }
                        })?;
                    if projection.job_id.is_none() {
                        next.holds
                            .insert(projection.held.msg_id.clone(), projection.held);
                    }
                }
                "delivery.released" => {
                    let released: ReleasedEvent =
                        serde_json::from_str(&event.payload).map_err(|error| {
                            PijError::Adapter {
                                adapter: "daemon/http".to_string(),
                                message: format!("decode released event: {error}"),
                            }
                        })?;
                    next.holds.remove(&released.msg_id);
                }
                "delivery.outcome" => {
                    if let Some(msg_id) = terminal_outcome_message(&event.payload)? {
                        next.holds.remove(&msg_id);
                    }
                }
                _ => {}
            }
            next.after = event.seq.map_or(next.after, |seq| seq.max(next.after));
        }
        *kept = next;
    }
    Ok(kept.holds.values().cloned().collect())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct StateProjection {
    #[serde(flatten)]
    card: StateCard,
    session: Option<String>,
    generation: &'static str,
}

/// Project a registry row into the `state` card. Pure: no IO, no clock.
fn state_card(
    seat: SeatDescriptor,
    liveness: Option<pij_core::model::Liveness>,
    machine_alias: &str,
    card: Option<pij_core::report::CardStatus>,
    state_record: Option<pij_core::report::StateStatus>,
) -> StateProjection {
    use pij_core::model::Liveness;
    let badge = seat.badge.unwrap_or_else(|| {
        pij_core::status::badge_of(Some(seat.state), seat.semantic_state.as_slice()).to_string()
    });
    let (state_note, assignment_id, refs, state_note_at, state_note_seq) = state_record
        .map(|state| {
            // The note's time and cursor are the record's, and only when there
            // IS a note: a declaration without one (`done`, a clear) leaves
            // all three null together, as an absent card leaves `statusAt`.
            let (at, seq) = match state.record.note {
                Some(_) => (Some(state.at), Some(state.seq.0)),
                None => (None, None),
            };
            (
                state.record.note,
                state.record.assignment_id,
                state.record.refs,
                at,
                seq,
            )
        })
        .unwrap_or_default();
    StateProjection {
        session: seat.harness_session,
        generation: "rs",
        card: StateCard {
            id: seat.id,
            state: seat.state.as_str().to_string(),
            badge,
            last_event_at: seat.last_event_at,
            // A seat that was never bound to a process has no process to observe, so
            // it gets its own word rather than borrowing `dead` — "never had one" and
            // "had one and it is gone" are different facts about a seat.
            liveness: match liveness {
                Some(Liveness::Active) => "active",
                Some(Liveness::Dead { .. }) => "dead",
                Some(Liveness::Recycled { .. }) => "recycled",
                None => "unbound",
            }
            .to_string(),
            native_receiver_reason: None,
            native_receiver_line: None,
            pid: seat.proc.map(|proc| proc.pid),
            proc_start: seat.proc.map(|proc| proc.proc_start),
            cwd: seat.folder,
            harness: seat.harness,
            alt: seat.alt,
            extension_build: seat.extension_build,
            extension_path: seat.extension_path,
            role: seat.role,
            parent: seat.parent,
            bound_model: seat.model,
            effort: seat.effort,
            pane: seat.pane,
            provider: seat.provider,
            semantic_state: seat.semantic_state,
            machine: Some(seat.machine.unwrap_or_else(|| machine_alias.to_string())),
            tombstoned_at: seat.tombstoned_at,
            tombstone_reason: seat.tombstone_reason,
            // `as_ref()` throughout: all five come from ONE optional card, so they
            // are all present or all null together. Reading them from separate
            // sources would let a caller see a `statusPrev` with no `statusAt`.
            status_prev: card.as_ref().map(|status| status.card.did.clone()),
            status_next: card.as_ref().map(|status| status.card.next.clone()),
            status_at: card.as_ref().map(|status| status.card.at),
            status_seq: card
                .as_ref()
                .and_then(|status| status.card.seq)
                .map(|seq| seq.0),
            status_stale: card.as_ref().map(|status| status.stale),
            state_note,
            state_note_at,
            state_note_seq,
            assignment_id,
            refs,
            held: Vec::new(),
            delivery_deferrals: Vec::new(),
            pending_fyis: 0,
            dialog: None,
            control_context: None,
            control_context_line: None,
            deliveries: Vec::new(),
            session_status: None,
            size: pij_core::cold_wake::SeatSize::default(),
            size_lines: Vec::new(),
            unsupported: unsupported_state_fields(),
        },
    }
}

/// The TS `state --json` fields this store cannot answer, each with its reason.
///
/// Every entry is a field a legacy consumer parses today
/// (`.pi/extensions/pij/core/cli.ts:3630-3684`). They are NAMED rather than
/// emitted as `null` because `null` is itself an answer — "we looked and this
/// seat has none" — and a caller cannot tell that from "this store has no such
/// concept". `last_event_at` is now supplied by the same indexed query as
/// the roster. Missing activity observers remain explicitly unsupported.
fn unsupported_state_fields() -> Vec<UnsupportedField> {
    [
        ("lifecycle", "rs seats have no pending/bound/dissolved lifecycle field; binding evidence lives in `proc` and is reported through `liveness`"),
        ("activity", "the TS activity object has no rs counterpart; `state` carries working/idle published at OMP, Pi and Copilot turn boundaries (plan 158) and by Claude's turn hooks (plan 157); a seat that has not published reads idle by default, not as evidence of inactivity"),
        ("ageMs", "not emitted; consumers may subtract last_event_at from their epoch-ms clock"),
        ("liveness:stale", "the card reports a live process-identity probe, not activity staleness; activity staleness is not tracked"),
        ("daemonLastTickAt", "no per-seat daemon tick is recorded in the rs store"),
        ("daemonTickAgeMs", "derived from the tick rs does not record"),
        ("daemonTickStale", "derived from the tick rs does not record"),
        ("failureReason", "rs records no per-seat failure reason on the descriptor"),
        ("bindHealth", "the TS pre-bind health classifier has no rs counterpart"),
        ("degraded", "derived from `bindHealth`"),
        ("degradedReason", "derived from `bindHealth`"),
        ("terminal", "rs records termination as `tombstonedAt` + `tombstoneReason`, which this card DOES carry — a different shape, not a missing fact"),
        ("watchdog", "rs has no watchdog block on the seat row"),
    ]
    .into_iter()
    .map(|(field, why)| UnsupportedField {
        field: field.to_string(),
        why: why.to_string(),
    })
    .collect()
}

#[derive(Default, Deserialize)]
struct SeatQuery {
    harness: Option<Harness>,
    folder: Option<String>,
    parent: Option<SeatId>,
    scope: Option<String>,
    here: Option<String>,
    /// Plan 160: read each local seat's session facts and add its size and
    /// coldness. Opt-in, because other readers of the roster (federation
    /// fan-in, extension rosters) poll it and need none of it.
    #[serde(default)]
    sizes: bool,
}

#[derive(Serialize)]
struct SeatProjection<'a> {
    #[serde(flatten)]
    seat: &'a SeatDescriptor,
    generation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    badge: Option<&'a str>,
    last_event_at: Option<u64>,
    #[serde(rename = "sessionStatus", skip_serializing_if = "Option::is_none")]
    session_status: Option<pij_core::session_status::SessionStatusBlock>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    size: Option<pij_core::cold_wake::SeatSize>,
    /// CTX, IDLE, CACHE and the ❄ marker, rendered once here so every client
    /// prints the same columns.
    #[serde(rename = "sizeColumns", skip_serializing_if = "Option::is_none")]
    size_columns: Option<[String; 4]>,
    /// A standing stall on the harness's own dialog (plan 219): `pij list`
    /// shows `blocked on a dialog (<key>)` in place of `working`.
    #[serde(skip_serializing_if = "Option::is_none")]
    dialog: Option<pij_core::modal_stall::DialogView>,
    /// F195: `receiver lapsed <age>` for a native Copilot seat whose receiver
    /// lease lapsed: `pij list` adds it to STATE, since the process may run on.
    #[serde(rename = "nativeReceiver", skip_serializing_if = "Option::is_none")]
    native_receiver: Option<String>,
    /// PRD 006: the seat's one type (see [`seat_type`]); `null` for none or two.
    #[serde(rename = "type")]
    seat_type: Option<String>,
    /// PRD 006: every distinct type of the roles the seat holds, sorted.
    types: Vec<String>,
}

/// The seat type a human seat (`pij adopt --human`) shows when its roles name none.
const HUMAN_WINDOW_TYPE: &str = "human-window";

/// A seat's one label (PRD 006 req-05): the type of the roles it holds when
/// they agree; with none, its seat role's (`prime`, `pm` as
/// `project-manager`, `pa`); `None` when it holds two types or nothing typed.
/// Authority is not derived from it: that stays the seat role's.
fn seat_type(types: &[String], seat_role: Option<&str>) -> Option<String> {
    match types {
        [one] => Some(one.clone()),
        [] => match seat_role? {
            "prime" => Some("prime".to_string()),
            "pm" => Some("project-manager".to_string()),
            "pa" => Some("pa".to_string()),
            _ => None,
        },
        _ => None,
    }
}

/// How long `pij list` waits for one seat's session facts (plan 160). The
/// reads run in parallel, so this bounds the whole list. A read that runs over
/// keeps going in the background (the source detaches it and keeps its cursor),
/// so the next list is warm; this one shows the seat's size as unknown.
const LIST_STATUS_WAIT: Duration = Duration::from_millis(200);

/// Every local seat's session facts and derived size, read in parallel with a
/// bounded wait each. Remote seats (another machine's roster) get none.
async fn list_sizes(
    state: &AppState,
    seats: &[SeatDescriptor],
) -> Vec<
    Option<(
        pij_core::session_status::SessionStatusBlock,
        pij_core::cold_wake::SeatSize,
    )>,
> {
    let now_ms = system_time_ms().unwrap_or_default();
    let mut reads = tokio::task::JoinSet::new();
    for (index, seat) in seats.iter().enumerate() {
        // A human seat has no session to read: its columns are `-`.
        if seat.machine.as_deref() != Some(state.machine_alias.as_str()) || !seat.harness.is_agent()
        {
            continue;
        }
        let source = Arc::clone(&state.services.session_status);
        let seat = seat.clone();
        reads.spawn(async move {
            let block = tokio::time::timeout(
                LIST_STATUS_WAIT,
                session_status_block(source.as_ref(), &seat, now_ms),
            )
            .await
            .unwrap_or_else(|_| pij_core::session_status::SessionStatusBlock::Failed {
                error: format!("no answer within {} ms", LIST_STATUS_WAIT.as_millis()),
            });
            let size =
                pij_core::cold_wake::seat_size(seat.state, &block, now_ms, seat.model.as_deref());
            (index, block, size)
        });
    }
    let mut sizes = vec![None; seats.len()];
    while let Some(read) = reads.join_next().await {
        if let Ok((index, block, size)) = read {
            sizes[index] = Some((block, size));
        }
    }
    sizes
}

#[derive(Serialize)]
struct FederatedRosterProjection<'a> {
    seats: Vec<SeatProjection<'a>>,
    unavailable: &'a [UnavailablePeer],
}

async fn seats_post(
    State(state): State<AppState>,
    Query(mut query): Query<SeatQuery>,
    Json(request): Json<decisions::ReadRequest>,
) -> Response {
    let filters = match decisions::parse_filters(&request.argv, "list", &["here"], &["here"]) {
        Ok(filters) => filters,
        Err(error) => return error.response("pij seats"),
    };
    let here = match decisions::here_from_flag(
        filters.get("here").map(String::as_str),
        request.caller.cwd.as_deref(),
    ) {
        Ok(here) => here,
        Err(error) => return error.response("pij seats"),
    };
    if let Some(here) = here {
        if query.here.is_some() {
            return decisions::DecisionError::argument("duplicate here scope")
                .response("pij seats");
        }
        query.here = Some(here.to_string());
    }
    seats(State(state), Query(query)).await
}

async fn seats(State(state): State<AppState>, Query(query): Query<SeatQuery>) -> Response {
    let here = match decisions::here_path(query.here.as_deref()) {
        Ok(here) => here,
        Err(error) => return error.response("pij seats"),
    };
    if query.scope.as_deref().is_some_and(|scope| scope != "local") {
        return refused("pij seats", "scope must be `local` when supplied");
    }
    let listed = state
        .services
        .status
        .read(
            state.services.registry.as_ref(),
            pij_store::status::StatusRows::Live,
        )
        .await;
    let mut local = match listed {
        Ok(seats) => seats
            .into_iter()
            .map(pij_store::status::SeatStatus::into_projection)
            .collect::<Vec<_>>(),
        Err(error) => return internal("pij seats", error),
    };
    if let Err(error) = state.services.roles.join_roles(&mut local).await {
        return internal("pij seats", error);
    }
    for seat in &mut local {
        seat.machine = Some(state.machine_alias.clone());
    }
    let mut roster = if query.scope.as_deref() == Some("local") {
        FederatedRoster {
            seats: local,
            unavailable: Vec::new(),
        }
    } else if let Some(federation) = &state.federation {
        federation.federated_roster(local)
    } else {
        FederatedRoster {
            seats: local,
            unavailable: Vec::new(),
        }
    };
    roster.seats.retain(|seat| {
        seat.tombstoned_at.is_none()
            && here.as_deref().is_none_or(|folder| seat.folder == folder)
            && query.harness.is_none_or(|harness| seat.harness == harness)
            && query
                .folder
                .as_ref()
                .is_none_or(|folder| &seat.folder == folder)
            && query
                .parent
                .as_ref()
                .is_none_or(|parent| seat.parent.as_ref() == Some(parent))
    });
    let mut sizes = if query.sizes {
        list_sizes(&state, &roster.seats).await
    } else {
        vec![None; roster.seats.len()]
    };
    // One read for every local seat; a failed read shows none (plan 219).
    let dialogs = match state.services.watchdogs().standing_modal_stalls(None).await {
        Ok(stalls) => stalls,
        Err(error) => {
            eprintln!("pij seats: standing modal stalls: {error}");
            Vec::new()
        }
    };
    // PRD 006: one indexed store read for every seat's role types; a failed
    // read shows none rather than failing the list.
    let (prefix, suffix) = crate::community::pointer::role_document_affixes();
    let mut held: BTreeMap<String, Vec<String>> = BTreeMap::new();
    match state
        .services
        .governance
        .store()
        .open_holding_types(&prefix, &suffix)
        .await
    {
        Ok(rows) => {
            for (seat, kind) in rows {
                let types = held.entry(seat).or_default();
                if !types.contains(&kind) {
                    types.push(kind);
                }
            }
        }
        Err(error) => eprintln!("pij seats: role types: {error}"),
    }
    // F195: one in-memory read of the receiver leases; no store read, no launch.
    let lapsed = state
        .services
        .delivery
        .lapsed_native_receivers(&roster.seats)
        .await;
    let projection = FederatedRosterProjection {
        seats: roster
            .seats
            .iter()
            .zip(sizes.iter_mut())
            .map(|(seat, sized)| {
                let (session_status, size) = sized.take().unzip();
                let local = seat.machine.as_deref() == Some(state.machine_alias.as_str());
                let dialog = local
                    .then(|| dialogs.iter().find(|stall| stall.seat == seat.id))
                    .flatten()
                    .map(pij_core::modal_stall::ModalStall::view);
                let native_receiver = local
                    .then(|| lapsed.iter().find(|(id, _)| *id == seat.id))
                    .flatten()
                    .map(|(_, renewed)| receiver_lapse_label(*renewed));
                let types = held.get(seat.id.as_str()).cloned().unwrap_or_default();
                let human = !seat.harness.is_agent();
                SeatProjection {
                    seat_type: seat_type(&types, seat.role.as_deref())
                        .or_else(|| human.then(|| HUMAN_WINDOW_TYPE.to_string())),
                    types,
                    seat,
                    generation: "rs",
                    badge: seat.badge.as_deref(),
                    last_event_at: seat.last_event_at,
                    // No context, cache or idle cost behind a person: `-`.
                    size_columns: size
                        .as_ref()
                        .map(pij_core::cold_wake::size_columns)
                        .or_else(|| {
                            (human && local).then(|| ["-", "-", "-", ""].map(str::to_string))
                        }),
                    session_status,
                    size,
                    dialog,
                    native_receiver,
                }
            })
            .collect(),
        unavailable: &roster.unavailable,
    };
    envelope(StatusCode::OK, &Envelope::ok("pij seats", projection))
}

#[derive(Deserialize)]
struct RelatedSeatQuery {
    id: Option<SeatId>,
    session: Option<String>,
    pid: Option<u32>,
}

#[derive(Serialize)]
struct RelatedSeatsProjection {
    seats: Vec<SeatDescriptor>,
}

/// The rows one registration reads about itself (F222): every seat whose id is
/// `id`, whose native session is `session` or whose process id is `pid`,
/// tombstoned rows included, so a closed seat's own row can say it was closed.
/// A Copilot seat's extension registering used to read the whole roster for
/// these few rows, every 5 s for as long as it retried.
async fn related_seats(
    State(state): State<AppState>,
    Query(query): Query<RelatedSeatQuery>,
) -> Response {
    if query.id.is_none() && query.session.is_none() && query.pid.is_none() {
        return refused(
            "pij seats related",
            "name at least one of `id`, `session` or `pid`",
        );
    }
    let related = RelatedSeats {
        ids: query.id.into_iter().collect(),
        harness_session: query.session,
        pane: None,
        pid: query.pid,
    };
    match state.services.registry.list_related(&related).await {
        Ok(seats) => envelope(
            StatusCode::OK,
            &Envelope::ok("pij seats related", RelatedSeatsProjection { seats }),
        ),
        Err(error) => internal("pij seats related", error),
    }
}

#[derive(Default, Deserialize)]
struct EventQuery {
    /// URL-encoded JSON object: `{\"desktop\":12,\"laptop\":7}`.
    since: Option<String>,
    scope: Option<String>,
    /// F284: `peer_state=true` asks for `peer_state` frames (a peer's
    /// connection, lag and reset) beside the events. Opt-in: a reader that
    /// knows only event frames (the OMP extension, as shipped) dropped the
    /// stream on the first one and reconnected for ever, so no message
    /// reached it while this daemon was paired.
    #[serde(default)]
    peer_state: bool,
}

async fn events(State(state): State<AppState>, Query(query): Query<EventQuery>) -> Response {
    if query.scope.as_deref().is_some_and(|scope| scope != "local") {
        return refused("pij events", "scope must be `local` when supplied");
    }
    let cursors: BTreeMap<String, u64> = match query.since {
        Some(encoded) => match serde_json::from_str(&encoded) {
            Ok(cursors) => cursors,
            Err(error) => {
                return refused(
                    "pij events",
                    format!(
                        "since must be a JSON object mapping machine aliases to cursors: {error}"
                    ),
                );
            }
        },
        None => BTreeMap::new(),
    };
    // REFUSE a cursor for a machine this daemon cannot serve. Ignoring it made a
    // consumer holding a cursor for a renamed or unconfigured machine silently
    // lose that machine's replay, and receive a 200 that presented silence as
    // completeness (review F5). A key we cannot honour is named, not dropped.
    let servable: BTreeSet<&str> = std::iter::once(state.machine_alias.as_str())
        .chain(
            state
                .federation
                .iter()
                .flat_map(|federation| federation.peer_aliases()),
        )
        .collect();
    let unknown: Vec<&str> = cursors
        .keys()
        .map(String::as_str)
        .filter(|machine| !servable.contains(machine))
        .collect();
    if !unknown.is_empty() {
        return refused(
            "pij events",
            format!(
                "since names machine(s) this daemon does not serve: {}. Known: {}",
                unknown.join(", "),
                servable.into_iter().collect::<Vec<_>>().join(", ")
            ),
        );
    }

    let local = match cursors.get(&state.machine_alias).copied() {
        Some(cursor) => match state
            .services
            .event_bus
            .subscribe(Some(Seq(cursor)), EventFilter::all())
            .await
        {
            Ok(subscription) => subscription,
            // A cursor beyond the spine is the CLIENT's stale state, not our
            // failure: 409 with a machine-readable kind, so a consumer branches on
            // the KIND and never on our wording (review F10).
            Err(error @ PijError::CursorBeyondSpine { requested, newest }) => {
                let mut refusal = Envelope::<CursorResetDetail>::refused(
                    "pij events",
                    ErrorKind::CursorReset,
                    error.to_string(),
                );
                // The numbers travel as DATA so a client never reads them out of a
                // sentence, and never has to invent them.
                refusal.data = Some(CursorResetDetail { requested, newest });
                return envelope(StatusCode::CONFLICT, &refusal);
            }
            Err(error) => return internal("pij events", error),
        },
        // Absent cursor means live-only. `subscribe(None, ...)` would replay the
        // whole spine and is forbidden at an attach boundary (COMMON §6).
        None => state.services.event_bus.subscribe_live(EventFilter::all()),
    };
    let local_alias = state.machine_alias.clone();
    let local = local.map(move |event| StreamFrame::Event {
        machine: local_alias.clone(),
        cursor: event
            .seq
            .expect("EventBus subscriptions always assign cursors")
            .0,
        event,
    });
    // `/v1/events` is the explicit streaming exception to R4: the request
    // handler attaches to owned worker/bus streams; peer network IO remains in
    // the federation workers rather than running inline here.
    let remote = match (&state.federation, query.scope.as_deref()) {
        (Some(federation), scope) if scope != Some("local") => {
            let peer_state = query.peer_state;
            Some(
                federation
                    .subscribe_remote(&cursors)
                    .filter(move |frame| peer_state || matches!(frame, StreamFrame::Event { .. })),
            )
        }
        _ => None,
    };
    let hello = match wire::encode_hello(BUILD) {
        Ok(hello) => hello,
        Err(error) => return internal("pij events", error),
    };
    let stream = tokio_stream::once(Ok::<Bytes, io::Error>(Bytes::from(hello)))
        .chain(event_body(local, remote));
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
        Body::from_stream(stream),
    )
        .into_response()
}

/// The `/v1/events` body after the hello: the local leg merged with the remote one.
///
/// The local leg ends only when it cannot go on truthfully: a replay page failed,
/// a lag may have lost an event, or the bus shut down. The whole body then ends
/// with an error, so the client sees a broken stream and reconnects from its
/// cursor. A remote leg never ends, and `merge` alone would have held a 200 open
/// and silent after the local leg stopped (plan 187 review S1).
fn event_body<L, R>(
    local: L,
    remote: Option<R>,
) -> Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>
where
    L: Stream<Item = StreamFrame> + Send + 'static,
    R: Stream<Item = StreamFrame> + Send + 'static,
{
    // `None` marks the local leg's end, which ends the merged body.
    let local = local.map(Some).chain(tokio_stream::once(None));
    let frames: Pin<Box<dyn Stream<Item = Option<StreamFrame>> + Send>> = match remote {
        Some(remote) => Box::pin(local.merge(remote.map(Some))),
        None => Box::pin(local),
    };
    let ended = tokio_stream::once(Err(io::Error::other(
        "pij events: the local event stream ended; reconnect from your last cursor",
    )));
    Box::pin(
        frames
            .map_while(|frame| frame)
            .map(encode_frame)
            .map(|result| result.map(Bytes::from))
            .chain(ended),
    )
}

fn encode_frame(frame: StreamFrame) -> io::Result<String> {
    serde_json::to_string(&frame)
        .map(|line| format!("{line}\n"))
        .map_err(io::Error::other)
}

/// A fresh spawn id: `s-` and 32 lowercase hex digits from the OS's
/// randomness. The daemon mints one for an unkeyed spawn; a client mints its
/// key the same way before the first send (F255).
///
/// # Errors
/// The OS refused randomness.
pub fn mint_spawn_id() -> Result<String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| PijError::Adapter {
        adapter: "spawn".to_string(),
        message: format!("the OS refused randomness for the spawn id: {error}"),
    })?;
    let mut id = String::with_capacity(34);
    id.push_str("s-");
    for byte in bytes {
        write!(&mut id, "{byte:02x}").expect("writing to a String cannot fail");
    }
    Ok(id)
}

/// Whether `key` has the shape [`mint_spawn_id`] gives (F255). A BRAKE: a
/// caller's key names an evidence file and a launch environment variable, so
/// nothing else is ever accepted.
fn is_spawn_id(key: &str) -> bool {
    key.strip_prefix("s-").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

/// Milliseconds since the epoch, for the composition root.
///
/// # Errors
/// A clock before the epoch.
pub fn now_ms() -> Result<u64> {
    system_time_ms()
}

pub(crate) fn system_time_ms() -> Result<u64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| PijError::Adapter {
            adapter: "daemon/http".to_string(),
            message: format!("system clock is before the Unix epoch: {error}"),
        })?
        .as_millis();
    u64::try_from(millis).map_err(|_| PijError::Adapter {
        adapter: "daemon/http".to_string(),
        message: "system clock exceeds the supported millisecond range".to_string(),
    })
}
/// What the shim and the rs CLI send to `/v1/report`.
///
/// `argv` is the caller's own `process.argv.slice(2)`, verb included and
/// otherwise untouched. The SEAT is a separate field because `report` is
/// FIRST-PERSON testimony and its subject is never typed: the TypeScript
/// generation resolves the reporting seat from the caller's environment
/// (`resolveReportingSelf`, `.pi/extensions/pij/core/cli.ts:1992`), which is a
/// place the daemon cannot see. So the caller forwards it, and this handler
/// treats it as a CLAIM to check against the registry, never as an identity to
/// trust.
#[derive(Debug, Deserialize)]
struct ReportRequest {
    /// Optional agreement claim. Caller evidence is resolved by the daemon;
    /// contradictory explicit and environment claims are refused together.
    #[serde(default)]
    seat: Option<String>,
    /// Forwarded identity evidence, never a blanket environment dump.
    /// The shared ladder checks both the session id and observable pane.
    #[serde(default)]
    caller: Option<CallerContext>,
    argv: Vec<String>,
}

// NOTE (composition, plan 114): u-report and u-identity each defined a
// `CallerContext` for the SAME wire object. Unified onto `identity::CallerContext`
// rather than renaming one — two names for one concept is split-brain by
// construction, which is the defect this plan exists to remove. The richer
// definition wins because it documents every field as a CLAIM and carries the
// wire spellings beside the Rust names.

/// What a successful report answers with.
///
/// `line` is the human sentence the TypeScript CLI prints today
/// (`reported by <seat>: "<did>" → "<next>" (spine <n>)`). It travels in the
/// payload because the ANSWER is half of "the same shapes callers already type",
/// and the routed path is not in this unit's hands: giving the shim a rendered
/// line means it can print one without re-deriving the wording from fields, and
/// without a second copy of the sentence living on the far side of the wire.
#[derive(Debug, serde::Serialize)]
struct ReportReceipt {
    seat: String,
    seq: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    did: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<SemanticState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    assignment_id: Option<String>,
    refs: Vec<String>,
    line: String,
}

/// `POST /v1/report` — the whole report family (ac-1142, ac-1144).
///
/// Every refusal below answers 400 with an envelope. None answers a bare 404:
/// wave 1's shim reads that shape as ROUTE ABSENCE and falls back to legacy, so
/// a refusal wearing it would not refuse anything — it would write the caller's
/// report into the other generation's store while reporting success.
async fn report(State(state): State<AppState>, Json(request): Json<ReportRequest>) -> Response {
    let command = "pij report";

    // Identity first: nothing else is meaningful without a subject, and a report
    // attributed by guess is worse than no report at all.
    //
    // PLAN 117. This block used to resolve `request.seat`, else
    // `caller.session_id`, and nothing else — so `report` was the ONLY routed
    // verb whose subject could not be DERIVED, only ASSERTED. `PIJ_SESSION_ID`
    // is unset in every hand-started seat's shell, which is the normal case on
    // this fleet, so the whole report family refused for every rs-resident seat
    // a human started by hand — exactly the population that owes status cards.
    // Observed live: the same daemon, in the same instant, answered a
    // pane-only caller with `pij-dominant-vicuna` for `/v1/whoami` and "no
    // reporting seat was supplied" for `/v1/report`.
    //
    // The fix is to call the ladder the identity verbs already call rather than
    // to grow a second one here. It resolves a pane against the LIVE roster,
    // and when a pane and an asserted id disagree it refuses both rather than
    // preferring the claim — so this is strictly stronger than what it replaces,
    // which accepted a bare asserted id on an existence check alone.
    let explicit = request.seat.filter(|id| !id.trim().is_empty());
    let caller_seat = request
        .caller
        .as_ref()
        .and_then(|caller| caller.session_id.clone())
        .filter(|id| !id.trim().is_empty());
    if let (Some(explicit), Some(caller_seat)) = (&explicit, &caller_seat)
        && explicit != caller_seat
    {
        return refused(
            command,
            format!(
                "report asserts `{explicit}` but caller.PIJ_SESSION_ID names `{caller_seat}`; identity claims must agree"
            ),
        );
    }
    let asserted = explicit.or(caller_seat);
    let pane = request
        .caller
        .as_ref()
        .and_then(|c| c.pane.clone())
        .filter(|pane| !pane.trim().is_empty());

    // The both-absent case keeps its own wording rather than the ladder's,
    // because the ladder speaks for routes that also accept `?pane=`/`?seat=`
    // query forms and this one does not — naming a door that is not there is
    // how the previous message misled.
    //
    // AND BECAUSE THE PREVIOUS MESSAGE NAMED THE WRONG SIDE OF THE WIRE. It
    // said "the caller must forward it", which reads as a caller-side omission
    // and sends every investigator to the shim. The caller HAD forwarded its
    // pane; this handler was the side that never looked. An error message is a
    // diagnostic instrument, and that one was miscalibrated toward
    // self-exculpation: it cost a fleet-wide misdiagnosis before anyone read
    // this function. So it now says what rs actually looked at.
    if asserted.is_none() && pane.is_none() {
        return refused(
            command,
            "no reporting seat could be resolved. `report` is first-person and its subject is \
             never typed, so rs must derive it. rs looked at two things and found neither: a \
             pane (`caller.TMUX_PANE`), which it checks against its own live roster, and a \
             seat id (`seat`, or `caller.PIJ_SESSION_ID`), which it checks for existence. \
             Send either. Refusing rather than attributing this card by guess.",
        );
    }

    // The claim, checked — by the shared ladder, which also refuses a tombstoned
    // row and a seat this store does not hold. EXISTENCE IS NOT ENOUGH (F004): a
    // tombstoned seat still has a row, so an existence check writes cards and
    // success receipts for a recipient DELIVERY already refuses. Identity,
    // reporting and delivery have to agree about who is addressable, or the fleet
    // gets a card it can read and a seat it cannot reach.
    //
    // `ReportService::now` appends to the spine WITHOUT consulting the registry —
    // correct for a service whose caller has already resolved the seat, and the
    // reason this check cannot be skipped here: a card for a seat rs does not
    // hold would otherwise land in the rs spine under a name rs has never heard
    // of, invisible to the store the seat really lives in, with every surface
    // reporting success. That is the split-brain this plan exists to prevent.
    let seat = match identity::resolve_seat(&state, command, asserted, pane).await {
        identity::Resolved::Seat(descriptor, _) => descriptor.id,
        identity::Resolved::Refusal(response) => return response,
    };

    let call = match report::parse_report(&request.argv) {
        Ok(call) => call,
        Err(refusal) => return refused(command, refusal),
    };

    let clock = match system_time_ms() {
        Ok(now) => now,
        Err(error) => return internal(command, error),
    };
    let reports = pij_core::report::ReportService::new(
        state.services.registry.as_ref(),
        state.services.spine.as_ref(),
        move || clock,
        pij_core::report::ReportConfig::default(),
    );

    match call {
        report::ReportCall::Now {
            did,
            next,
            state: declared,
            note,
        } => {
            // TypeScript writes the state THEN the status, under one lock
            // (`core/cli.ts:1631`). rs's two ports offer no cross-port
            // transaction, so the order is kept and a partial result is reported
            // as the partial result it is — `pij_core::report` makes the same
            // choice for the same reason, and inventing a rollback story here
            // would be a second, false account of the same failure.
            if let Some(declared) = declared
                && let Err(error) = reports
                    .declare(&seat, Some(declared), note.as_deref(), None, &[])
                    .await
            {
                return report_failure(command, error);
            }
            match reports.now(&seat, &did, &next).await {
                Ok(seq) => {
                    let line = format!(
                        "reported by {seat}: \"{did}\" → \"{next}\" (spine {})",
                        seq.0
                    );
                    envelope(
                        StatusCode::OK,
                        &Envelope::ok(
                            command,
                            ReportReceipt {
                                seat: seat.to_string(),
                                seq: seq.0,
                                did: Some(did),
                                next: Some(next),
                                state: declared,
                                note,
                                assignment_id: None,
                                refs: Vec::new(),
                                line,
                            },
                        ),
                    )
                }
                Err(error) => report_failure(command, error),
            }
        }
        report::ReportCall::State {
            state: declared,
            note,
            assignment_id,
            refs,
        } => {
            if let Err(error) = state
                .services
                .decisions
                .validate_report_assignment(&seat, assignment_id.as_deref())
                .await
            {
                return error.response(command);
            }
            declaration_response(
                command,
                &reports,
                &seat,
                Some(declared),
                note,
                assignment_id,
                refs,
            )
            .await
        }
        report::ReportCall::Question {
            note,
            assignment_id,
            refs,
        } => decisions::question(&state, &seat, &note, assignment_id.as_deref(), &refs).await,
        report::ReportCall::Verify { target, assignment } => {
            decisions::verify(&state, &seat, &target, assignment).await
        }
        report::ReportCall::Clear { assignment_id } => {
            if let Err(error) = state
                .services
                .decisions
                .validate_report_assignment(&seat, assignment_id.as_deref())
                .await
            {
                return error.response(command);
            }
            declaration_response(
                command,
                &reports,
                &seat,
                None,
                None,
                assignment_id,
                Vec::new(),
            )
            .await
        }
    }
}

/// One answer shape for every state declaration, `clear` included — `clear` is a
/// declaration of `None`, not a different operation, and giving it its own arm
/// would be a second place for the same sentence to be written.
async fn declaration_response<R, S, C>(
    command: &str,
    reports: &pij_core::report::ReportService<'_, R, S, C>,
    seat: &SeatId,
    declared: Option<SemanticState>,
    note: Option<String>,
    assignment_id: Option<String>,
    refs: Vec<String>,
) -> Response
where
    R: Registry + ?Sized,
    S: pij_core::ports::Spine + ?Sized,
    C: Fn() -> u64,
{
    match reports
        .declare(
            seat,
            declared,
            note.as_deref(),
            assignment_id.as_deref(),
            &refs,
        )
        .await
    {
        Ok(seq) => {
            let line = match declared {
                Some(state) => match &note {
                    Some(note) => format!("{seat} is {state:?}: {note} (spine {})", seq.0),
                    None => format!("{seat} is {state:?} (spine {})", seq.0),
                },
                None => format!("{seat} cleared its declared state (spine {})", seq.0),
            };
            envelope(
                StatusCode::OK,
                &Envelope::ok(
                    command,
                    ReportReceipt {
                        seat: seat.to_string(),
                        seq: seq.0,
                        did: None,
                        next: None,
                        state: declared,
                        note,
                        assignment_id,
                        refs,
                        line,
                    },
                ),
            )
        }
        Err(error) => report_failure(command, error),
    }
}

/// Refusal or adapter fault — told apart, because only one of them is a bug.
///
/// `ReportTooLong` is the caller's mistake and answers 400 with the limit named;
/// a storage failure is ours and answers 500. Collapsing them would either blame
/// the caller for our fault or hide our fault as their mistake.
fn report_failure(command: &str, error: PijError) -> Response {
    match error {
        PijError::ReportTooLong { len, limit } => refused(
            command,
            format!(
                "report text is {len} characters, over the {limit}-character limit after \
                 whitespace collapsing"
            ),
        ),
        PijError::NoRegistryEntry { seat, store } => refused(
            command,
            format!("reporting seat '{seat}' is not registered in {store}"),
        ),
        other => internal(command, other),
    }
}

pub(crate) fn refused(command: &str, reason: impl std::fmt::Display) -> Response {
    envelope(
        StatusCode::BAD_REQUEST,
        &Envelope::<()>::refused(command, ErrorKind::Refused, reason.to_string()),
    )
}

/// F280: a spawn's or revive's alt is unknown or its file unreadable.
pub(crate) fn alt_refused(command: &str, refusal: &pij_harnesses::alts::AltRefusal) -> Response {
    let mut answer: Envelope<()> =
        Envelope::refused(command, ErrorKind::Refused, refusal.message.clone());
    answer.details = Some(serde_json::json!({ "code": refusal.code }));
    envelope(StatusCode::BAD_REQUEST, &answer)
}

/// The stable code for a claim on a retired seat's id (#44). A client that chose
/// its own name advances to its next candidate on this code, never on prose.
pub(crate) const SEAT_RETIRED_CODE: &str = "E-RS-SEAT-RETIRED";

pub(crate) fn retired_seat_refused(command: &str, seat: &SeatId, reason: String) -> Response {
    let mut answer: Envelope<()> = Envelope::refused(command, ErrorKind::Refused, reason);
    answer.details = Some(serde_json::json!({ "code": SEAT_RETIRED_CODE, "seat": seat }));
    envelope(StatusCode::BAD_REQUEST, &answer)
}

/// F196: a native claim on a pane recorded for a seat whose process the daemon
/// cannot check. The details carry the holder, the pane and the take-over
/// command, so a client prints that command rather than the prose.
pub(crate) fn pane_held_refused(
    command: &str,
    holder: &SeatId,
    pane: &str,
    harness: &str,
    reason: String,
) -> Response {
    let mut answer: Envelope<()> = Envelope::refused(command, ErrorKind::Refused, reason);
    answer.details = Some(serde_json::json!({
        "code": "E-RS-PANE-HELD",
        "holder": holder,
        "pane": pane,
        "take_over": crate::registration::take_over_command(pane, harness),
    }));
    envelope(StatusCode::BAD_REQUEST, &answer)
}

/// F197: a registration whose process is a child of the pane's live seat,
/// refused with HTTP 400 and `details.code:"E-RS-PANE-HOLDER-CHILD"`. Not
/// retryable: the same process stays that seat's child.
pub(crate) fn pane_holder_child_refused(command: &str, error: &RegistrationError) -> Response {
    let mut answer: Envelope<()> =
        Envelope::refused(command, ErrorKind::Refused, error.to_string());
    if let RegistrationError::PaneHolderChild { holder, pane } = error {
        answer.details = Some(serde_json::json!({
            "code": crate::registration::PANE_HOLDER_CHILD_CODE,
            "holder": holder,
            "pane": pane,
        }));
    }
    envelope(StatusCode::BAD_REQUEST, &answer)
}

/// A seat id outside the closed grammar (F127), refused before it is stored.
/// The details carry the code, never the id.
pub(crate) fn seat_id_refused(command: &str, reason: String) -> Response {
    let mut answer: Envelope<()> = Envelope::refused(command, ErrorKind::Refused, reason);
    answer.details = Some(serde_json::json!({ "code": pij_core::model::SEAT_ID_REFUSAL }));
    envelope(StatusCode::BAD_REQUEST, &answer)
}

/// The stable code for a spawn into `_pij`, the daemon's own tmux session.
pub(crate) const CONTROL_SESSION_CODE: &str = "E-RS-CONTROL-SESSION";

/// `_pij` holds pij's tmux control client and is destroyed with it, so no seat
/// is ever placed there, whether named or resolved from the caller's pane.
fn control_session_refused(command: &str) -> Response {
    let mut answer: Envelope<()> = Envelope::refused(
        command,
        ErrorKind::Refused,
        format!(
            "`{}` is the tmux session of pij's own control client, not a place for seats \
             — pass --session <your tmux session>",
            pij_tmux::CONTROL_SESSION
        ),
    );
    answer.details = Some(serde_json::json!({ "code": CONTROL_SESSION_CODE }));
    envelope(StatusCode::BAD_REQUEST, &answer)
}

/// The stable code for a spawn that reaches a stopping daemon (F255).
pub const STOPPING_CODE: &str = "E-RS-STOPPING";

/// Nothing was launched: the caller sends the spawn again once the next
/// daemon is up. `pij-rs` and the pij extension do, with the same key.
fn stopping_refused(command: &str) -> Response {
    let mut answer: Envelope<()> = Envelope::refused(
        command,
        ErrorKind::Refused,
        "the daemon is stopping, so nothing was launched; send the spawn again once it is \
         back (pij-rs ping)",
    );
    answer.details = Some(serde_json::json!({ "code": STOPPING_CODE }));
    envelope(StatusCode::SERVICE_UNAVAILABLE, &answer)
}

pub(crate) fn internal(command: &str, error: impl std::fmt::Display) -> Response {
    envelope(
        StatusCode::INTERNAL_SERVER_ERROR,
        // An adapter failed at its boundary and its own words travel in `meta`.
        // Every failure route now carries a discriminator: u-cli proved no honest
        // exit-code table can be built from prose, and u-extension found this
        // helper still emitting an envelope with no `error` at all.
        &Envelope::<()>::refused(command, ErrorKind::Adapter, error.to_string()),
    )
}

pub(crate) fn envelope<T: serde::Serialize>(status: StatusCode, body: &Envelope<T>) -> Response {
    match serde_json::to_string(body) {
        Ok(text) => (
            status,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            text,
        )
            .into_response(),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
    }
}

#[cfg(test)]
mod card_tests;
#[cfg(test)]
mod codex_caller_tests;
#[cfg(test)]
mod double_seat_tests;
#[cfg(test)]
mod identity_tests;
#[cfg(test)]
mod native_tests;
#[cfg(test)]
mod peer_scope_tests;
#[cfg(test)]
mod route_inventory_tests;
#[cfg(test)]
mod tests;

/// One sidecar job, named by which consumer will claim it.
///
/// The three consumers are queue-backed, so SOMETHING must enqueue their work.
/// Without this the only producer is hand-written SQL, which proves nothing
/// about the shipped surface — a live-fire transcript that bypasses the product
/// is a transcript of the test harness.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "sidecar", content = "request")]
pub enum SidecarRequest {
    /// Outbound Telegram message; also binds the reply target for this seat.
    Telegram(pij_sidecars::telegram::TelegramSend),
    /// Outbound Telegram document, staged by content before it is queued.
    /// A daemon older than this variant refuses the tag rather than sending
    /// the caption alone.
    TelegramDocument(pij_sidecars::telegram::TelegramDocumentRequest),
    /// Background command start or cancel.
    Bg(pij_sidecars::background::BgRequest),
    /// Chore definition, run, or baseline acknowledgement.
    Chore(pij_sidecars::chore::ChoreRequest),
}

/// Enqueue one sidecar job and report the id the consumer will serialize on.
async fn sidecar(
    State(state): State<AppState>,
    Extension(_authenticated): Extension<auth::AuthenticatedMachine>,
    Json(request): Json<SidecarRequest>,
) -> Response {
    let request_id = format!(
        "{:016x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64)
    );
    let job = match &request {
        SidecarRequest::Telegram(send) => pij_sidecars::telegram::send_job(send),
        SidecarRequest::TelegramDocument(document) => {
            return match enqueue_telegram_document(&state, document.clone()).await {
                Ok(queued) => envelope(
                    StatusCode::OK,
                    &Envelope::ok("pij sidecar", serde_json::json!(queued)),
                ),
                Err(DocumentRefusal::Refused(error)) => refused("pij sidecar", error),
                Err(DocumentRefusal::Internal(error)) => internal("pij sidecar", error),
            };
        }
        SidecarRequest::Bg(bg) => pij_sidecars::background::job(bg, &request_id),
        SidecarRequest::Chore(chore) => pij_sidecars::chore::job(chore, &request_id),
    };
    let job = match job {
        Ok(job) => job,
        Err(error) => return refused("pij sidecar", error),
    };
    let serial_key = job.serial_key.clone();
    match state.services.queue.enqueue(job).await {
        // The v1 ENVELOPE, not a bare object: every shipped client decodes
        // `{ok, command, data}` and `DaemonClient` refuses anything else with
        // "JSON is not a envelope (missing field ok)". A new route that invents
        // its own success shape is unreachable through the product even when the
        // daemon side is correct — found by a live-fire attempt, not by a test.
        Ok(job_id) => envelope(
            StatusCode::OK,
            &Envelope::ok(
                "pij sidecar",
                serde_json::json!({ "serial_key": serial_key, "job_id": job_id }),
            ),
        ),
        Err(error) => internal("pij sidecar", error),
    }
}

/// One queued Telegram file: its job and exactly which bytes it will send.
#[derive(Debug, serde::Serialize)]
pub(crate) struct QueuedFile {
    pub job_id: pij_core::model::JobId,
    pub msg_id: String,
    pub document: pij_sidecars::telegram::StagedDocument,
}

/// A queued Telegram file send: the body's job, if any, then one job per file.
#[derive(Debug, serde::Serialize)]
pub(crate) struct QueuedDocument {
    pub serial_key: String,
    pub msg_id: String,
    pub body_job_id: Option<pij_core::model::JobId>,
    pub files: Vec<QueuedFile>,
}

/// Why a document was not queued: the caller's mistake, or ours.
pub(crate) enum DocumentRefusal {
    Refused(PijError),
    Internal(PijError),
}

/// One Telegram file send stages, queues and releases at a time, in this
/// daemon (the one producer). Sends are rare; the turn is what makes the
/// live-copy read in [`enqueue_telegram_document`] true until its releases.
static TELEGRAM_STAGING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Stage every file by content and queue the send; the one producer for both
/// the `/v1/sidecar` route and `pij send pij-telegram --file`.
///
/// Every refusal (no files or too many; missing, empty, oversized; caption too
/// long) is answered here, before a row exists, so a caller is never told
/// "queued" for a file the worker could not send. The body is queued first and
/// the files after it, in order, on the chat's serial key, in ONE batch: an
/// internal error leaves nothing from the send queued (N3). A `msg_id` that is
/// still live with other content is refused by name and this send's copies
/// are released (N1); resending the identical request answers with the live
/// rows.
///
/// No release ever deletes a copy a pending or running job sends (review B1):
/// every release goes through `release_staged` with the live copies read
/// ONCE, under [`TELEGRAM_STAGING`], so no other send can make a copy live
/// between that read and a release.
pub(crate) async fn enqueue_telegram_document(
    state: &AppState,
    request: pij_sidecars::telegram::TelegramDocumentRequest,
) -> std::result::Result<QueuedDocument, DocumentRefusal> {
    let _staging_turn = TELEGRAM_STAGING.lock().await;
    let live = pij_sidecars::telegram::LiveCopies::read(state.services.queue.as_ref())
        .await
        .map_err(DocumentRefusal::Internal)?;
    let staging = state.services.telegram_attachments.clone();
    let msg_id = request.msg_id.clone();
    // Up to 10 x 50 MB of copy and hash: off the async runtime.
    let live_for_staging = live.clone();
    let staged = tokio::task::spawn_blocking(move || {
        pij_sidecars::telegram::stage_send(&request, &staging, &live_for_staging)
    })
    .await
    .map_err(|error| {
        DocumentRefusal::Internal(PijError::Adapter {
            adapter: "sidecars/telegram".to_string(),
            message: format!("document staging task failed: {error}"),
        })
    })?;
    let staged = staged.map_err(DocumentRefusal::Refused)?;
    let serial_key = staged
        .files
        .first()
        .map(|(job, _)| job.serial_key.clone())
        .unwrap_or_default();
    let has_body = staged.body.is_some();
    let (file_jobs, documents): (Vec<_>, Vec<_>) = staged.files.into_iter().unzip();
    let jobs: Vec<_> = staged
        .body
        .into_iter()
        .chain(file_jobs.iter().cloned())
        .collect();
    let rows = match state.services.queue.enqueue_all(jobs.clone()).await {
        Ok(pij_core::ports::BatchEnqueue::Queued(rows)) => rows,
        Ok(pij_core::ports::BatchEnqueue::Conflict { index, id, .. }) => {
            pij_sidecars::telegram::release_staged(&documents, &live);
            let reused = &jobs[index].dedupe_key;
            return Err(DocumentRefusal::Refused(PijError::Adapter {
                adapter: "sidecars/telegram".to_string(),
                message: format!(
                    "msg_id `{reused}` is still queued as sidecar job {} with different content; \
                     wait for it to finish or send with a new --msg-id",
                    id.0
                ),
            }));
        }
        Err(error) => {
            pij_sidecars::telegram::release_staged(&documents, &live);
            return Err(DocumentRefusal::Internal(error));
        }
    };
    let mut rows = rows.into_iter();
    let body_job_id = if has_body {
        rows.next().map(|row| row.id)
    } else {
        None
    };
    let files = rows
        .zip(file_jobs)
        .zip(documents)
        .map(|((row, job), document)| QueuedFile {
            job_id: row.id,
            msg_id: job.dedupe_key,
            document,
        })
        .collect();
    Ok(QueuedDocument {
        serial_key,
        msg_id,
        body_job_id,
        files,
    })
}

/// An [`AppState`] over `services`, for tests outside this module.
#[cfg(test)]
pub(crate) fn test_state(services: Services) -> AppState {
    AppState {
        registration: RegistrationService::new(
            Arc::clone(&services.registry),
            Arc::clone(&services.liveness),
            Arc::clone(&services.event_bus),
            Vec::new(),
            Arc::clone(&services.roles),
        )
        .with_native_delivery(Arc::clone(&services.delivery)),
        services,
        auth: AuthRing::local("key".to_string()),
        machine_alias: "local".to_string(),
        typing_lock: Arc::new(tokio::sync::Mutex::new(())),
        double_seat_lock: Arc::new(tokio::sync::Mutex::new(())),
        typing_grace_ms: DEFAULT_TYPING_GRACE_MS,
        federation: None,
        held: HeldProjections::default(),
        route_counts: route_counts_table(),
    }
}
