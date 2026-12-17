//! Close is an owner-only tombstone. Reap is conservative stale-record repair.
//! Both native argv and typed HTTP callers enter this single semantic parser.

use axum::extract::rejection::JsonRejection;
use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::Response;
use pij_core::error::{PijError, Result};
use pij_core::model::{Envelope, ErrorKind, Liveness, SeatDescriptor, SeatId, Seq};
use pij_core::ports::{SeatFilter, Spine};
use serde::Serialize;
use serde_json::{Value, json};

use super::identity::{CallerContext, Resolved, resolve_seat};
use super::{AppState, envelope, internal, memory_turn};
use crate::reaper;

#[derive(Clone, Copy)]
enum Operation {
    Close,
    Reap,
}
impl Operation {
    fn verb(self) -> &'static str {
        match self {
            Self::Close => "close",
            Self::Reap => "reap",
        }
    }
    fn command(self) -> &'static str {
        match self {
            Self::Close => "pij close",
            Self::Reap => "pij reap",
        }
    }
}

struct Call {
    caller: CallerContext,
    attribution: Vec<SeatId>,
    seat: Option<SeatId>,
    reason: String,
    /// The closer said why (`--reason`/`--why`), rather than taking the default.
    reason_given: bool,
    dry_run: bool,
    /// `close --stop` (PRD 007 req-12).
    stop: bool,
}

fn nonempty(value: &Value, name: &str) -> std::result::Result<String, String> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{name} must be a nonempty string"))
}

fn parse(body: Value, operation: Operation) -> std::result::Result<Call, String> {
    let object = body
        .as_object()
        .ok_or("lifecycle request must be an object")?;
    for key in object.keys() {
        let allowed = matches!(key.as_str(), "argv" | "caller" | "actor")
            || match operation {
                Operation::Close => matches!(key.as_str(), "seat" | "reason" | "stop"),
                Operation::Reap => key == "dry_run",
            };
        if !allowed {
            return Err(format!("unknown {} request field: {key}", operation.verb()));
        }
    }
    let caller = object
        .get("caller")
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|error| error.to_string())?
        .unwrap_or_default();
    let mut call = Call {
        caller,
        attribution: Vec::new(),
        seat: None,
        reason: pij_core::model::OWNER_CLOSE.to_string(),
        reason_given: false,
        dry_run: false,
        stop: false,
    };
    if let Some(actor) = object.get("actor") {
        call.attribution.push(nonempty(actor, "actor")?.into());
    }
    if let Some(argv) = object.get("argv") {
        if ["seat", "reason", "dry_run", "stop"]
            .iter()
            .any(|key| object.contains_key(*key))
        {
            return Err("use typed fields or argv, not both".to_string());
        }
        let argv: Vec<String> =
            serde_json::from_value(argv.clone()).map_err(|error| error.to_string())?;
        if argv.first().map(String::as_str) != Some(operation.verb()) {
            return Err(format!("argv must begin with {}", operation.verb()));
        }
        let mut args = argv.iter().skip(1);
        let mut reason_seen = false;
        let mut actor_seen = false;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--json" => {}
                "--actor" if !actor_seen => {
                    actor_seen = true;
                    let actor = args
                        .next()
                        .filter(|text| !text.trim().is_empty() && !text.starts_with('-'))
                        .ok_or("--actor requires a seat")?;
                    call.attribution.push(actor.as_str().into());
                }
                "--reason" | "--why" if matches!(operation, Operation::Close) && !reason_seen => {
                    reason_seen = true;
                    call.reason_given = true;
                    call.reason = args
                        .next()
                        .filter(|text| !text.trim().is_empty() && !text.starts_with('-'))
                        .ok_or_else(|| format!("{arg} requires a reason"))?
                        .clone();
                }
                "--dry-run" if matches!(operation, Operation::Reap) && !call.dry_run => {
                    call.dry_run = true
                }
                "--stop" if matches!(operation, Operation::Close) && !call.stop => call.stop = true,
                value
                    if matches!(operation, Operation::Close)
                        && !value.starts_with('-')
                        && !value.trim().is_empty()
                        && call.seat.is_none() =>
                {
                    call.seat = Some(value.into())
                }
                _ => {
                    return Err(format!(
                        "unknown or repeated {} argument: {arg}",
                        operation.verb()
                    ));
                }
            }
        }
    } else {
        match operation {
            Operation::Close => {
                call.seat = object
                    .get("seat")
                    .map(|value| nonempty(value, "seat").map(SeatId::from))
                    .transpose()?;
                if let Some(reason) = object.get("reason") {
                    call.reason = nonempty(reason, "reason")?;
                    call.reason_given = true;
                }
                if let Some(stop) = object.get("stop") {
                    call.stop = stop.as_bool().ok_or("stop must be boolean")?;
                }
            }
            Operation::Reap => {
                if let Some(value) = object.get("dry_run") {
                    call.dry_run = value.as_bool().ok_or("dry_run must be boolean")?;
                }
            }
        }
    }
    if matches!(operation, Operation::Close) && call.seat.is_none() {
        return Err("close requires a seat".to_string());
    }
    Ok(call)
}

/// What closing a human seat leaves: the person's own shell, untouched.
const HUMAN_CLOSE_NOTE: &str = "pij close retires the human seat; its person's shell and pane are theirs and keep running. They re-adopt with `pij adopt --human`.";

/// A human seat closed by someone other than its person or a prime, with no `--why`.
pub const CLOSE_HUMAN_WHY: &str = "E-RS-CLOSE-HUMAN-WHY";

fn human_close_failure(command: &str, target: &SeatId) -> Response {
    let mut answer: Envelope<Value> = Envelope::refused(
        command,
        ErrorKind::Refused,
        format!(
            "{CLOSE_HUMAN_WHY}: `{target}` is a human seat (one person's window; type rule \
             `one-person`). Only its person or a prime closes it as is; say why with \
             `pij close {target} --why \"<reason>\"`"
        ),
    );
    answer.details = Some(json!({"code": CLOSE_HUMAN_WHY, "seat": target}));
    envelope(StatusCode::FORBIDDEN, &answer)
}

