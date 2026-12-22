//! The HTTP side of `pij send role:<id>` (plan 199): `/v1/send` and the shim
//! both call [`route`] before their own seat path, so a role send is resolved,
//! refused, queued or delivered in one place.

use axum::http::StatusCode;
use axum::response::Response;
use pij_core::model::{DeliveryOutcome, Destination, Envelope, ErrorKind, Msg, SeatId};
use serde_json::{Value, json};

use super::identity::CallerContext;
use super::{AppState, cold_wake, envelope, fyi, send_failure, system_time_ms};
use crate::community::Refusal;
use crate::delivery::role_send::{
    self, E_ROLE_ADDRESS, RoleAddress, RoleOptions, RoleSend, Routed, replay_receipt, request_json,
};
use pij_store::{ReplyMode, RequestState, RoleRequest, SqliteOrchestration};

/// One send as either surface parsed it.
pub(crate) struct RoleSendCall<'a> {
    pub(crate) command: &'a str,
    pub(crate) from: &'a SeatId,
    pub(crate) to: &'a Destination,
    pub(crate) body: &'a str,
    pub(crate) msg_id: &'a str,
    pub(crate) in_reply_to: Option<&'a str>,
    pub(crate) fyi: bool,
    pub(crate) control: bool,
    pub(crate) force: bool,
    pub(crate) reason: Option<&'a str>,
    pub(crate) forwarded: bool,
    pub(crate) project: Option<String>,
    pub(crate) options: RoleOptions,
    pub(crate) caller: Option<&'a CallerContext>,
}

/// Marks a role send's answer as accepted: queued for the role, delivered to
/// its holder, or a replay of a request that was. A refusal, or a holder's
/// refused receipt (which is still HTTP 200), carries no mark, so it never
/// answers the request it replies to (review of #152, F002).
#[derive(Clone, Copy, Debug)]
pub(crate) struct RoleSendAccepted;

/// Whether `response` is an accepted role send (see [`RoleSendAccepted`]).
pub(crate) fn accepted(response: &Response) -> bool {
    response.extensions().get::<RoleSendAccepted>().is_some()
}

fn mark_accepted(mut response: Response) -> Response {
    response.extensions_mut().insert(RoleSendAccepted);
    response
}

/// `None` when this is an ordinary send to a seat: the caller carries on.
/// Otherwise the whole answer: a refusal, a queued request, or the holder's
/// receipt with the request on it.
pub(crate) async fn route(state: &AppState, call: RoleSendCall<'_>) -> Option<Response> {
    match check(
        call.to,
        call.control,
        call.forwarded,
        call.project.as_deref(),
        &call.options,
    ) {
        Ok(None) => None,
        Err(refusal) => Some(refused(call.command, &refusal)),
        Ok(Some(address)) => Some(send(state, call, address).await),
    }
}

/// The address rules that need no state: `Ok(None)` for a seat send that
/// may go on, `Ok(Some(address))` for a role send, or the refusal. Pure, so
/// the turn-end preflight (plan 226) runs it on every block line too.
pub(crate) fn check(
    to: &Destination,
    control: bool,
    forwarded: bool,
    project: Option<&str>,
    options: &RoleOptions,
) -> Result<Option<RoleAddress>, Refusal> {
    let Some(address) = RoleAddress::parse(to.seat.as_str()) else {
        options.refuse_on_seat_send()?;
        if project.is_some() {
            return Err(Refusal::new(
                role_send::E_ROLE_ONLY,
                "--project names the directory for a send to role:<id>; a send to a seat has none",
            ));
        }
        return Ok(None);
    };
    let address = address?;
    if to.machine.is_some() || forwarded {
        return Err(Refusal::new(
            E_ROLE_ADDRESS,
            format!(
                "{} is resolved by this machine's directory and is never forwarded; send to the remote seat instead",
                address.display()
            ),
        ));
    }
    if control {
        return Err(Refusal::new(
            E_ROLE_ADDRESS,
            "a control goes to a seat, not to a role",
        ));
    }
    Ok(Some(address))
}

