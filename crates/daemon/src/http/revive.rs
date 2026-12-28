//! Revive observes under the spawn lock, retires by CAS, then uses the shared launch.
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use pij_core::model::{Envelope, ErrorKind, Event, Liveness, SeatDescriptor, SeatId, Seq};
use pij_core::wire;
use serde::Serialize;
use serde_json::{Value, json};

use super::identity::{Resolved, resolve_seat};
use super::lifecycle::{runtime_failure, tombstone_receipt};
use super::{
    AppState, ExistingSeatPolicy, ReviveRequest, SpawnRequest, envelope, internal,
    launch_seat_locked, system_time_ms,
};

const COMMAND: &str = "pij revive";

/// A human seat (`pij adopt --human`) is never revived: nothing to relaunch.
pub const REVIVE_HUMAN: &str = "E-RS-REVIVE-HUMAN";

/// The one model `revive --cheap` relaunches on (plan 225): Sonnet 5.5, whose
/// cache writes cost half of Opus's. Never Haiku: its 200k window can't hold
/// the seats this is for.
pub const CHEAP_MODEL: &str = "claude-sonnet-5-5";

/// Why `--ask` or `--cheap` (`flag`) refuses this seat, if it does: one line
/// each (plans 225 and 225b). Claude only (Copilot bills per request, so a
/// cheaper model saves nothing proven). A warm cache refuses: a warm seat
/// revives on its own model with no choice. An unknown cache state counts as
/// cold (plan 225b, Jordan's rule 2), so it is the human's choice.
fn cheap_refusal(seat: &SeatDescriptor, flag: &str, cache: Result<bool, &str>) -> Option<String> {
    if seat.harness != pij_core::model::Harness::Claude {
        return Some(format!(
            "E-RS-REVIVE-CHEAP seat `{}` is a {} seat: {flag} is for Claude seats only",
            seat.id,
            seat.harness.as_str()
        ));
    }
    match cache {
        Ok(true) => Some(format!(
            "E-RS-REVIVE-CHEAP seat `{}` still has a warm prompt cache: revive it without {flag}, on its own model, which is cheaper while the cache lasts",
            seat.id
        )),
        Ok(false) | Err(_) => None,
    }
}

/// Plan 225b: a cold (or unknown) Claude seat revived with no choice refuses,
/// in one line, with the three runnable choices. A human chooses; pij never
/// chooses for them.
fn cold_refusal(seat: &SeatDescriptor, cache: Result<bool, &str>) -> Option<Response> {
    let state = match cache {
        Ok(true) => return None,
        Ok(false) => "has a cold prompt cache".to_string(),
        Err(why) => format!("has an unknown prompt cache ({why}), which counts as cold"),
    };
    let model = seat.model.as_deref().unwrap_or("its recorded model");
    let id = &seat.id;
    let commands = [
        format!("pij-rs revive {id} --plain"),
        format!("pij-rs revive {id} --ask"),
        format!("pij-rs revive {id} --cheap"),
    ];
    let mut answer: Envelope<Value> = Envelope::refused(
        COMMAND,
        ErrorKind::Refused,
        format!(
            "E-RS-REVIVE-COLD seat `{id}` {state}; a human chooses: `{}` (on {model}, the full context re-read uncached), `{}` (on {CHEAP_MODEL}, and it stays there) or `{}` (compact on {CHEAP_MODEL}, then back to {model})",
            commands[0], commands[1], commands[2]
        ),
    );
    answer.details = Some(json!({
        "code":"E-RS-REVIVE-COLD", "seat":id, "commands":commands, "model":seat.model,
    }));
    Some(envelope(StatusCode::CONFLICT, &answer))
}