fn argument_failure(command: &str, reason: String) -> Response {
    let mut answer: Envelope<Value> = Envelope::refused(command, ErrorKind::Refused, reason);
    answer.details = Some(json!({"code":"E-RS-ARG"}));
    envelope(StatusCode::BAD_REQUEST, &answer)
}

fn ownership_failure(
    command: &str,
    caller: &SeatId,
    seat: &SeatId,
    parent: Option<&SeatId>,
) -> Response {
    let operation = command.strip_prefix("pij ").unwrap_or(command);
    let mut answer: Envelope<Value> = Envelope::refused(
        command,
        ErrorKind::Refused,
        format!("E-RS-OWNERSHIP {operation}: {caller} is neither {seat} nor its recorded parent"),
    );
    answer.details = Some(
        json!({"code":"E-RS-OWNERSHIP","operation":operation,"caller":caller,"seat":seat,"parent":parent}),
    );
    envelope(StatusCode::FORBIDDEN, &answer)
}

pub(super) fn runtime_failure(command: &str, error: PijError) -> Response {
    match &error {
        PijError::GovernanceRefused { code, record } => {
            let mut answer: Envelope<Value> =
                Envelope::refused(command, ErrorKind::Refused, error.to_string());
            answer.details = Some(json!({"code":code,"record":record}));
            envelope(StatusCode::CONFLICT, &answer)
        }
        PijError::NoRegistryEntry { .. } => envelope(
            StatusCode::NOT_FOUND,
            &Envelope::<Value>::refused(command, ErrorKind::Refused, error.to_string()),
        ),
        _ => internal(command, error),
    }
}

/// What a closed seat's recorded pane holds now (F175). Pane ids are reused
/// once tmux restarts, so a kill command naming the id can kill another seat:
/// only a pane still running this seat's own process gets one.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PaneNow {
    /// The seat's process is alive with its recorded start, and the pane's root
    /// process started no later than it: its own pane (the reaper's rule for a
    /// reused pane id, plan 156 rule 2).
    Own,
    /// tmux has no such pane.
    Gone,
    /// The pane runs something that isn't this seat: the live seat recorded on
    /// it, when there is one.
    Other(Option<SeatId>),
    /// It could not be checked: no recorded process, or a read failed.
    Unchecked,
}

/// The seat's recorded process, as liveness observed it.
#[derive(Clone, Copy, Debug)]
pub(super) enum SeatProcess {
    /// Alive with this recorded start.
    Alive(u64),
    /// Dead, or its pid now belongs to a later process.
    Gone,
    /// Never recorded, or the read failed.
    Unknown,
}

/// Decide [`PaneNow`] from what tmux and liveness show. `root_start` is the
/// pane's root process start (`None` when unreadable); `holder` is another
/// live seat recorded on the same pane, which always vetoes `Own`: a native
/// successor keeps its predecessor's process and pane (review of #220,
/// S220-001), and withholding the command is only ever more conservative.
pub(super) fn judge_pane(
    root_start: Option<u64>,
    process: SeatProcess,
    holder: Option<SeatId>,
) -> PaneNow {
    if holder.is_some() {
        return PaneNow::Other(holder);
    }
    match (process, root_start) {
        (SeatProcess::Alive(start), Some(root)) if root <= start => PaneNow::Own,
        (SeatProcess::Alive(_), Some(_)) | (SeatProcess::Gone, _) => PaneNow::Other(None),
        (SeatProcess::Alive(_), None) | (SeatProcess::Unknown, _) => PaneNow::Unchecked,
    }
}

/// Read what `seat`'s recorded pane holds now: one tmux read, only over an
/// already-live control client (never a start or a fork), then in-process
/// liveness and the registry.
pub(super) async fn pane_now(state: &AppState, seat: &SeatDescriptor) -> PaneNow {
    let Some(pane) = seat.pane.as_deref() else {
        return PaneNow::Unchecked;
    };
    let liveness = state.services.liveness.as_ref();
    let root_start = match state.services.tmux.pane_process_without_launch(pane).await {
        Ok(Some(Some(root))) => liveness.proc_start(root.pid).await.ok().flatten(),
        Ok(Some(None)) => return PaneNow::Gone,
        Ok(None) | Err(_) => return PaneNow::Unchecked,
    };
    let process = match seat.proc {
        Some(proc) => match pij_core::liveness::alive(proc, liveness).await {
            Ok(Liveness::Active) => SeatProcess::Alive(proc.proc_start),
            Ok(Liveness::Dead { .. } | Liveness::Recycled { .. }) => SeatProcess::Gone,
            Err(_) => SeatProcess::Unknown,
        },
        None => SeatProcess::Unknown,
    };
    let holder = state
        .services
        .registry
        .list(SeatFilter::default())
        .await
        .ok()
        .and_then(|seats| {
            seats
                .into_iter()
                .find(|other| {
                    other.id != seat.id
                        && other.tombstoned_at.is_none()
                        && other.pane.as_deref() == Some(pane)
                })
                .map(|other| other.id)
        });
    judge_pane(root_start, process, holder)
}

/// What a close leaves running (F149): it retires the seat, never its process
/// or pane. The seat can no longer register under its id; the process stays
/// until its parent kills the pane, which is named only while it is still
/// this seat's own (F175).
pub(super) fn process_note(pane: Option<&str>, now: &PaneNow) -> String {
    let Some(pane) = pane_id(pane) else {
        return "pij close retires the seat; its process keeps running. To stop it, its parent kills its pane (tmux kill-pane -t <pane>)".to_string();
    };
    match now {
        PaneNow::Own => format!(
            "pij close retires the seat; its process keeps running. To stop it, its parent runs: tmux kill-pane -t {pane}"
        ),
        PaneNow::Gone => {
            format!("pij close retires the seat. Its pane {pane} is gone: nothing to kill.")
        }
        PaneNow::Other(Some(seat)) => format!(
            "pij close retires the seat. Pane {pane} now runs {}, not this seat: nothing to kill.",
            pij_core::render::seat(seat.as_str())
        ),
        PaneNow::Other(None) => format!(
            "pij close retires the seat. Pane {pane} now runs another process, not this seat's: nothing to kill."
        ),
        PaneNow::Unchecked => format!(
            "pij close retires the seat; its process, if any, keeps running. Pane {pane} could not be checked as still this seat's, so pij names no kill command: look with `tmux list-panes -a` first."
        ),
    }
}