/// A role send's `--reply` and `--limit` values, read as delivery reads them,
/// for the turn-end preflight (plan 226): delivery reads them only after
/// resolving the role, by which point a block's earlier lines have run.
pub(crate) fn check_values(options: &RoleOptions) -> Result<(), Refusal> {
    if let Some(text) = options.reply.as_deref()
        && ReplyMode::parse(text).is_none()
    {
        return Err(Refusal::new(
            "E-RS-ARG",
            format!("--reply takes wake, fyi or none, not `{text}`"),
        ));
    }
    if let Some(text) = options.limit.as_deref() {
        super::background::parse_duration_ms(text, "--limit")
            .map_err(|message| Refusal::new("E-RS-ARG", message))?;
    }
    Ok(())
}

/// How a send to `role:<id>` names a project. The native `pij_send` tools have
/// no project field: they send the seat's folder, so their only other way is
/// the CLI's `--project`.
pub const ROLE_SEND_PROJECT_ROUTE: &str = "name one with `pij send <to> --project <slug>` \
     from the shell (a native pij_send finds it from the seat's folder, so start the seat in the \
     project's repo)";

async fn renamed_refusal(store: &SqliteOrchestration, project: &str) -> Option<Refusal> {
    let current = store.renamed_project(project).await.ok().flatten()?;
    Some(
        Refusal::new(
            "E-RS-PROJECT-RENAMED",
            format!("project {project:?} was renamed to {current:?}"),
        )
        .with_next(format!(
            "Retry the send against {}",
            pij_core::directory::shell_word(&current)
        )),
    )
}