/// The revive's answer with what restoring each Claude home's settings did
/// (`details.settings`). A home not put back is said in `meta`, so the
/// revive's own result is where a human sees it (review of #215).
async fn with_settings(response: Response, restored: &[pij_harnesses::ModelRestore]) -> Response {
    let status = response.status();
    let Ok(bytes) = axum::body::to_bytes(response.into_body(), usize::MAX).await else {
        return envelope(
            StatusCode::INTERNAL_SERVER_ERROR,
            &Envelope::<Value>::refused(
                COMMAND,
                ErrorKind::Refused,
                "the revive's answer could not be read back".to_string(),
            ),
        );
    };
    let Ok(mut answer) = serde_json::from_slice::<Value>(&bytes) else {
        return (status, bytes).into_response();
    };
    let settings: Vec<Value> = restored
        .iter()
        .map(|restore| {
            json!({
                "home": restore.home, "found": restore.found, "left": restore.left,
                "exact": restore.exact, "error": restore.error,
            })
        })
        .collect();
    let failed: Vec<String> = restored
        .iter()
        .filter_map(|restore| {
            restore
                .error
                .as_ref()
                .map(|error| format!("{}: {error}", restore.home.display()))
        })
        .collect();
    if !answer["details"].is_object() {
        answer["details"] = json!({});
    }
    answer["details"]["settings"] = json!(settings);
    if !failed.is_empty() {
        let note = format!(
            "WARNING: Claude settings \"model\" NOT put back: {}",
            failed.join("; ")
        );
        answer["meta"] = json!(match answer["meta"].as_str() {
            Some(meta) => format!("{meta}; {note}"),
            None => note,
        });
    }
    (status, axum::Json(answer)).into_response()
}

#[derive(Serialize)]
pub(super) struct Receipt {
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<Seq>,
    #[serde(skip_serializing_if = "Option::is_none")]
    assumed_dead_seq: Option<Seq>,
    #[serde(skip_serializing_if = "Option::is_none")]
    legacy_tombstone_seq: Option<Seq>,
    /// `--cheap` (plan 225b): the msg_id the caller's compact goes under, and
    /// the model the seat returns to 5 s after that compaction starts.
    #[serde(skip_serializing_if = "Option::is_none")]
    compact_msg_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    return_model: Option<String>,
}

#[derive(Serialize)]
struct Observation<'a> {
    liveness: &'static str,
    pid: Option<u32>,
    proc_start: Option<u64>,
    pane: Option<&'a str>,
    pane_present: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_start: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

async fn observe<'a>(state: &AppState, seat: &'a SeatDescriptor) -> Observation<'a> {
    let mut observation = Observation {
        liveness: "unknown",
        pid: seat.proc.map(|proc| proc.pid),
        proc_start: seat.proc.map(|proc| proc.proc_start),
        pane: seat.pane.as_deref(),
        pane_present: Some(false),
        observed_start: None,
        error: None,
    };
    match seat.proc {
        Some(proc) => match pij_core::liveness::alive(proc, state.services.liveness.as_ref()).await
        {
            Ok(Liveness::Active) => observation.liveness = "active",
            Ok(Liveness::Dead { .. }) => observation.liveness = "dead",
            Ok(Liveness::Recycled { observed_start, .. }) => {
                observation.liveness = "recycled";
                observation.observed_start = Some(observed_start);
            }
            Err(error) => observation.error = Some(error.to_string()),
        },
        None => observation.error = Some("process identity unavailable".to_string()),
    }
    if let Some(recorded) = observation.pane {
        match state.services.tmux.list_panes().await {
            Ok(panes) => {
                observation.pane_present = Some(panes.iter().any(|pane| pane.id == recorded))
            }
            Err(error) => {
                observation.pane_present = None;
                let message = observation.error.get_or_insert_with(String::new);
                if !message.is_empty() {
                    message.push_str("; ");
                }
                message.push_str(&error.to_string());
            }
        }
    }
    observation
}

fn live_refusal(seat: &SeatId, observation: &Observation<'_>, reason: &str) -> Response {
    let override_command = format!("pij-rs revive {seat} --assume-dead --evidence \"<text>\"");
    let mut answer: Envelope<Value> = Envelope::refused(
        COMMAND,
        ErrorKind::Refused,
        format!(
            "E-RS-REVIVE-LIVE seat `{seat}` observation {}: {reason}. For recycled/unknown processes with an absent pane, the recorded parent (or prime for a parentless seat) may use `{override_command}`; active processes and present or unverifiable panes cannot be overridden.",
            observation.liveness
        ),
    );
    answer.details = Some(json!({
        "code":"E-RS-REVIVE-LIVE", "seat":seat, "observation":observation,
        "override_command":override_command,
    }));
    envelope(StatusCode::CONFLICT, &answer)
}

