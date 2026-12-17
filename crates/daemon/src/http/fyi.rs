//! `POST /v1/fyi/claim`, `POST /v1/fyi/read` and `POST /v1/activity` (plans 158
//! and 159), and the warm flush of a held pile (plan 159).
//!
//! Both are writes a seat's own harness makes about itself: a typed-turn hook
//! claiming its held FYIs, and a turn boundary publishing busy/idle. The machine
//! bearer does not identify a seat, so each request also carries binding
//! evidence (the pane or the harness-native session), which must match the seat.

use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::Response;
use pij_core::error::PijError;
use pij_core::fyi::{FLUSH_AT, HOOK_VIAS, Lead, render_block, render_pending, render_read};
use pij_core::model::{Envelope, ErrorKind, SeatDescriptor, SeatId, SystemState};
use pij_core::ports::SeatFilter;
use serde::{Deserialize, Serialize};

use super::{AppState, envelope, internal, refused};

const CLAIM: &str = "pij fyi-claim";
const READ: &str = "pij fyi-read";
const ACTIVITY: &str = "pij activity";

/// Who is asking, with the evidence that binds the request to the seat.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClaimRequest {
    #[serde(default)]
    seat: Option<SeatId>,
    #[serde(default)]
    pane: Option<String>,
    #[serde(default)]
    native_session: Option<String>,
    via: String,
}

/// The claimed FYIs, already rendered by the one block definition.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaimResponse {
    /// The seat the FYIs were held for.
    pub seat: SeatId,
    /// How many were claimed.
    pub count: usize,
    /// The golden block, or empty when nothing was held.
    pub block: String,
    /// The claimed FYI ids, oldest first.
    pub ids: Vec<String>,
}

pub(crate) async fn claim(
    State(state): State<AppState>,
    Json(request): Json<ClaimRequest>,
) -> Response {
    if !HOOK_VIAS.contains(&request.via.as_str()) {
        return refused(
            CLAIM,
            format!("via must be one of {}", HOOK_VIAS.join(", ")),
        );
    }
    let seat = match bound_seat(
        &state,
        CLAIM,
        request.seat,
        request.pane,
        request.native_session,
    )
    .await
    {
        Ok(seat) => seat,
        Err(response) => return *response,
    };
    let (fyis, claimed_at_ms) = match state
        .services
        .delivery
        .claim_fyis(&seat.id, &request.via)
        .await
    {
        Ok(claimed) => claimed,
        Err(error) => return internal(CLAIM, error),
    };
    // F170: a held state notice is re-checked as it flushes into this turn.
    let fyis = rechecked(&state, fyis).await;
    let offset = pij_harnesses::proc::local_utc_offset_minutes().unwrap_or(0);
    envelope(
        StatusCode::OK,
        &Envelope::ok(
            CLAIM,
            ClaimResponse {
                seat: seat.id,
                count: fyis.len(),
                block: render_block(&fyis, Lead::Also, claimed_at_ms, offset),
                ids: fyis.into_iter().map(|fyi| fyi.id).collect(),
            },
        ),
    )
}

/// One delivered batch to read in full: the seat and when it was claimed;
/// or, with `pending`, the FYIs still held for the seat (F169).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadRequest {
    seat: SeatId,
    #[serde(default)]
    claimed_at_ms: Option<u64>,
    #[serde(default)]
    pending: bool,
}

/// A delivered batch, in full (plan 159's digest names the command).
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadResponse {
    /// The seat the FYIs were delivered to.
    pub seat: SeatId,
    /// How many that claim delivered.
    pub count: usize,
    /// Every one of them, oldest first, bodies in full; empty when none match.
    pub block: String,
}