async fn send(state: &AppState, call: RoleSendCall<'_>, address: RoleAddress) -> Response {
    let command = call.command;
    let caller = call.caller.cloned().unwrap_or_default();
    let (project, repo) = match super::directory::project_and_repo_routed(
        state,
        &caller,
        call.project.clone(),
        ROLE_SEND_PROJECT_ROUTE,
    )
    .await
    {
        Ok(found) => found,
        Err(refusal) => return refused(command, &refusal),
    };
    let now_ms = match system_time_ms() {
        Ok(now) => now,
        Err(error) => return send_failure(command, error),
    };
    let routed = role_send::route(
        &state.services,
        RoleSend {
            from: call.from.clone(),
            address,
            project: project.clone(),
            repo,
            body: call.body.to_string(),
            msg_id: call.msg_id.to_string(),
            in_reply_to: call.in_reply_to.map(str::to_string),
            fyi: call.fyi,
            options: call.options.clone(),
        },
        now_ms,
    )
    .await;
    let store = state.services.governance.store().clone();
    match routed {
        Err(refusal) => {
            if let Some(renamed) = renamed_refusal(&store, &project).await {
                refused(command, &renamed)
            } else {
                refused(command, &refusal)
            }
        }
        Ok(Routed::Queued {
            receipt,
            request,
            woke,
        }) => {
            let mut data = serde_json::to_value(&receipt).unwrap_or(Value::Null);
            data["request"] = request_json(&request);
            data["woke"] = woke;
            mark_accepted(envelope(StatusCode::OK, &Envelope::ok(command, data)))
        }
        Ok(Routed::Replay { request }) => mark_accepted(replay_response(command, &request, now_ms)),
        Ok(Routed::Holder {
            seat,
            body,
            mut request,
            recorded,
            gate,
        }) => {
            // Persist before dispatch: the claim names the holder, so a retry
            // after a rotation resumes to it instead of resolving another. The
            // role's gate goes with the write and is released once the
            // `delivering` row is in, which a retire then waits on.
            if !recorded && let Err(error) = store.record_role_request_keeping(&request, gate).await
            {
                return match store.role_request(&request.id).await {
                    Ok(Some(existing)) if existing.state != RequestState::Delivering => {
                        mark_accepted(replay_response(command, &existing, now_ms))
                    }
                    _ => match renamed_refusal(&store, &project).await {
                        Some(refusal) => refused(command, &refusal),
                        None => send_failure(command, error),
                    },
                };
            }
            let msg = Msg {
                from: call.from.clone(),
                from_machine: None,
                to: seat.clone(),
                body,
                msg_id: call.msg_id.to_string(),
                in_reply_to: call.in_reply_to.map(str::to_string),
                command: None,
            };
            let delivered = if call.fyi {
                let warning = pij_core::fyi::hold_warning(call.body);
                match state.services.delivery.hold_fyi(msg).await {
                    Ok(mut receipt) => {
                        fyi::after_hold(state, &seat, warning, &mut receipt).await;
                        Ok(receipt)
                    }
                    Err(error) => Err(error),
                }
            } else {
                let cold_check = match cold_wake::guard(
                    state,
                    command,
                    call.from,
                    &seat,
                    call.msg_id,
                    cold_wake::Override {
                        force: call.force,
                        reason: call.reason,
                        from_machine: None,
                    },
                )
                .await
                {
                    Ok(label) => label,
                    Err(response) => {
                        abandon(&store, &request).await;
                        return *response;
                    }
                };
                state
                    .services
                    .delivery
                    .accept(msg)
                    .await
                    .map(|mut receipt| {
                        receipt.cold_check = cold_check;
                        receipt
                    })
            };
            let mut receipt = match delivered {
                Ok(receipt) => receipt,
                Err(error) => {
                    abandon(&store, &request).await;
                    return send_failure(command, error);
                }
            };
            if !call.fyi {
                super::note_turn_wait(state, &seat, &mut receipt).await;
            }
            let mut data = serde_json::to_value(&receipt).unwrap_or(Value::Null);
            if matches!(receipt.outcome, DeliveryOutcome::Refused { .. }) {
                abandon(&store, &request).await;
                data["request"] = request_json(&request);
                data["request_warning"] =
                    json!("the holder refused the delivery; no request was kept");
                return envelope(StatusCode::OK, &Envelope::ok(command, data));
            }
            match store
                .mark_role_request_delivered(&request.id, seat.as_str(), now_ms)
                .await
            {
                Ok(_) => {
                    request.state = RequestState::Delivered;
                    request.delivered_at = Some(now_ms);
                }
                Err(cause) => data["request_warning"] = json!(cause.to_string()),
            }
            data["request"] = request_json(&request);
            mark_accepted(envelope(StatusCode::OK, &Envelope::ok(command, data)))
        }
    }
}

/// A send that did not go through keeps no request, so the sender's retry
/// resolves afresh.
async fn abandon(store: &SqliteOrchestration, request: &RoleRequest) {
    if let Some(holder) = request.holder.as_deref()
        && let Err(cause) = store.abandon_role_request(&request.id, holder).await
    {
        eprintln!("pij-rs: role request {} not abandoned: {cause}", request.id);
    }
}

/// A retry of a request already queued or delivered: the stored request, and
/// a receipt saying nothing was sent again.
fn replay_response(command: &str, request: &RoleRequest, now_ms: u64) -> Response {
    let mut data = serde_json::to_value(replay_receipt(request, now_ms)).unwrap_or(Value::Null);
    data["request"] = request_json(request);
    data["replay"] = json!(true);
    envelope(StatusCode::OK, &Envelope::ok(command, data))
}

fn refused(command: &str, refusal: &Refusal) -> Response {
    let status = match refusal.code {
        "E-RS-STORE" | crate::community::E_GOV_GIT => StatusCode::INTERNAL_SERVER_ERROR,
        "E-RS-NOT-FOUND" => StatusCode::NOT_FOUND,
        _ => StatusCode::BAD_REQUEST,
    };
    let mut body = Envelope::<Value>::refused(
        command,
        if status.is_server_error() {
            ErrorKind::Adapter
        } else {
            ErrorKind::Refused
        },
        refusal.to_string(),
    );
    body.details = Some(json!({"code": refusal.code, "next": refusal.next}));
    envelope(status, &body)
}