fn argument_failure(reason: String) -> Response {
    let mut answer: Envelope<Value> = Envelope::refused(COMMAND, ErrorKind::Refused, reason);
    answer.details = Some(json!({"code":"E-RS-ARG"}));
    envelope(StatusCode::BAD_REQUEST, &answer)
}

/// Which conversation the relaunch resumes, or why it must not launch at all.
async fn resume_decision(
    state: &AppState,
    prior: &SeatDescriptor,
    fresh: bool,
) -> Result<Option<String>, Box<Response>> {
    if fresh {
        return Ok(None);
    }
    let Some(session) = prior.harness_session.clone() else {
        return Err(Box::new(argument_failure(format!(
            "seat `{}` records no conversation to resume; `pij-rs revive {} --fresh` launches a new, blank one",
            prior.id, prior.id
        ))));
    };
    if let Some(pane) = conversation_live_elsewhere(state, prior, &session).await {
        let mut answer: Envelope<Value> = Envelope::refused(
            COMMAND,
            ErrorKind::Refused,
            format!(
                "E-RS-REVIVE-CONVERSATION-LIVE conversation `{session}` of `{}` is already running in pane {pane} — adopt there instead (`pij-rs adopt {pane} --harness {}`); relaunching it would fork the conversation",
                prior.id, prior.harness
            ),
        );
        answer.details = Some(json!({
            "code": "E-RS-REVIVE-CONVERSATION-LIVE", "seat": prior.id,
            "harness_session": session, "pane": pane,
        }));
        return Err(Box::new(envelope(StatusCode::CONFLICT, &answer)));
    }
    Ok(Some(session))
}

/// The pane where `session` is already running in some other process, if any.
///
/// Two observations, either sufficient: another seat holding the conversation
/// whose process is alive, or (Claude) a live process's own session record
/// under `<claude home>/sessions/<pid>.json`, the hand-resumed-but-unregistered
/// case the 2026-09-27 reboot produced. The record counts only when its pid's
/// observed start matches the start it recorded.
///
/// Revive's OWN rule, deliberately not the double-seat helper's (plan 174
/// non-goal, review F001): any row, tombstoned included, whose process is
/// observed `Active`. A tombstoned holder that still runs blocks a relaunch,
/// and a failed probe does not. `revive_conversation_guard_keeps_its_original_rule`
/// pins both.
async fn conversation_live_elsewhere(
    state: &AppState,
    prior: &SeatDescriptor,
    session: &str,
) -> Option<String> {
    let seats = state
        .services
        .registry
        .list(pij_core::ports::SeatFilter::default())
        .await
        .ok()?;
    for seat in seats.iter().filter(|seat| {
        seat.id != prior.id
            && seat.harness == prior.harness
            && seat.harness_session.as_deref() == Some(session)
    }) {
        if let Some(proc) = seat.proc
            && matches!(
                pij_core::liveness::alive(proc, state.services.liveness.as_ref()).await,
                Ok(Liveness::Active)
            )
        {
            return Some(seat.pane.clone().unwrap_or_else(|| "none".to_string()));
        }
    }
    if prior.harness != pij_core::model::Harness::Claude {
        return None;
    }
    let offset = pij_harnesses::proc::local_utc_offset_minutes().ok()?;
    for record in pij_harnesses::proc::claude_session_records(&state.services.claude_homes)
        .into_iter()
        .filter(|record| record.session_id == session)
    {
        let Ok(Some(observed)) = state.services.liveness.proc_start(record.pid).await else {
            continue;
        };
        if pij_harnesses::proc::process_start_matches_utc_record(
            &record.proc_start,
            observed,
            offset,
        )
        .unwrap_or(false)
        {
            return Some(record.pane().map_or_else(
                || format!("(pid {}, no tmux pane)", record.pid),
                str::to_string,
            ));
        }
    }
    None
}