/// Read the FYIs one claim delivered, or with `pending` the FYIs still held
/// for the seat (F169). Read-only: nothing is claimed or changes state, so a
/// digest's reader, or a PA checking a stall, can read as often as it likes.
pub(crate) async fn read(
    State(state): State<AppState>,
    Json(request): Json<ReadRequest>,
) -> Response {
    let offset = pij_harnesses::proc::local_utc_offset_minutes().unwrap_or(0);
    let (count, block) = match (request.claimed_at_ms, request.pending) {
        (Some(claimed_at_ms), false) => match state
            .services
            .delivery
            .read_claimed_fyis(&request.seat, claimed_at_ms)
            .await
        {
            Ok(fyis) => {
                // A digest's full read shows what it left out: re-checked as
                // the flush re-checked the rest (review of #214, F001).
                let fyis = rechecked(&state, fyis).await;
                (fyis.len(), render_read(&fyis, offset))
            }
            Err(error) => return internal(READ, error),
        },
        (None, true) => match state.services.watchdogs().pending_fyis(&request.seat).await {
            Ok(fyis) => {
                let fyis = rechecked(&state, fyis).await;
                (fyis.len(), render_pending(&fyis, offset))
            }
            Err(error) => return internal(READ, error),
        },
        _ => {
            return refused(
                READ,
                "name one batch: claimed_at_ms (a delivered batch) or pending (what is still held)",
            );
        }
    };
    envelope(
        StatusCode::OK,
        &Envelope::ok(
            READ,
            ReadResponse {
                seat: request.seat,
                count,
                block,
            },
        ),
    )
}

/// `fyis` with each held daemon state notice re-checked against the fleet
/// now (F170). Shown only: the stored bodies are never changed. A batch with
/// no such notice reads nothing more.
async fn rechecked(
    state: &AppState,
    fyis: Vec<pij_core::fyi::HeldFyi>,
) -> Vec<pij_core::fyi::HeldFyi> {
    if !pij_core::fyi_watch::holds_state_notice(&fyis) {
        return fyis;
    }
    let fleet = state.services.delivery.fleet_now().await;
    crate::fyi_notes::refreshed(&fyis, fleet.as_ref())
}

/// After an FYI is held (plan 159): warn when it looks like a question or
/// reads as actionable (F169, [`pij_core::fyi::hold_warning`]), then
/// flush the recipient's pile if this hold brought it to [`FLUSH_AT`] and its
/// cache is known warm at the hold's own time. Only here: a seat starting a
/// turn gets the pile free with that turn, so a turn boundary never flushes.
pub(crate) async fn after_hold(
    state: &AppState,
    recipient: &SeatId,
    warning: Option<&'static str>,
    receipt: &mut pij_core::model::Receipt,
) {
    if let Some(warning) = warning {
        receipt.warning = Some(warning.to_string());
    }
    flush_if_warm(state, recipient, receipt.at).await;
}