/// The pane a close names to kill, typed (F216): the same pane, under the same
/// rule, as [`process_note`]'s kill command.
fn pane_to_kill<'a>(pane: Option<&'a str>, now: &PaneNow) -> Option<&'a str> {
    pane_id(pane).filter(|_| matches!(now, PaneNow::Own))
}

/// A tmux pane id (`%N`), or nothing.
fn pane_id(pane: Option<&str>) -> Option<&str> {
    pane.filter(|pane| {
        pane.len() > 1
            && pane.starts_with('%')
            && pane[1..].bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// Who may close `seat` (one predicate for the close route and the close held
/// for a memory turn, review of #220 F001): the seat itself, its recorded
/// parent, or any prime (F282: [`super::role::RoleService::acts_as_prime`]),
/// recorded parent or not. A store error refuses.
pub(super) async fn may_close(state: &AppState, actor: &SeatId, seat: &SeatDescriptor) -> bool {
    actor == &seat.id
        || seat.parent.as_ref() == Some(actor)
        || state
            .services
            .roles
            .acts_as_prime(actor)
            .await
            .unwrap_or(false)
}

/// F282: one FYI to a live prior parent that a prime took or closed its seat.
/// Never fails the act: a delivery error is logged.
pub(super) async fn tell_prior_parent(
    state: &AppState,
    parent: &SeatId,
    prime: &SeatId,
    body: String,
) {
    let live = matches!(
        state.services.registry.get(parent).await,
        Ok(Some(seat)) if seat.tombstoned_at.is_none()
    );
    if !live || parent == prime {
        return;
    }
    let msg_id = state.services.delivery.next_message_id();
    if let Err(error) = state
        .services
        .delivery
        .hold_fyi(pij_core::model::Msg {
            from: prime.clone(),
            to: parent.clone(),
            body,
            msg_id,
            from_machine: None,
            in_reply_to: None,
            command: None,
        })
        .await
    {
        eprintln!("pij-rs: could not tell {parent} that {prime} acted on its seat: {error}");
    }
}

#[derive(Serialize)]
pub(super) struct CloseReceipt {
    seat: SeatId,
    tombstoned_at: u64,
    reason: String,
    pub(super) seq: Seq,
}

/// End the closed seat's role holdings (plan 195, AC4). Never fails the close:
/// a refused write leaves the ends pending, named in the receipt, for the
/// project's next directory write. A seat with no holdings costs one query.
async fn end_holdings(
    state: &AppState,
    seat: &SeatId,
    actor: &SeatId,
) -> crate::community::directory::CloseEnds {
    let repos: std::collections::BTreeMap<String, std::path::PathBuf> = state
        .services
        .governance
        .store()
        .list_projects()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|project| Some((project.slug, project.repo?.into())))
        .collect();
    state
        .services
        .directory
        .end_for_close(seat, actor, |project| repos.get(project).cloned())
        .await
}

pub(super) async fn tombstone_receipt(
    spine: &dyn Spine,
    seat: &SeatId,
    expected_seq: Option<Seq>,
    existing: Option<&SeatDescriptor>,
) -> Result<Option<CloseReceipt>> {
    let inconsistent = || PijError::Adapter {
        adapter: "lifecycle/tombstone-receipt".to_string(),
        message: format!("no matching durable tombstone event for {seat}"),
    };
    let Some(event) = spine.latest_matching(seat, &["seat.tombstone"]).await? else {
        return Ok(None);
    };
    let seq = event.seq.ok_or_else(inconsistent)?;
    let payload: Value = serde_json::from_str(&event.payload).map_err(|_| inconsistent())?;
    let reason = payload["reason"].as_str().ok_or_else(inconsistent)?;
    if expected_seq.is_some_and(|expected| expected != seq) {
        return Err(inconsistent());
    }
    if existing.is_some_and(|raw| {
        raw.tombstoned_at != Some(event.at) || raw.tombstone_reason.as_deref() != Some(reason)
    }) {
        return Ok(None);
    }
    Ok(Some(CloseReceipt {
        seat: seat.clone(),
        tombstoned_at: event.at,
        reason: reason.to_string(),
        seq,
    }))
}

pub(crate) async fn close(
    State(state): State<AppState>,
    body: std::result::Result<Json<Value>, JsonRejection>,
) -> Response {
    handle(state, body, Operation::Close).await
}

pub(crate) async fn reap(
    State(state): State<AppState>,
    body: std::result::Result<Json<Value>, JsonRejection>,
) -> Response {
    handle(state, body, Operation::Reap).await
}

async fn handle(
    state: AppState,
    body: std::result::Result<Json<Value>, JsonRejection>,
    operation: Operation,
) -> Response {
    let command = operation.command();
    let call = match body
        .map_err(|error| error.body_text())
        .and_then(|Json(body)| parse(body, operation))
    {
        Ok(call) => call,
        Err(reason) => return argument_failure(command, reason),
    };
    let actor = match resolve_seat(&state, command, call.caller.session_id, call.caller.pane).await
    {
        Resolved::Seat(seat, _) => seat,
        Resolved::Refusal(response) => return response,
    };
    if call.attribution.iter().any(|claimed| claimed != &actor.id) {
        return ownership_failure(
            command,
            &actor.id,
            call.seat.as_ref().unwrap_or(&actor.id),
            actor.parent.as_ref(),
        );
    }
    match operation {
        Operation::Reap => match reaper::reap(
            state.services.registry.as_ref(),
            state.services.liveness.as_ref(),
            state.services.tmux.as_ref(),
            call.dry_run,
        )
        .await
        {
            Ok(receipt) => envelope(StatusCode::OK, &Envelope::ok(command, receipt)),
            Err(error) => runtime_failure(command, error),
        },
        Operation::Close => {
            let Some(target) = call.seat else {
                return argument_failure(command, "close requires a seat".to_string());
            };
            let expected = match state.services.registry.get(&target).await {
                Ok(Some(expected)) => expected,
                Ok(None) => {
                    return runtime_failure(
                        command,
                        PijError::NoRegistryEntry {
                            seat: target,
                            store: "the daemon's configured registry".to_string(),
                        },
                    );
                }
                Err(error) => return runtime_failure(command, error),
            };
            if !may_close(&state, &actor.id, &expected).await {
                return ownership_failure(command, &actor.id, &target, expected.parent.as_ref());
            }
            // The human-window type's fixed `one-person` rule: a person's
            // seat is closed by that person, or a prime; anyone else (its
            // parent) says why. A BRAKE: removing it closes the same seats.
            if !expected.harness.is_agent()
                && actor.id != expected.id
                && !call.reason_given
                && !state
                    .services
                    .roles
                    .acts_as_prime(&actor.id)
                    .await
                    .unwrap_or(false)
            {
                return human_close_failure(command, &target);
            }
            // Plan 201: a role holder writes its memory before it is closed,
            // and so does a seat that released one in this context (F130). A
            // turn already pending answers first, whatever the seat's notes
            // say meanwhile (F194, #245 review).
            let live = expected.tombstoned_at.is_none();
            let pending = live
                .then(|| {
                    memory_turn::pending_answer(
                        &state,
                        command,
                        &expected,
                        memory_turn::Action::Close,
                        Some(&actor.id),
                    )
                })
                .flatten();
            // A POLICY (close --stop notice fix): `--stop` asks the memory
            // turn of a role holder only. A seat whose roles are all released
            // holds none, so it is closed and stopped at once; a plain close
            // still asks about roles released in this context.
            let turn = match &pending {
                None if live && !(call.stop && holds_no_open_role(&state, &target).await) => {
                    memory_turn::turn_for(&state, &target, memory_turn::Action::Close).await
                }
                _ => None,
            };
            // PRD 007 req-12: `--stop` needs the recorded process, still
            // running with its recorded start, and a seat warm enough to ask.
            // Review of #345, N3: a pending turn was asked for without
            // --stop, so it would close and leave the process running.
            if call.stop && pending.is_some() {
                return not_stopped(
                    command,
                    &target,
                    "a memory turn is already pending for it, asked for without --stop; run `pij close --stop` again once that turn ends",
                    Value::Null,
                );
            }
            if call.stop && !expected.harness.is_agent() {
                return not_stopped(
                    command,
                    &target,
                    "it is a human seat: its process is a person's own shell, which pij never stops",
                    Value::Null,
                );
            }
            if call.stop {
                if let Err(why) = stoppable(&state, &expected).await {
                    return not_stopped(command, &target, &why, Value::Null);
                }
                if turn.is_some()
                    && let Some(price) = cold_price(&state, &expected).await
                {
                    let why = format!("it is cold and was sent nothing: {price}");
                    let told = tell_primes(
                        &state,
                        &expected,
                        &actor.id,
                        format!(
                            "pij: pij close --stop left {} running: {why}. {}",
                            pij_core::render::seat(target.as_str()),
                            close_hint(&target)
                        ),
                    )
                    .await;
                    return not_stopped(command, &target, &why, told);
                }
            }
            // A held answer says the close leaves the process running.
            let respond = |held: Result<Value, Box<Response>>, note: String| match held {
                Ok(mut data) => {
                    data["process"] = note.into();
                    envelope(StatusCode::OK, &Envelope::ok(command, data))
                }
                Err(refusal) => *refusal,
            };
            match (pending, turn) {
                (None, None) => match close_seat(
                    &state,
                    command,
                    &actor.id,
                    target,
                    call.reason,
                    Some(expected.clone()),
                )
                .await
                {
                    Ok(data) => {
                        // Nothing to remember, or its note is written: ready.
                        let data = if call.stop {
                            with_stop(data, stop_process(&state, &expected).await)
                        } else {
                            data
                        };
                        envelope(StatusCode::OK, &Envelope::ok(command, data))
                    }
                    Err(refused) => refused.into_response(),
                },
                (Some(held), _) => {
                    let note =
                        process_note(expected.pane.as_deref(), &pane_now(&state, &expected).await);
                    respond(held, note)
                }
                (None, Some(turn)) => {
                    let note =
                        process_note(expected.pane.as_deref(), &pane_now(&state, &expected).await);
                    let held = memory_turn::hold(
                        &state,
                        command,
                        expected,
                        turn,
                        memory_turn::Then::Close {
                            actor: actor.id,
                            reason: call.reason,
                            stop: call.stop,
                        },
                    );
                    respond(held, note)
                }
            }
        }
    }
}

/// Why `close --stop` may not stop `seat`'s process: no recorded process, or
/// its pid no longer has the recorded start. Each missing fact leaves the seat
/// running (plan 245 ac-0005).
async fn stoppable(state: &AppState, seat: &SeatDescriptor) -> std::result::Result<(), String> {
    let Some(proc) = seat.proc else {
        return Err("pij recorded no process for it".to_string());
    };
    match state.services.liveness.proc_start(proc.pid).await {
        Ok(Some(start)) if start == proc.proc_start => Ok(()),
        Ok(Some(_)) => Err(format!(
            "its pid {} now belongs to another process",
            proc.pid
        )),
        Ok(None) => Err(format!("its process {} is already gone", proc.pid)),
        Err(error) => Err(format!("its process could not be read: {error}")),
    }
}

/// Whether the store says `seat` holds no open role. A read that fails says
/// it may hold one, so the memory turn is still asked.
async fn holds_no_open_role(state: &AppState, seat: &SeatId) -> bool {
    state
        .services
        .directory
        .store()
        .open_assignments(seat.as_str())
        .await
        .is_ok_and(|rows| rows.is_empty())
}

/// How to close a seat `close --stop` left open, without stopping it.
fn close_hint(seat: &SeatId) -> String {
    format!("`pij close {seat}` closes it and leaves its process")
}

/// The wake price when the cold-wake guard would refuse a normal send to
/// `seat`, else `None` (a read that fails counts as warm: the turn is asked).
async fn cold_price(state: &AppState, seat: &SeatDescriptor) -> Option<String> {
    let now = super::system_time_ms().ok()?;
    let verdict = super::cold_wake::verdict(&state.services, seat, now)
        .await
        .ok()?;
    pij_core::cold_wake::refusal(&seat.id, &verdict)
}

/// `close --stop` that stopped nothing: the seat is left open and running.
fn not_stopped(command: &str, seat: &SeatId, why: &str, told: Value) -> Response {
    let mut answer: Envelope<Value> = Envelope::refused(
        command,
        ErrorKind::Refused,
        format!(
            "{E_NOT_STOPPED}: {seat} was not stopped and stays open: {why}. `pij close {seat}` without --stop closes it and leaves its process"
        ),
    );
    answer.details =
        Some(json!({"code": E_NOT_STOPPED, "seat": seat, "why": why, "prime_told": told}));
    envelope(StatusCode::CONFLICT, &answer)
}

/// `close --stop` left the seat open and running (PRD 007 req-12).
pub const E_NOT_STOPPED: &str = "E-RS-NOT-STOPPED";

/// A close receipt with `close --stop`'s outcome, saying only what was
/// observed (ACC-CLOSE-RECEIPT, B359-R1-01). `stopped.stopped` means the
/// SIGTERM was delivered; nothing waits for the exit, so `exit_confirmed` is
/// always false. A delivered signal replaces "keeps running" with "exit not
/// confirmed", and the pane to kill stays, named conditionally. A signal not
/// delivered keeps the close's own note.
pub(super) fn with_stop(mut data: Value, mut stopped: Value) -> Value {
    if stopped["stopped"] == true {
        let pid = stopped["pid"].as_u64().map_or_else(
            || "its process".to_string(),
            |pid| format!("its process {pid}"),
        );
        let sent =
            format!("pij close retired the seat and sent SIGTERM to {pid}; exit not confirmed.");
        data["process"] = match data["kill_pane"].as_str() {
            Some(pane) => format!(
                "{sent} If it is still running in a few seconds, its parent runs: tmux kill-pane -t {pane}"
            ),
            None => format!(
                "{sent} If it is still running in a few seconds, find its pane with `tmux list-panes -a`: pij names no pane it could not check as this seat's."
            ),
        }
        .into();
    }
    if let Some(fields) = stopped.as_object_mut() {
        fields.insert("exit_confirmed".to_string(), Value::Bool(false));
    }
    data["stopped"] = stopped;
    data
}

/// SIGTERM to `seat`'s recorded process, only while its pid has the recorded
/// start (the liveness port checks again). A POLICY: the seat's ready answer
/// decided to stop it; what is sent is decided by these facts alone, never a
/// name or pattern.
pub(super) async fn stop_process(state: &AppState, seat: &SeatDescriptor) -> Value {
    let Some(proc) = seat.proc else {
        return json!({"stopped": false, "why": "pij recorded no process for it"});
    };
    match state.services.liveness.terminate(proc).await {
        Ok(true) => json!({"stopped": true, "pid": proc.pid}),
        Ok(false) => {
            json!({"stopped": false, "pid": proc.pid, "why": "its pid no longer has the recorded start time"})
        }
        Err(error) => json!({"stopped": false, "pid": proc.pid, "why": error.to_string()}),
    }
}

/// A held `close --stop` whose seat was not ready (its turn ended with no
/// note, the bound passed, or the prompt was not delivered): it is left open
/// and running, and its project's prime is told which seat and why.
pub(super) async fn not_ready(
    state: &AppState,
    seat: &SeatDescriptor,
    closer: &SeatId,
    report: &memory_turn::Report,
) -> String {
    let why = report
        .note
        .clone()
        .unwrap_or_else(|| "its turn ended with no memory note".to_string());
    let told = tell_primes(
        state,
        seat,
        closer,
        format!(
            "pij: pij close --stop left {} open and running: {why}. {}",
            pij_core::render::seat(seat.id.as_str()),
            close_hint(&seat.id)
        ),
    )
    .await;
    format!("not stopped, left open: {why} (told: {told})")
}

/// Hold one FYI for the prime of each project `seat` held a role in during
/// this context (open, or released since its last compactions: the roles its
/// memory turn names), else of the project whose repo holds its folder (when
/// its holdings can't be read), else the machine's designated prime; and one for
/// `closer`, unless it is one of those primes or the seat itself. Told even
/// when a prime ran the close: a held close answers before the outcome is
/// known. A POLICY: these facts decide who hears; nothing else is sent.
async fn tell_primes(
    state: &AppState,
    seat: &SeatDescriptor,
    closer: &SeatId,
    body: String,
) -> Value {
    let store = state.services.directory.store();
    let mut projects: Vec<String> = store
        .context_assignments(seat.id.as_str())
        .await
        .map(|context| context.rows)
        .unwrap_or_default()
        .into_iter()
        .map(|row| row.project)
        .collect();
    projects.sort();
    projects.dedup();
    if projects.is_empty() {
        projects.push(
            folder_project(state, &seat.folder)
                .await
                .unwrap_or_default(),
        );
    }
    let mut primes = Vec::new();
    for project in projects {
        primes.push(
            super::routes::tell_prime(
                &state.services,
                &project,
                &SeatId::from(pij_core::BG_ACTOR),
                body.clone(),
            )
            .await,
        );
    }
    let a_prime = primes.iter().any(|told| told["prime"] == closer.as_str());
    let closer_told = if a_prime || closer == &seat.id {
        json!({"sent": false, "reason": "the closer is told above, or is the seat"})
    } else {
        super::routes::tell_seat(&state.services, closer, body).await
    };
    json!({"primes": primes, "closer": closer_told})
}

/// The project whose repo holds `folder`, read in-process; `None` when none
/// does or the projects can't be read.
async fn folder_project(state: &AppState, folder: &str) -> Option<String> {
    if !std::path::Path::new(folder).is_absolute() {
        return None;
    }
    let projects = state
        .services
        .directory
        .store()
        .list_projects()
        .await
        .ok()?;
    super::directory::match_project(
        projects,
        std::path::Path::new(folder),
        super::directory::NAME_A_PROJECT,
    )
    .ok()
    .map(|project| project.slug)
}

/// Why a close did not land. `Changed`: the row moved between the caller's
/// read and the compare-and-set (`E-RS-INCARNATION-CHANGED`), which a held
/// close reads again and retries (F194). Both carry the refusal to answer.
pub(super) enum CloseRefused {
    Changed(Box<Response>),
    Other(Box<Response>),
}

impl CloseRefused {
    pub(super) fn into_response(self) -> Response {
        match self {
            Self::Changed(response) | Self::Other(response) => *response,
        }
    }
}

/// Tombstone `target` and end its holdings, returning the receipt data or the
/// refusal. `expected` is the row the caller checked ownership against; `None`
/// reads it again (after a memory turn).
pub(super) async fn close_seat(
    state: &AppState,
    command: &str,
    actor: &SeatId,
    target: SeatId,
    reason: String,
    expected: Option<SeatDescriptor>,
) -> std::result::Result<Value, CloseRefused> {
    let refused = |error| CloseRefused::Other(Box::new(runtime_failure(command, error)));
    // Recorded as an owner's close, so the seat's own next registration can't
    // lift it (F149).
    let reason = pij_core::model::owner_close_reason(&reason);
    let expected = match expected {
        Some(expected) => expected,
        None => match state.services.registry.get(&target).await {
            Ok(Some(expected)) => expected,
            Ok(None) => {
                return Err(refused(PijError::NoRegistryEntry {
                    seat: target,
                    store: "the daemon's configured registry".to_string(),
                }));
            }
            Err(error) => return Err(refused(error)),
        },
    };
    // A human seat's pane is a person's own terminal: pij names no kill.
    let (note, kill) = if expected.harness.is_agent() {
        let now = pane_now(state, &expected).await;
        (
            process_note(expected.pane.as_deref(), &now),
            pane_to_kill(expected.pane.as_deref(), &now).map(str::to_string),
        )
    } else {
        (HUMAN_CLOSE_NOTE.to_string(), None)
    };
    // A repeat close returns the existing owner-close. A seat retired for any
    // other reason (observed dead, reaped) is closed again as its owner's, so
    // its own session can't lift it either (F149, review of #200).
    let owner_closed = expected.tombstoned_at.is_some()
        && expected
            .tombstone_reason
            .as_deref()
            .is_some_and(pij_core::model::is_owner_close);
    // F282: a prime closing a seat it neither is nor parents writes its
    // `seat.prime-override` fact (the prime, the seat, the parent it
    // overrode) in the guarded tombstone's own transaction, so a refused
    // compare-and-set writes neither. A repeat close records nothing new.
    let prior_parent = expected.parent.clone();
    let overridden = !owner_closed && actor != &target && prior_parent.as_ref() != Some(actor);
    let receipt = if owner_closed {
        tombstone_receipt(
            state.services.spine.as_ref(),
            &target,
            None,
            Some(&expected),
        )
        .await
    } else {
        let tombstoned = if overridden {
            state
                .services
                .roles
                .close_as_prime(actor, expected, reason)
                .await
        } else {
            state
                .services
                .registry
                .tombstone_if_unchanged(expected, reason)
                .await
        };
        match tombstoned {
            Ok(seq) => {
                tombstone_receipt(state.services.spine.as_ref(), &target, Some(seq), None).await
            }
            Err(error) => Err(error),
        }
    };
    match receipt {
        Ok(Some(receipt)) => {
            let ends = end_holdings(state, &target, actor).await;
            if overridden && let Some(parent) = &prior_parent {
                tell_prior_parent(
                    state,
                    parent,
                    actor,
                    format!(
                        "pij: prime {actor} closed your seat {target}; its process and pane are left running"
                    ),
                )
                .await;
            }
            let mut data = serde_json::to_value(&receipt).unwrap_or(Value::Null);
            data["process"] = note.into();
            if let Some(pane) = kill {
                data["kill_pane"] = pane.into();
            }
            if !ends.committed.is_empty() || !ends.pending.is_empty() {
                data["directory"] = serde_json::to_value(&ends).unwrap_or(Value::Null);
            }
            Ok(data)
        }
        Ok(None) => Err(refused(PijError::Adapter {
            adapter: "lifecycle/tombstone-receipt".to_string(),
            message: format!("no matching durable tombstone event for {target}"),
        })),
        Err(error) if matches!(&error, PijError::GovernanceRefused { code, .. } if code == "E-RS-INCARNATION-CHANGED") => {
            Err(CloseRefused::Changed(Box::new(runtime_failure(
                command, error,
            ))))
        }
        Err(error) => Err(refused(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use pij_core::model::{Harness, PaneProcess, ProcIdentity};
    use pij_core::orchestration::Project;
    use pij_core::ports::Registry;
    use pij_testkit::fakes::{FakeLiveness, FakeQueue, FakeRegistry, FakeSpine, FakeTmux};

    use super::*;
    use crate::http::router_with_config;
    use crate::http::tests::{config, spawn, test_services};

    const SEAT_START: u64 = 1_000;

    fn eel() -> SeatId {
        "pij-estimated-eel".into()
    }

    #[test]
    fn only_a_pane_still_running_the_seats_process_is_its_own() {
        let alive = SeatProcess::Alive(SEAT_START);
        // The pane's root is as old as the seat's process, or older.
        assert_eq!(judge_pane(Some(SEAT_START), alive, None), PaneNow::Own);
        assert_eq!(judge_pane(Some(SEAT_START - 5), alive, None), PaneNow::Own);
        // Review of #220 (S220-001, F002): two live records on one pane, root
        // older than both, as a native successor that kept its predecessor's
        // process and pane. The other record vetoes the command.
        for root in [SEAT_START - 5, SEAT_START] {
            assert_eq!(
                judge_pane(Some(root), alive, Some(eel())),
                PaneNow::Other(Some(eel()))
            );
        }
        // F175: tmux restarted and the id came back on a later pane.
        assert_eq!(
            judge_pane(Some(SEAT_START + 60), alive, Some(eel())),
            PaneNow::Other(Some(eel()))
        );
        assert_eq!(
            judge_pane(Some(SEAT_START + 60), alive, None),
            PaneNow::Other(None)
        );
        // A dead seat has no process left to kill in any pane.
        for holder in [Some(eel()), None] {
            assert_eq!(
                judge_pane(Some(SEAT_START - 5), SeatProcess::Gone, holder.clone()),
                PaneNow::Other(holder)
            );
        }
        // What can't be observed never earns a kill command.
        assert_eq!(judge_pane(None, alive, None), PaneNow::Unchecked);
        assert_eq!(
            judge_pane(Some(SEAT_START), SeatProcess::Unknown, None),
            PaneNow::Unchecked
        );
        assert_eq!(
            judge_pane(None, SeatProcess::Unknown, Some(eel())),
            PaneNow::Other(Some(eel()))
        );
    }

    /// ACC-CLOSE-RECEIPT, B359-R1-01: a delivered SIGTERM is reported as
    /// sent with the exit not confirmed, keeping the pane to kill named
    /// conditionally; a signal not delivered keeps the close's own note.
    #[test]
    fn a_close_stop_receipt_reports_the_signal_never_a_confirmed_exit() {
        let closed = || {
            json!({
                "process": process_note(Some("%61"), &PaneNow::Own),
                "kill_pane": "%61",
            })
        };
        let sent = with_stop(closed(), json!({"stopped": true, "pid": 42}));
        let note = sent["process"].as_str().unwrap();
        assert!(!note.contains("keeps running"), "{sent}");
        assert!(
            note.contains("sent SIGTERM to its process 42; exit not confirmed"),
            "{sent}"
        );
        assert!(
            note.ends_with(
                "If it is still running in a few seconds, its parent runs: tmux kill-pane -t %61"
            ),
            "{sent}"
        );
        assert_eq!(sent["kill_pane"], "%61", "{sent}");
        assert_eq!(sent["stopped"]["stopped"], true);
        assert_eq!(sent["stopped"]["exit_confirmed"], false);

        let gone = with_stop(
            json!({"process": process_note(Some("%61"), &PaneNow::Gone)}),
            json!({"stopped": true, "pid": 42}),
        );
        let note = gone["process"].as_str().unwrap();
        assert!(note.contains("exit not confirmed"), "{gone}");
        assert!(!note.contains("kill-pane"), "{gone}");
        assert!(!note.contains("keeps running"), "{gone}");

        let left = with_stop(
            closed(),
            json!({"stopped": false, "pid": 42, "why": "its pid no longer has the recorded start time"}),
        );
        assert_eq!(left["process"], closed()["process"], "{left}");
        assert_eq!(left["kill_pane"], "%61", "{left}");
        assert_eq!(left["stopped"]["stopped"], false);
        assert_eq!(left["stopped"]["exit_confirmed"], false);
    }

    #[test]
    fn the_kill_command_is_named_only_for_the_seats_own_pane() {
        let own = process_note(Some("%61"), &PaneNow::Own);
        assert!(
            own.ends_with("its parent runs: tmux kill-pane -t %61"),
            "{own}"
        );
        for (now, says) in [
            (PaneNow::Gone, "Its pane %61 is gone: nothing to kill."),
            (
                PaneNow::Other(Some(eel())),
                "Pane %61 now runs pij-estimated-eel, not this seat: nothing to kill.",
            ),
            (
                PaneNow::Other(None),
                "Pane %61 now runs another process, not this seat's: nothing to kill.",
            ),
            (PaneNow::Unchecked, "Pane %61 could not be checked"),
        ] {
            let note = process_note(Some("%61"), &now);
            assert!(note.contains(says), "{note}");
            assert!(!note.contains("kill-pane -t %61"), "{note}");
        }
    }

    fn seat(
        id: &str,
        parent: Option<&str>,
        pane: Option<&str>,
        proc: Option<(u32, u64)>,
    ) -> SeatDescriptor {
        let mut seat = SeatDescriptor::new(id, Harness::Claude, "/abs/tree");
        seat.parent = parent.map(SeatId::from);
        seat.pane = pane.map(str::to_string);
        seat.proc = proc.map(|(pid, proc_start)| ProcIdentity { pid, proc_start });
        seat
    }

    /// A daemon with `seats`, tmux panes running `panes` (pane, root pid) and
    /// `alive` processes; `pij-prime` is the designated prime of one project.
    async fn world(
        seats: Vec<SeatDescriptor>,
        panes: &[(&str, u32)],
        alive: &[(u32, u64)],
    ) -> (SocketAddr, Arc<FakeRegistry>, tokio::task::JoinHandle<()>) {
        let registry = Arc::new(FakeRegistry::new());
        for seat in seats {
            registry.put(seat).await.expect("seed seat");
        }
        let mut services = test_services(
            registry.clone(),
            Arc::new(FakeQueue::new(1_024).expect("queue")),
            Arc::new(FakeSpine::new()),
        )
        .await;
        let mut tmux = FakeTmux::new();
        for (pane, pid) in panes {
            tmux = tmux.with_pane_process(
                pane,
                PaneProcess {
                    pid: *pid,
                    cwd: "/abs/tree".to_string(),
                },
            );
        }
        services.tmux = Arc::new(tmux);
        services.liveness = Arc::new(alive.iter().fold(
            FakeLiveness::new(),
            |fake, (pid, start)| {
                fake.with_proc(ProcIdentity {
                    pid: *pid,
                    proc_start: *start,
                })
            },
        ));
        assert!(
            services
                .governance
                .store()
                .create_project(&Project {
                    slug: "fleet".to_string(),
                    description: None,
                    repo: None,
                    plan_path: None,
                    prime_id: Some("pij-prime".into()),
                    created_by: "pij-prime".into(),
                    created_at: 1,
                })
                .await
                .expect("project")
        );
        let (addr, server) = spawn(router_with_config(services, config("key", &[]))).await;
        (addr, registry, server)
    }

    async fn close(addr: SocketAddr, caller: &str, target: &str) -> (u16, Value) {
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/v1/close"))
            .bearer_auth("key")
            .json(&json!({"seat": target, "caller": {"PIJ_SESSION_ID": caller}}))
            .send()
            .await
            .expect("close request");
        let status = response.status().as_u16();
        (status, response.json().await.expect("close envelope"))
    }

    /// The human-window `one-person` rule: a human seat is closed by its
    /// person or a prime as is; its parent must say why.
    #[tokio::test]
    async fn a_human_seat_is_closed_by_its_person_or_a_prime_or_with_a_why() {
        let human = |id: &str, pane: &str, pid: u32| {
            let mut seat = seat(id, Some("pij-parent"), Some(pane), Some((pid, 1_000)));
            seat.harness = Harness::Human;
            seat
        };
        let (addr, registry, server) = world(
            vec![
                seat("pij-parent", None, None, None),
                seat("pij-prime", None, None, None),
                human("pij-person-a", "%71", 710),
                human("pij-person-b", "%72", 720),
                human("pij-person-c", "%73", 730),
            ],
            &[("%71", 710), ("%72", 720), ("%73", 730)],
            &[(710, 1_000), (720, 1_000), (730, 1_000)],
        )
        .await;
        let (status, refused) = close(addr, "pij-parent", "pij-person-a").await;
        assert_eq!(status, 403, "{refused}");
        assert_eq!(refused["details"]["code"], CLOSE_HUMAN_WHY, "{refused}");
        let live = registry.get(&"pij-person-a".into()).await.unwrap().unwrap();
        assert!(live.tombstoned_at.is_none(), "nothing was closed");

        let response = reqwest::Client::new()
            .post(format!("http://{addr}/v1/close"))
            .bearer_auth("key")
            .json(&json!({
                "argv": ["close", "pij-person-a", "--why", "the person left for the day"],
                "caller": {"PIJ_SESSION_ID": "pij-parent"},
            }))
            .send()
            .await
            .expect("close request");
        assert_eq!(response.status().as_u16(), 200);
        let closed = registry.get(&"pij-person-a".into()).await.unwrap().unwrap();
        assert!(
            closed
                .tombstone_reason
                .as_deref()
                .is_some_and(|reason| reason.ends_with("the person left for the day")),
            "{closed:?}"
        );

        // A prime passes the rule (its close then goes through the SQL prime
        // close, which this fake registry cannot complete).
        let (_, body) = close(addr, "pij-prime", "pij-person-b").await;
        assert_ne!(body["details"]["code"], CLOSE_HUMAN_WHY, "{body}");
        // `--stop` never signals a person's shell.
        let response = reqwest::Client::new()
            .post(format!("http://{addr}/v1/close"))
            .bearer_auth("key")
            .json(&json!({
                "seat": "pij-person-c", "stop": true,
                "caller": {"PIJ_SESSION_ID": "pij-person-c"},
            }))
            .send()
            .await
            .expect("close request");
        assert_eq!(response.status().as_u16(), 409);
        let (status, body) = close(addr, "pij-person-c", "pij-person-c").await;
        assert_eq!(status, 200, "its person closes it as is: {body}");
        assert_eq!(
            body["data"].get("kill_pane"),
            None,
            "never a person's pane: {body}"
        );
        assert_eq!(body["data"]["process"], HUMAN_CLOSE_NOTE, "{body}");
        server.abort();
    }

    /// F175: tmux restarted, and %61 now runs pij-estimated-eel. Closing the
    /// dead seat that used to live there must not hand its parent a command
    /// that kills eel; closing a live seat in its own pane still names it.
    #[tokio::test]
    async fn a_reused_pane_gets_no_kill_command_and_the_seats_own_pane_does() {
        let (addr, _, server) = world(
            vec![
                seat("pij-parent", None, None, None),
                seat(
                    "pij-old",
                    Some("pij-parent"),
                    Some("%61"),
                    Some((500, SEAT_START)),
                ),
                seat("pij-estimated-eel", None, Some("%61"), Some((600, 5_000))),
                seat(
                    "pij-worker",
                    Some("pij-parent"),
                    Some("%62"),
                    Some((700, 2_000)),
                ),
                // A native successor keeps its predecessor's process and pane.
                seat(
                    "pij-predecessor",
                    Some("pij-parent"),
                    Some("%65"),
                    Some((1_100, 3_000)),
                ),
                seat("pij-successor", None, Some("%65"), Some((1_100, 3_000))),
            ],
            &[("%61", 599), ("%62", 699), ("%65", 1_099)],
            &[
                (599, 4_990),
                (600, 5_000),
                (699, 1_990),
                (700, 2_000),
                (1_099, 2_990),
                (1_100, 3_000),
            ],
        )
        .await;
        let (status, old) = close(addr, "pij-parent", "pij-old").await;
        assert_eq!(status, 200, "{old}");
        let note = old["data"]["process"].as_str().unwrap_or_default();
        assert!(
            note.contains("Pane %61 now runs pij-estimated-eel, not this seat: nothing to kill.")
                && !note.contains("kill-pane"),
            "{old}"
        );
        // F216: the typed kill pane follows the same rule as the note.
        assert_eq!(old["data"].get("kill_pane"), None, "{old}");
        // Review of #220 (S220-001, F002): the predecessor's process and root
        // pass, but the pane's live successor vetoes the command.
        let (status, predecessor) = close(addr, "pij-parent", "pij-predecessor").await;
        assert_eq!(status, 200, "{predecessor}");
        let note = predecessor["data"]["process"].as_str().unwrap_or_default();
        assert!(
            note.contains("Pane %65 now runs pij-successor, not this seat: nothing to kill.")
                && !note.contains("kill-pane"),
            "{predecessor}"
        );
        assert_eq!(predecessor["data"].get("kill_pane"), None, "{predecessor}");
        let (status, worker) = close(addr, "pij-parent", "pij-worker").await;
        assert_eq!(status, 200, "{worker}");
        assert!(
            worker["data"]["process"]
                .as_str()
                .is_some_and(|note| note.ends_with("its parent runs: tmux kill-pane -t %62")),
            "{worker}"
        );
        assert_eq!(worker["data"]["kill_pane"], "%62", "{worker}");
        server.abort();
    }

    /// F175: a seat that is neither the target nor its parent nor a prime is
    /// refused. A prime's close (F282) writes its audit fact in the tombstone's
    /// transaction, so it needs the SQLite store: it is proved on a real store
    /// in `tests/prime_override_http.rs`.
    #[tokio::test]
    async fn a_seat_that_is_not_a_prime_cannot_close_a_parentless_seat() {
        let (addr, registry, server) = world(
            vec![
                seat("pij-prime", None, None, None),
                seat("pij-outsider", None, None, None),
                seat("pij-orphan", None, Some("%63"), Some((800, 3_000))),
            ],
            &[],
            &[],
        )
        .await;
        let (status, refused) = close(addr, "pij-outsider", "pij-orphan").await;
        assert_eq!(status, 403, "{refused}");
        assert_eq!(refused["details"]["code"], "E-RS-OWNERSHIP");
        let orphan = registry.get(&"pij-orphan".into()).await.unwrap().unwrap();
        assert!(orphan.tombstoned_at.is_none());
        server.abort();
    }
}