/// F200: how long a dead seat's pane may take to close before the revive
/// decides anyway, and how often the panes are read meanwhile.
const PANE_CLOSE_BOUND: std::time::Duration = std::time::Duration::from_secs(5);
const PANE_CLOSE_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// F200: an OMP seat that quits cleanly is dead a second or two before tmux
/// closes its pane, and the revive refused (`E-RS-REVIVE-LIVE`) until it did.
/// Liveness `dead` decides a revive (the policy); a present pane vetoes it
/// (the brake), unchanged. This only waits for the brake's input to settle:
/// while the live seat's pane is listed and its process is dead, the panes are
/// read again every [`PANE_CLOSE_POLL`] until [`PANE_CLOSE_BOUND`] has passed.
/// Every pane read is waited for only until that same deadline, so a slow read
/// never stretches the wait. It decides nothing and runs before the spawn
/// lock, so no other spawn waits on it; the locked observation after it
/// decides as before. Every pane read here goes through the live tmux control
/// client or not at all (no start, no fork, F114): with no live client, a
/// failed read or a read past the deadline, the wait ends and the locked
/// observation decides as it did before. At most 21 pane reads and one
/// liveness read per revive, only on this path; no launch.
async fn wait_for_dead_pane_to_close(state: &AppState, seat: &SeatId) {
    let Ok(Some(seat)) = state.services.registry.get(seat).await else {
        return;
    };
    if seat.tombstoned_at.is_some() {
        return;
    }
    let (Some(pane), Some(proc)) = (seat.pane.as_deref(), seat.proc) else {
        return;
    };
    let deadline = tokio::time::Instant::now() + PANE_CLOSE_BOUND;
    if !pane_listed_without_launch(state, pane, deadline).await {
        return;
    }
    if !matches!(
        pij_core::liveness::alive(proc, state.services.liveness.as_ref()).await,
        Ok(Liveness::Dead { .. })
    ) {
        return;
    }
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return;
        }
        {
            let _held = super::route_counts::HeldSpan::start();
            tokio::time::sleep(PANE_CLOSE_POLL.min(remaining)).await;
        }
        if !pane_listed_without_launch(state, pane, deadline).await {
            return;
        }
    }
}

/// Whether tmux lists `pane`, asked of the live control client only. No live
/// client, a failed read, or no answer by `deadline` answers `false` (pane
/// state unknown): the caller stops waiting and the locked observation decides
/// as before. The control client's reply wait blocks its thread, so the read
/// runs on a blocking-pool thread and the caller stops waiting for it at the
/// deadline; it never holds a runtime worker or the caller.
///
/// R275-FU-01: the deadline bounds the caller, not the worker. A started
/// blocking task cannot be cancelled: its reply wait ends at the client's 3 s
/// reply timeout, but the state-lock acquisition, the pipe write and any
/// control-client child reaping around it are outside that bound, so under a
/// stuck control path an abandoned worker can outlive the deadline, and
/// repeated calls can leave one such worker each.
async fn pane_listed_without_launch(
    state: &AppState,
    pane: &str,
    deadline: tokio::time::Instant,
) -> bool {
    let tmux = Arc::clone(&state.services.tmux);
    let runtime = tokio::runtime::Handle::current();
    let read = tokio::task::spawn_blocking(move || {
        runtime.block_on(async move { tmux.list_panes_without_launch().await })
    });
    matches!(
        tokio::time::timeout_at(deadline, read).await,
        Ok(Ok(Ok(Some(panes)))) if panes.iter().any(|listed| listed.id == pane)
    )
}