/// Plan 159's warm flush: once [`FLUSH_AT`] FYIs wait for `recipient` and its
/// cache is known warm, deliver them now as one message. Cold or unknown keeps
/// holding, so a flush can never be a cold wake. Best effort: a failure leaves
/// the FYIs pending for the next real turn and never fails the caller.
///
/// A human seat (`pij adopt --human`) has no turn to ride and no cache to
/// wake: each FYI flushes at once into its queue, read with `pij inbox`.
async fn flush_if_warm(state: &AppState, recipient: &SeatId, now_ms: u64) {
    let delivery = &state.services.delivery;
    let count = match delivery.pending_fyi_count(recipient).await {
        Ok(0) => return,
        Ok(count) => count,
        Err(error) => {
            eprintln!("pij-rs could not count FYIs for {recipient}; not flushing: {error}");
            return;
        }
    };
    let seat = match state.services.registry.get(recipient).await {
        Ok(Some(seat)) if seat.tombstoned_at.is_none() => seat,
        Ok(_) => return,
        Err(error) => {
            eprintln!("pij-rs could not read {recipient} for an FYI flush: {error}");
            return;
        }
    };
    if seat.harness.is_agent()
        && (count < FLUSH_AT || !super::cold_wake::is_known_warm(state, &seat, now_ms).await)
    {
        return;
    }
    if let Err(error) = delivery.flush_fyis(&seat).await {
        eprintln!("pij-rs could not flush FYIs to {recipient}; they stay held: {error}");
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActivityRequest {
    /// Optional when `pane` resolves a live seat (the Claude hooks know only the pane).
    #[serde(default)]
    seat: Option<SeatId>,
    #[serde(default)]
    pane: Option<String>,
    #[serde(default)]
    native_session: Option<String>,
    state: String,
    /// The session's current context size, when the runtime knows it (plan
    /// 217: Copilot's ephemeral `session.usage_info`).
    #[serde(default)]
    context_tokens: Option<u64>,
    /// The model's context window, when the runtime knows it.
    #[serde(default)]
    context_window_tokens: Option<u64>,
    /// The seat's report grant from its own registration (review S153-001):
    /// required with `context_tokens`.
    #[serde(default)]
    context_token: Option<String>,
    /// F199: `armed` or `unarmed`, whether the OMP/Pi extension can run
    /// reload/new (a human has run `/pij` in it since it loaded).
    #[serde(default)]
    control_context: Option<String>,
}

/// The seat's mechanical state after the publication.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActivityResponse {
    /// The seat.
    pub seat: SeatId,
    /// `working` or `idle`.
    pub state: String,
    /// Whether this publication changed the stored state.
    pub changed: bool,
}

pub(crate) async fn activity(
    State(state): State<AppState>,
    Json(request): Json<ActivityRequest>,
) -> Response {
    let observed = match request.state.as_str() {
        "working" => SystemState::Working,
        "idle" => SystemState::Idle,
        other => {
            return refused(
                ACTIVITY,
                format!("state must be `working` or `idle`, not `{other}`"),
            );
        }
    };
    let armed = match request.control_context.as_deref() {
        None => None,
        Some("armed") => Some(true),
        Some("unarmed") => Some(false),
        Some(other) => {
            return refused(
                ACTIVITY,
                format!(
                    "control_context must be `armed` or `unarmed`, not `{}`",
                    pij_core::render::line(other)
                ),
            );
        }
    };
    let session = request.native_session.clone();
    let seat = match bound_seat(
        &state,
        ACTIVITY,
        request.seat,
        request.pane,
        request.native_session,
    )
    .await
    {
        Ok(seat) => seat,
        Err(response) => return *response,
    };
    // The pane and session above are in every roster, so they prove nothing
    // about who is asking. A size moves the cold-wake guard and the prime's
    // large-seat FYI: only the seat's own registration grant may report one,
    // and a refused report changes nothing, its activity included.
    let reports = &state.services.reported_context;
    if request.context_tokens.is_some()
        && !reports.authorized(
            &seat.id,
            seat.proc,
            request.context_token.as_deref().unwrap_or_default(),
        )
    {
        return refused(
            ACTIVITY,
            format!(
                "a context report for {} needs its own registration's grant \
                 (`context_token`); nothing was changed",
                seat.id
            ),
        );
    }
    let changed = match request.context_tokens {
        // Review S153-002: the request may have been checked against an
        // incarnation a registration has since replaced. `apply` checks again
        // inside the critical section registration runs in, then writes.
        Some(tokens) => match reports
            .apply(
                state.services.registry.as_ref(),
                &seat.id,
                seat.proc,
                request.context_token.as_deref().unwrap_or_default(),
                observed,
                crate::reported_context::ContextReport {
                    session: session.or_else(|| seat.harness_session.clone()),
                    tokens,
                    window: request.context_window_tokens,
                },
            )
            .await
        {
            Ok(Some(changed)) => changed,
            Ok(None) => {
                return refused(
                    ACTIVITY,
                    format!(
                        "{}'s process or grant changed while this report was in flight; \
                         nothing was changed",
                        seat.id
                    ),
                );
            }
            Err(error) => return internal(ACTIVITY, error),
        },
        None => {
            // A targeted state write, never a put of the row read above: a
            // tombstone, role or declaration landing in between must survive
            // (review MEDIUM-2).
            let changed = match state
                .services
                .registry
                .set_activity(&seat.id, observed, None)
                .await
            {
                Ok(seq) => seq.is_some(),
                Err(error) => return internal(ACTIVITY, error),
            };
            // The seat may have worked since the watchdog last read its size.
            reports.touch(&seat.id);
            changed
        }
    };
    if let Some(armed) = armed {
        reports.record_control(&seat.id, seat.proc, armed);
    }
    envelope(
        StatusCode::OK,
        &Envelope::ok(
            ACTIVITY,
            ActivityResponse {
                seat: seat.id,
                state: observed.as_str().to_string(),
                changed,
            },
        ),
    )
}

/// Resolve the live seat a hook speaks for, and check its binding evidence.
pub(super) async fn bound_seat(
    state: &AppState,
    command: &str,
    seat: Option<SeatId>,
    pane: Option<String>,
    native_session: Option<String>,
) -> std::result::Result<SeatDescriptor, Box<Response>> {
    if pane.is_none() && native_session.is_none() {
        return Err(Box::new(refused(
            command,
            "binding evidence required: pass the seat's pane or native_session",
        )));
    }
    let registry = &state.services.registry;
    let descriptor = match (&seat, &pane) {
        (Some(seat), _) => registry
            .get(seat)
            .await
            .map_err(|error| Box::new(internal(command, error)))?,
        (None, Some(pane)) => {
            let live: Vec<SeatDescriptor> = registry
                .list(SeatFilter::default())
                .await
                .map_err(|error| Box::new(internal(command, error)))?
                .into_iter()
                .filter(|row| row.tombstoned_at.is_none() && row.pane.as_ref() == Some(pane))
                .collect();
            if live.len() > 1 {
                return Err(Box::new(refused(
                    command,
                    format!(
                        "pane {pane} is bound to {} live seats; name the seat",
                        live.len()
                    ),
                )));
            }
            live.into_iter().next()
        }
        (None, None) => {
            return Err(Box::new(refused(
                command,
                "name the seat, or pass the pane that is bound to it",
            )));
        }
    };
    // Plan 174: the Claude hooks know only the pane, so a second copy of a live
    // seat's conversation must be named here too, exactly as the identity
    // ladder names it: when no live seat owns the pane, or the store-live row
    // that names it records a process that is gone (review F002). A pane whose
    // owner is running never reads the session records.
    if seat.is_none()
        && let Some(pane) = pane.as_deref()
    {
        let unowned = match &descriptor {
            None => true,
            Some(row) => super::identity::process_gone(state, row).await,
        };
        if unowned && let Some(double) = super::double_seat::stray_pane(state, pane).await {
            return Err(Box::new(
                super::double_seat::refused(state, command, &double).await,
            ));
        }
    }
    let Some(descriptor) = descriptor else {
        return Err(Box::new(envelope(
            StatusCode::NOT_FOUND,
            &Envelope::<()>::refused(
                command,
                ErrorKind::NotFound,
                match (seat, pane) {
                    (Some(seat), _) => format!("no seat `{seat}` in this store"),
                    (None, pane) => {
                        format!("no live seat is bound to pane {}", pane.unwrap_or_default())
                    }
                },
            ),
        )));
    };
    if descriptor.tombstoned_at.is_some() {
        return Err(Box::new(envelope(
            StatusCode::GONE,
            &Envelope::<()>::refused(
                command,
                ErrorKind::Refused,
                PijError::SeatIsGone {
                    seat: descriptor.id,
                    tombstone_reason: descriptor.tombstone_reason,
                }
                .to_string(),
            ),
        )));
    }
    if let Some(pane) = &pane
        && descriptor.pane.as_ref() != Some(pane)
    {
        return Err(Box::new(refused(
            command,
            format!("pane {pane} is not bound to seat `{}`", descriptor.id),
        )));
    }
    if let Some(session) = &native_session
        && descriptor.harness_session.as_ref() != Some(session)
    {
        return Err(Box::new(refused(
            command,
            format!(
                "native session {session} is not bound to seat `{}`",
                descriptor.id
            ),
        )));
    }
    Ok(descriptor)
}