pub(super) async fn revive_seat(
    State(state): State<AppState>,
    body: std::result::Result<Json<ReviveRequest>, JsonRejection>,
) -> Response {
    let request = match body {
        Ok(Json(request)) => request,
        Err(error) => return argument_failure(error.body_text()),
    };
    if request.assume_dead
        && request
            .evidence
            .as_deref()
            .is_none_or(|text| text.trim().is_empty())
    {
        return argument_failure(
            "--assume-dead requires nonempty --evidence \"<text>\"".to_string(),
        );
    }
    if !request.assume_dead && request.evidence.is_some() {
        return argument_failure("--evidence requires --assume-dead".to_string());
    }
    if request.cheap && request.model.is_some() {
        return argument_failure(format!(
            "--cheap relaunches on {CHEAP_MODEL}; it takes no --model"
        ));
    }
    if request.cheap && request.fresh {
        return argument_failure(
            "--cheap compacts the recorded conversation; --fresh has none".to_string(),
        );
    }
    if [request.plain, request.ask, request.cheap]
        .iter()
        .filter(|chosen| **chosen)
        .count()
        > 1
    {
        return argument_failure("choose one of --plain, --ask and --cheap".to_string());
    }
    if (request.plain || request.ask) && (request.model.is_some() || request.fresh) {
        return argument_failure(
            "--plain and --ask choose the model for a resumed conversation; they take no --model or --fresh".to_string(),
        );
    }

    // F276: from here this seat is being revived, so a sweep retiring
    // long-dead seats' queued work spares it, even while this request only
    // waits for its pane or for the spawn lock. Once the lock is held, the
    // intent goes into the hold, which the launch task owns until the row is
    // written or the launch fails: cancelling this request never ends it
    // early (B332-01).
    let reviving = state.services.spawn_waits.reviving(&request.id);
    // F200: a seat that quit cleanly is dead before its pane closes. Wait,
    // bounded and outside the spawn lock, for that pane to go; then the
    // locked check below observes and decides exactly as before.
    wait_for_dead_pane_to_close(&state, &request.id).await;
    // No pre-lock registry read decides anything: a second revive must observe
    // the new incarnation, not the same dead predecessor that the first
    // request is about to replace.
    let mut spawn_guard = state.services.spawn_waits.hold().await;
    spawn_guard.carry(reviving);
    let prior = match state.services.registry.get(&request.id).await {
        Ok(Some(prior)) => prior,
        Ok(None) => {
            return envelope(
                StatusCode::NOT_FOUND,
                &Envelope::<Value>::refused(
                    COMMAND,
                    ErrorKind::NotFound,
                    format!(
                        "seat `{}` does not exist — revive requires an existing id",
                        request.id
                    ),
                ),
            );
        }
        Err(error) => return internal(COMMAND, error),
    };
    // A human seat has no harness to relaunch: its person re-adopts.
    if !prior.harness.is_agent() {
        let mut answer: Envelope<Value> = Envelope::refused(
            COMMAND,
            ErrorKind::Refused,
            format!(
                "{REVIVE_HUMAN} seat `{}` is a human seat: there is no harness to relaunch. \
                 Its person runs `pij adopt --human` in their own tmux pane instead",
                prior.id
            ),
        );
        answer.details = Some(json!({"code": REVIVE_HUMAN, "seat": prior.id}));
        return envelope(StatusCode::CONFLICT, &answer);
    }
    // F267 step 2: a revive holds the spawn lock from here, so it names
    // itself for a stop that gives up on it (its folder only if printable).
    spawn_guard.name(if pij_core::admission::printable_path(&prior.folder) {
        format!("a revive of {} (folder {})", prior.id, prior.folder)
    } else {
        format!("a revive of {}", prior.id)
    });
    // Plan 225b: a Claude seat resuming its conversation on its recorded model
    // needs a warm cache, or a human's choice. Non-Claude seats, `--fresh` and
    // an explicit `--model` are as before.
    let claude = prior.harness == pij_core::model::Harness::Claude;
    let choosing = request.ask || request.cheap;
    if choosing || (claude && !request.plain && !request.fresh && request.model.is_none()) {
        let now = match system_time_ms() {
            Ok(now) => now,
            Err(error) => return internal(COMMAND, error),
        };
        let cache = super::cold_wake::known_cache(&state, &prior, now).await;
        if choosing {
            let flag = if request.ask { "--ask" } else { "--cheap" };
            if let Some(reason) = cheap_refusal(&prior, flag, cache) {
                let mut answer: Envelope<Value> =
                    Envelope::refused(COMMAND, ErrorKind::Refused, reason);
                answer.details = Some(json!({"code":"E-RS-REVIVE-CHEAP", "seat":prior.id}));
                return envelope(StatusCode::CONFLICT, &answer);
            }
        } else if let Some(refusal) = cold_refusal(&prior, cache) {
            return refusal;
        }
    }
    // F280: a seat launched with an alt relaunches with it, read from the
    // file now so edits apply. An alt since removed (or an unreadable file)
    // refuses here, before any write, never falling back to the default.
    if let Some(alt) = &prior.alt
        && let Err(refusal) = pij_harnesses::alts::resolve(
            &state.services.harness_alts,
            pij_harnesses::alts::home().as_deref(),
            prior.harness,
            &alt.name,
        )
    {
        return super::alt_refused(COMMAND, &refusal);
    }
    // `--cheap` returns to the seat's recorded model, whatever it is.
    let return_model = if request.cheap {
        match prior.model.clone() {
            Some(model) if crate::cheap_return::is_model_id(&model) => Some(model),
            Some(_) => {
                return argument_failure(format!(
                    "seat `{}` records a model that is not a model id pij types; use --ask or --plain",
                    prior.id
                ));
            }
            None => {
                return argument_failure(format!(
                    "seat `{}` records no model to return to; use --ask or --plain",
                    prior.id
                ));
            }
        }
    } else {
        None
    };
    // A launch on another model never changes the user's default (plan 225b):
    // snapshot before any write, and refuse rather than switch unprotected.
    let saved_models = if request.ask || request.cheap {
        match pij_harnesses::save_claude_models(&pij_harnesses::claude_homes()) {
            Ok(saved) => Some(saved),
            Err(why) => {
                let mut answer: Envelope<Value> = Envelope::refused(
                    COMMAND,
                    ErrorKind::Refused,
                    format!(
                        "E-RS-REVIVE-SETTINGS seat `{}`: the Claude settings snapshot failed ({why}), so nothing was switched; fix the file, or use --plain",
                        prior.id
                    ),
                );
                answer.details = Some(json!({"code":"E-RS-REVIVE-SETTINGS", "seat":prior.id}));
                return envelope(StatusCode::CONFLICT, &answer);
            }
        }
    } else {
        None
    };
    // Plan 156 rule 3: revive resumes the recorded conversation. Decided after
    // the liveness refusals and before any write, so every refusal leaves the
    // seat exactly as it was.
    let resume;
    let receipt = if prior.tombstoned_at.is_some() {
        resume = match resume_decision(&state, &prior, request.fresh).await {
            Ok(resume) => resume,
            Err(refusal) => return *refusal,
        };
        match tombstone_receipt(state.services.spine.as_ref(), &prior.id, None, Some(&prior)).await
        {
            Ok(Some(receipt)) => Receipt {
                seq: Some(receipt.seq),
                assumed_dead_seq: None,
                legacy_tombstone_seq: None,
                compact_msg_id: None,
                return_model: None,
            },
            Ok(None) => {
                // A registry tombstone is sufficient even when an older native
                // retirement never published its own seat.tombstone event.
                let at = match system_time_ms() {
                    Ok(at) => at,
                    Err(error) => return internal(COMMAND, error),
                };
                let seq = match state
                    .services
                    .event_bus
                    .publish(Event {
                        seq: None,
                        v: wire::EVENT_VERSION,
                        at,
                        kind: "revive.legacy-tombstone".to_string(),
                        seat: Some(prior.id.clone()),
                        payload: json!({
                            "tombstoned_at": prior.tombstoned_at,
                            "reason": prior.tombstone_reason,
                        })
                        .to_string(),
                    })
                    .await
                {
                    Ok(seq) => seq,
                    Err(error) => return internal(COMMAND, error),
                };
                Receipt {
                    seq: None,
                    assumed_dead_seq: None,
                    legacy_tombstone_seq: Some(seq),
                    compact_msg_id: None,
                    return_model: None,
                }
            }
            Err(error) => return internal(COMMAND, error),
        }
    } else {
        let observation = observe(&state, &prior).await;
        if observation.liveness == "active" || observation.pane_present != Some(false) {
            return live_refusal(
                &prior.id,
                &observation,
                "the two-witness safety check does not establish death",
            );
        }
        let actor = if observation.liveness == "dead" {
            None
        } else {
            if !request.assume_dead {
                return live_refusal(
                    &prior.id,
                    &observation,
                    "explicit assumption and evidence are required",
                );
            }
            let actor = match resolve_seat(
                &state,
                COMMAND,
                request.caller.session_id,
                request.caller.pane,
            )
            .await
            {
                Resolved::Seat(actor, _) => actor,
                Resolved::Refusal(response) if response.status().is_server_error() => {
                    return response;
                }
                Resolved::Refusal(_) => {
                    return live_refusal(
                        &prior.id,
                        &observation,
                        "caller identity could not be resolved",
                    );
                }
            };
            let authorized = match prior.parent.as_ref() {
                Some(parent) => parent == &actor.id,
                None => match state.services.roles.read_role(&actor.id).await {
                    Ok(role) => role.as_deref() == Some("prime"),
                    Err(error) => return internal(COMMAND, error),
                },
            };
            if !authorized {
                return live_refusal(
                    &prior.id,
                    &observation,
                    "caller is not the recorded parent or an authoritative prime for a parentless seat",
                );
            }
            Some(actor.id)
        };
        resume = match resume_decision(&state, &prior, request.fresh).await {
            Ok(resume) => resume,
            Err(refusal) => return *refusal,
        };
        let reason = if actor.is_some() {
            "revive-assumed-dead"
        } else {
            "revive-observed-dead"
        };
        // Persist the caller's assumption before retiring anything. If the CAS
        // later refuses, this remains an audit of the attempt, not a death claim.
        let assumed_dead_seq = if let Some(actor) = actor {
            let at = match system_time_ms() {
                Ok(at) => at,
                Err(error) => return internal(COMMAND, error),
            };
            match state
                .services
                .event_bus
                .publish(Event {
                    seq: None,
                    v: wire::EVENT_VERSION,
                    at,
                    kind: "revive.assumed-dead".to_string(),
                    seat: Some(prior.id.clone()),
                    payload: json!({
                        "caller":actor, "evidence":request.evidence,
                        "observation":observation,
                    })
                    .to_string(),
                })
                .await
            {
                Ok(seq) => Some(seq),
                Err(error) => return internal(COMMAND, error),
            }
        } else {
            None
        };
        let seq = match state
            .services
            .registry
            .tombstone_if_unchanged(prior.clone(), reason.to_string())
            .await
        {
            Ok(seq) => seq,
            Err(error) => return runtime_failure(COMMAND, error),
        };
        Receipt {
            seq: Some(seq),
            assumed_dead_seq,
            legacy_tombstone_seq: None,
            compact_msg_id: None,
            return_model: None,
        }
    };

    let pending = return_model.map(|model| crate::cheap_return::Return {
        seat: prior.id.clone(),
        compact_msg_id: state.services.delivery.next_message_id(),
        model,
        homes: pij_harnesses::claude_homes(),
    });
    let mut receipt = receipt;
    if let Some(pending) = &pending {
        receipt.compact_msg_id = Some(pending.compact_msg_id.clone());
        receipt.return_model = Some(pending.model.clone());
    }
    // Preserve durable launch intent, not old process/port ownership. The existing
    // launch path still owns post-mortem publication and pane rollback on failure.
    // Reviving an existing seat is an explicit operator override of retirement.
    let spawn_request = SpawnRequest {
        id: Some(prior.id),
        harness: prior.harness,
        allow_retired: true,
        executable: None,
        model: if request.ask || request.cheap {
            Some(CHEAP_MODEL.to_string())
        } else {
            request.model.or(prior.model)
        },
        effort: prior.effort,
        cwd: prior.folder,
        session: request.session,
        caller_pane: request.caller_pane,
        name: request.name,
        parent: prior.parent,
        accept_inbound: prior.cross_session_inbound_accept == Some(true),
        wait_seconds: None,
        // `--cheap` waits for the seat to register on Sonnet (the launch's
        // model check), so the caller's compact lands on a running seat.
        no_wait: !request.cheap,
        resume,
        role: None,
        caller: None,
        no_cache_proxy: false,
        trust_folder: false,
        spawn_id: None,
        alt: prior.alt.map(|alt| alt.name),
        as_role: None,
    };
    let seat = spawn_request.id.clone();
    let response = launch_seat_locked(
        &state,
        spawn_request,
        ExistingSeatPolicy {
            allow_absent: false,
        },
        COMMAND,
        spawn_guard,
        Some(receipt),
    )
    .await;
    // Put back on every path; a failure is loud in the result (review of #215).
    let response = match &saved_models {
        Some(saved) => with_settings(response, &pij_harnesses::restore_claude_models(saved)).await,
        None => response,
    };
    if response.status().is_success()
        && let Some(pending) = pending
    {
        crate::cheap_return::arm(
            &state.services,
            pending,
            crate::cheap_return::Timing::default(),
        );
    }
    if response.status().is_success()
        && let Some(seat) = seat
    {
        // Held for the revived seat's first turn (plan 202).
        super::routes::deliver(
            &state.services,
            &seat,
            None,
            super::routes::Trigger::Revive,
            None,
        )
        .await;
        // F193: its roles' requests queued while it was gone come back to it.
        crate::delivery::role_send::drain_returned(&state.services, &seat);
    }
    response
}
