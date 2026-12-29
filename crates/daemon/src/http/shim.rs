//! The **shim-originated** endpoints (plan 119).
//!
//! # Why these are separate routes rather than fields on `/v1/send` and `/v1/inbox`
//!
//! The `pij` CLI's generation shim posts one body shape for every routed verb —
//! `{argv, caller}` (`adapters/generation-router.ts`, `callRs`). `/v1/send` and
//! `/v1/inbox` speak a different language: `SendRequest` wants a caller-supplied
//! `from`, and `InboxQuery` wants a caller-supplied `seat`.
//!
//! The obvious repair — add `caller` to those structs and make `from`/`seat`
//! optional — was REJECTED by the reviewer, and its reason is the one that
//! matters and is not the obvious one. **Those structs tolerate unknown fields.**
//! Measured against the live daemon on 2026-09-01:
//!
//! ```text
//! POST /v1/send {"to":…,"body":…,"msg_id":…,"caller":{"tmuxPane":"%2159"}}
//!   -> 422 "missing field `from`"        <- it failed on `from`, NOT on `caller`
//! ```
//!
//! So an older daemon handed the additive shape does not reject it. It accepts
//! the asserted `from` and **silently discards the caller evidence that exists
//! to constrain it** — the tolerance that looks like forward-compatibility is
//! exactly what makes the additive path unsafe. Overloading fails QUIETLY.
//!
//! A distinct path fails LOUDLY in the direction that matters, and gracefully in
//! the direction that does not:
//!
//! * **Daemon older than this route** — axum answers 404 with an EMPTY body,
//!   which the shim classifies as route-absence and falls back to legacy. Skew
//!   across the endpoint's birth degrades safely, by itself.
//! * **Shim newer than this daemon** — [`ShimRequest`] is
//!   `deny_unknown_fields`, so a field this version does not understand is
//!   REFUSED rather than dropped. That is the direct answer to the reviewer's
//!   third ladder-is-wrong condition: *compatibility must never let a handler
//!   accept the request while ignoring caller evidence.*
//!
//! # What the ladder does here, and what it does not
//!
//! It is **subject resolution only** — never the routing mechanism, and never an
//! authority for the act. `identity::resolve_seat` takes the pane as its
//! strictest evidence, checks it against the live roster, and refuses when a
//! pane and an asserted id DISAGREE rather than preferring the claim. Leniency
//! about ABSENT evidence is not leniency about CONTRADICTED evidence.
//!
//! # Every refusal here answers 400 with an envelope
//!
//! Never a bare 404: the shim reads "404/405 with a body that does not decode as
//! a pij envelope" as ROUTE ABSENCE and falls back to legacy. A refusal wearing
//! that shape would silently re-home the caller into the other store while every
//! surface reported success.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::response::Response;
use pij_core::model::{
    DeliveryOutcome, Destination, Envelope, Harness, Msg, Receipt, SeatDescriptor, SeatId,
};
use pij_core::ports::{AnswerFilter, SeatFilter};

use super::identity::{self, CallerContext, Resolved};
use super::{AppState, envelope, internal, refused};
use crate::delivery::{NativeInboxIdentity, human_pull, paneless_pull};

pub(crate) const SEND: &str = "pij send";
pub(crate) const INBOX: &str = "pij inbox";

pub(crate) const SESSIONS: &str = "pij sessions";

#[derive(serde::Serialize)]
struct SessionRows {
    rows: Vec<SessionRow>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionRow {
    pij_id: SeatId,
    harness: Harness,
    harness_session_id: Option<String>,
    git_common_dir: String,
    lifecycle: Option<String>,
    bound_model: Option<String>,
    spawned_by: Option<SeatId>,
    transcript_path: Option<String>,
    generation: &'static str,
}

/// Return rs seats in the frozen legacy session-row shape.
///
/// # Composition recipe
///
/// Add a GET `Endpoint::ShimSessions` row at `/v1/shim/sessions` and route it
/// directly to this handler. The TypeScript composer unions these rows with its
/// legacy rows; rs does not translate them again.
pub(crate) async fn shim_sessions(
    State(state): State<AppState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    // PRD 008 req-13: `pij sessions --history [--seat <id>] [--limit <n>]`.
    if query
        .get("history")
        .is_some_and(|history| history == "true")
    {
        let limit = match query.get("limit").map(|limit| limit.parse::<usize>()) {
            None => crate::session_history::DEFAULT_LIMIT,
            Some(Ok(limit)) if limit > 0 => limit,
            Some(_) => return refused(SESSIONS, "--limit takes a whole number above 0"),
        };
        let seats = match query.get("seat") {
            Some(seat) => vec![SeatId::from(seat.as_str())],
            None => match state.services.registry.list(SeatFilter::default()).await {
                Ok(seats) => seats
                    .into_iter()
                    .filter(|seat| seat.tombstoned_at.is_none())
                    .map(|seat| seat.id)
                    .collect(),
                Err(error) => return internal(SESSIONS, error),
            },
        };
        let mut history = Vec::new();
        for seat in seats {
            history.push(seat_history(&state, &seat, limit).await);
        }
        return envelope(
            axum::http::StatusCode::OK,
            &pij_core::model::Envelope::ok(SESSIONS, serde_json::json!({"history": history})),
        );
    }
    let seats = match state.services.registry.list(SeatFilter::default()).await {
        Ok(seats) => seats,
        Err(error) => return internal(SESSIONS, error),
    };
    let mut git_common_dirs = HashMap::new();
    let rows = seats
        .into_iter()
        .filter(|seat| seat.tombstoned_at.is_none())
        .map(|seat| {
            let git_common_dir = git_common_dirs
                .entry(seat.folder.clone())
                .or_insert_with(|| git_common_dir(Path::new(&seat.folder)))
                .clone();
            SessionRow {
                git_common_dir,
                pij_id: seat.id,
                harness: seat.harness,
                harness_session_id: seat.harness_session,
                lifecycle: None,
                bound_model: seat.model,
                spawned_by: seat.parent,
                transcript_path: None,
                generation: "rs",
            }
        })
        .collect();
    envelope(
        axum::http::StatusCode::OK,
        &pij_core::model::Envelope::ok(SESSIONS, SessionRows { rows }),
    )
}

/// One seat's sessions, newest first, at most `limit` (plan 250): one
/// indexed event-log read, then at most one capped transcript tail per
/// session listed, off the reactor.
pub(crate) async fn seat_history(
    state: &AppState,
    seat: &SeatId,
    limit: usize,
) -> serde_json::Value {
    let events = match state
        .services
        .spine
        .all_matching(seat, &crate::session_history::KINDS)
        .await
    {
        Ok(events) => events,
        Err(error) => {
            return serde_json::json!({"seat": seat, "error": error.to_string()});
        }
    };
    let mut sessions = crate::session_history::fold(&events);
    let total = sessions.len();
    sessions.reverse();
    sessions.truncate(limit);
    let shown = tokio::task::spawn_blocking(move || {
        let roots = crate::history_roots();
        sessions
            .iter()
            .map(|session| crate::session_history::shown(session, &roots))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    serde_json::json!({"seat": seat, "sessions": shown, "total": total})
}

fn git_common_dir(folder: &Path) -> String {
    crate::community::root::common_dir(folder)
        .unwrap_or_else(|| folder.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// The one body every shim-originated route accepts.
///
/// `deny_unknown_fields` is load-bearing — see the module header. It is the
/// property that makes this endpoint fail loudly where an overload would fail
/// quietly, so it is not tidy-up and must not be removed.
///
/// KNOWN RESIDUAL, stated rather than hidden: [`CallerContext`] itself stays
/// field-tolerant, because it is shared with the `/v1` identity routes and
/// giving this endpoint a private copy would be two names for one wire object —
/// the split-brain this whole generation split exists to remove. So a *newer*
/// shim that adds a field INSIDE `caller` still has it silently ignored. The
/// versioned path is the primary guarantee; this is the secondary one, and it
/// covers the outer envelope only.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShimRequest {
    /// `process.argv.slice(2)`, verbatim, exactly as the caller typed it.
    pub argv: Vec<String>,
    /// Forwarded environment. A CLAIM, never an identity: every field is checked
    /// against something the daemon can observe.
    #[serde(default)]
    pub caller: Option<CallerContext>,
    /// The literal body bytes for `pij send <id> --body-file <path|->`.
    ///
    /// Read by the CALLER and sent whole, because only the caller can read it:
    /// the path is relative to the caller's cwd, `-` is the caller's stdin, and
    /// the daemon may not share either. The body is NEVER a token this parser
    /// sees — it does not pass through argv at all — which is deliberate: on the
    /// TypeScript side a body re-appended to argv and re-parsed made a body
    /// starting `--` into a FLAG, and `--wait` silently swallowed a whole file
    /// (`cli.ts`, plan 093 D4). Same defect, avoided the same way.
    #[serde(default)]
    pub body_literal: Option<String>,
    /// A second request, on the ordinary pull route, after a human send.
    pub answer: Option<AnswerWait>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct AnswerWait {
    reader: SeatId,
    filter: AnswerFilter,
    ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SendWait {
    Automatic,
    Never,
    Millis(u64),
}

/// One parsed `pij send` invocation, in the only shapes rs serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SendCall {
    wait: SendWait,
    /// `<seat>` or `<seat>@<machine>` (plan 164); a bare id is always local.
    pub to: Destination,
    pub body: String,
    pub command: Option<String>,
    pub in_reply_to: Option<String>,
    /// Hold for the recipient's next real turn (plan 158).
    pub fyi: bool,
    /// Wake a cold recipient anyway (plan 157 phase 2).
    pub force: bool,
    /// Why the forced wake is worth it.
    pub reason: Option<String>,
    /// `--file <path> [--caption <text>]`, served only for `pij-telegram`.
    pub attachment: Option<Attachment>,
    /// `--reply wake|fyi|none` on a send to `role:<id>` (plan 199).
    pub reply: Option<String>,
    /// `--limit <duration>` on a send to `role:<id>` (plan 199).
    pub limit: Option<String>,
    /// `--project <slug>` resolving `role:<id>` (plan 199).
    pub project: Option<String>,
}

impl SendCall {
    pub(crate) fn explicit_wait(&self) -> bool {
        matches!(self.wait, SendWait::Millis(_))
    }
}

/// The recipient whose renderer is Telegram: it is not a seat, it is the
/// operator's phone, reached through the Telegram sidecar.
pub(crate) const TELEGRAM_RECIPIENT: &str = "pij-telegram";

/// One `pij send pij-telegram --file` attachment, as typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Attachment {
    /// As typed: absolute, or relative to the caller's cwd.
    pub path: String,
    pub caption: Option<String>,
}

/// Parse a body send or one allowlisted, bodyless control command.
///
/// Derived from the TypeScript surface callers actually hit
/// (`.pi/extensions/pij/cli.ts:354`), not from a description of it:
///
/// ```text
/// pij send <id> "<text>" | <id> --body-file <path|-> | --to <id> --to <id> "<text>"
///          | <id> "<text>" [--wait <ms> | --no-wait]
///          | <id> --command <name> | <id> --fyi "<text>"
///          | <id> --force --reason "<why>" "<text>"
///          | pij-telegram --file <path> [--caption "<text>"]
/// ```
///
/// Unsupported broadcast, attachment and wait shapes refuse by name. An
/// attachment is served for `pij-telegram` alone, as a Telegram document.
pub(crate) fn parse_send(argv: &[String], body_literal: Option<&str>) -> Result<SendCall, String> {
    let mut tokens = argv.iter().map(String::as_str);
    match tokens.next() {
        Some("send") => {}
        Some(other) => return Err(format!("'{other}' is not the send verb")),
        None => return Err("usage: pij send <id> \"<text>\"".to_string()),
    }

    let mut positionals: Vec<&str> = Vec::new();
    let mut saw_body_file = false;
    let mut command = None;
    let mut in_reply_to = None;
    let mut fyi = false;
    let mut force = false;
    let mut wait = SendWait::Automatic;
    let mut reason = None;
    let mut file: Option<String> = None;
    let mut caption: Option<String> = None;
    let mut reply: Option<String> = None;
    let mut limit: Option<String> = None;
    let mut project: Option<String> = None;
    let mut rest = tokens.collect::<Vec<_>>().into_iter().peekable();
    while let Some(token) = rest.next() {
        let flag = token
            .strip_prefix("--")
            .map(|name| match name.split_once('=') {
                Some((head, _)) => head,
                None => name,
            });
        let Some(name) = flag else {
            positionals.push(token);
            continue;
        };
        match name {
            // Served, and its VALUE is consumed here but never used: the bytes
            // travel in `body_literal`, read by the caller.
            "body-file" => {
                saw_body_file = true;
                if !token.contains('=') {
                    rest.next();
                }
            }
            // `--json` is answered by the shim's own projection layer, not here.
            "json" => {}
            "fyi" => fyi = true,
            "force" => force = true,
            "reason" => {
                if reason.is_some() {
                    return Err("--reason may be supplied only once".to_string());
                }
                let value = token
                    .split_once('=')
                    .map(|(_, value)| value)
                    .or_else(|| rest.next())
                    .ok_or_else(|| "--reason needs the text saying why".to_string())?;
                reason = Some(value.to_string());
            }
            "to" if argv
                .iter()
                .filter(|token| *token == "--to" || token.starts_with("--to="))
                .count()
                == 1 =>
            {
                return Err(
                    "`pij send` takes its recipient positionally, so with --to the body has \
                     nowhere to go. Drop --to: pij send <recipient> '<text>' (or \
                     --body-file <path|-> for the body). Or keep --to and give the body as \
                     --body <text> or --body-file: pij-rs send --to <recipient> --body '<text>'"
                        .to_string(),
                );
            }
            "to" => {
                return Err(
                    "rs cannot serve a broadcast `pij send --to <id> --to <id>`: it fans one \
                     typed message out to many recipients as several sends, and rs's endpoint \
                     accepts exactly one destination. Send them individually, or use \
                     PIJ_DAEMON_GENERATION=legacy."
                        .to_string(),
                );
            }
            "command" => {
                if command.is_some() {
                    return Err(
                        "E-RS-CONTROL-INVALID: --command may be supplied only once".to_string()
                    );
                }
                let value = token
                    .split_once('=')
                    .map(|(_, value)| value)
                    .or_else(|| rest.next());
                command = Some(
                    value
                        .ok_or_else(|| "E-RS-CONTROL-INVALID: --command needs a name".to_string())?
                        .to_string(),
                );
            }
            "in-reply-to" => {
                if in_reply_to.is_some() {
                    return Err("--in-reply-to may be supplied only once".to_string());
                }
                let value = token
                    .split_once('=')
                    .map(|(_, value)| value)
                    .or_else(|| rest.next())
                    .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))
                    .ok_or_else(|| "--in-reply-to needs a message id".to_string())?;
                in_reply_to = Some(value.to_string());
            }
            "reply" | "limit" | "project" => {
                let slot = match name {
                    "reply" => &mut reply,
                    "limit" => &mut limit,
                    _ => &mut project,
                };
                if slot.is_some() {
                    return Err(format!("--{name} may be supplied only once"));
                }
                let value = token
                    .split_once('=')
                    .map(|(_, value)| value)
                    .or_else(|| rest.next())
                    .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))
                    .ok_or_else(|| format!("--{name} needs a value"))?;
                *slot = Some(value.to_string());
            }
            "file" | "caption" => {
                let slot = if name == "file" {
                    &mut file
                } else {
                    &mut caption
                };
                if slot.is_some() {
                    return Err(format!("--{name} may be supplied only once"));
                }
                let value = token
                    .split_once('=')
                    .map(|(_, value)| value)
                    .or_else(|| rest.next())
                    .ok_or_else(|| {
                        if name == "file" {
                            "--file needs a path".to_string()
                        } else {
                            "--caption needs its text".to_string()
                        }
                    })?;
                *slot = Some(value.to_string());
            }
            "wait" | "no-wait" => {
                if wait != SendWait::Automatic {
                    return Err("choose --wait <ms> or --no-wait only once".into());
                }
                wait = if token == "--no-wait" {
                    SendWait::Never
                } else if name == "no-wait" {
                    return Err("--no-wait takes no value".into());
                } else {
                    let ms = token.split_once('=').map(|(_, value)| value)
                        .or_else(|| rest.next())
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|ms| (1..=9_007_199_254_740_991).contains(ms))
                        .ok_or("--wait needs a positive integer duration in milliseconds within the CLI's safe integer range")?;
                    SendWait::Millis(ms)
                };
            }
            other => return Err(format!("unknown send flag `--{other}`")),
        }
    }

    let Some(to) = positionals.first() else {
        return Err("usage: pij send <id> \"<text>\" (no recipient was given)".to_string());
    };
    let to = pij_core::address::parse_destination(to).map_err(|error| error.to_string())?;
    if matches!(wait, SendWait::Millis(_))
        && (file.is_some() || command.is_some() || fyi || to.seat.as_str().starts_with("role:"))
    {
        return Err("--wait is only for a message to a seat".into());
    }

    if caption.is_some() && file.is_none() {
        return Err(
            "--caption labels a --file attachment; without --file there is nothing to caption"
                .to_string(),
        );
    }
    if let Some(path) = file {
        return attachment_call(
            to,
            Attachment { path, caption },
            AttachmentConflicts {
                body: saw_body_file || positionals.len() > 1,
                command: command.is_some(),
                in_reply_to: in_reply_to.is_some(),
                wake: fyi || force || reason.is_some(),
            },
        );
    }
    if fyi && command.is_some() {
        return Err("--fyi holds a message; a --command control cannot be held".to_string());
    }
    if let Some(command) = command {
        if saw_body_file {
            return Err(
                "E-RS-CONTROL-BODY: --command and --body-file are mutually exclusive".to_string(),
            );
        }
        if positionals.len() > 2 {
            return Err(
                "E-RS-CONTROL-BODY: --command cannot carry extra positional text".to_string(),
            );
        }
        pij_core::control::validate_command(
            &command,
            positionals.get(1).copied().unwrap_or_default(),
        )?;
        if let Some(body) = body_literal {
            pij_core::control::validate_command(&command, body)?;
        }
        if to.machine.is_some() {
            return Err(
                "E-RS-CONTROL-IDENTITY: remote controls require a caller proven on the target daemon"
                    .to_string(),
            );
        }
        return Ok(SendCall {
            wait,
            to,
            body: String::new(),
            command: Some(command),
            in_reply_to,
            fyi: false,
            force: false,
            reason: None,
            attachment: None,
            reply,
            limit,
            project,
        });
    }
    // The two body channels are exclusive, and BOTH must be refused rather than
    // silently preferring one — a caller who typed both has a mistaken model of
    // which one is being sent, and picking for them hides it.
    let inline = positionals.get(1).copied();
    let body = match (saw_body_file, body_literal, inline) {
        (true, _, Some(_)) => {
            return Err(
                "--body-file replaces the body — drop the inline text (pij send <id> \
                 --body-file <path>)"
                    .to_string(),
            );
        }
        (true, Some(literal), None) => literal.to_string(),
        (true, None, None) => {
            return Err(
                "--body-file was typed but no body reached rs. The caller reads the file and \
                 forwards its bytes; this request carried none."
                    .to_string(),
            );
        }
        (false, _, Some(text)) => text.to_string(),
        (false, _, None) => {
            return Err("usage: pij send <id> \"<text>\" (no body was given)".to_string());
        }
    };

    if positionals.len() > 2 {
        return Err(format!(
            "pij send takes one recipient and one body; {} positional arguments were given. \
             Quote the body.",
            positionals.len()
        ));
    }

    Ok(SendCall {
        wait,
        to,
        body,
        command: None,
        in_reply_to,
        fyi,
        force,
        reason,
        attachment: None,
        reply,
        limit,
        project,
    })
}

/// What else was typed beside `--file`; each is refused rather than dropped.
struct AttachmentConflicts {
    body: bool,
    command: bool,
    in_reply_to: bool,
    wake: bool,
}

fn attachment_call(
    to: Destination,
    attachment: Attachment,
    conflicts: AttachmentConflicts,
) -> Result<SendCall, String> {
    if to.machine.is_some() || to.seat.as_str() != TELEGRAM_RECIPIENT {
        return Err(format!(
            "rs serves `pij send --file` only to `{TELEGRAM_RECIPIENT}`, which uploads it as a \
             Telegram document. `{}` has no attachment renderer, and dropping the attachment \
             while reporting the send as sent would be worse than refusing. Use --body-file to \
             send a file's CONTENTS.",
            match &to.machine {
                Some(machine) => format!("{}@{machine}", to.seat),
                None => to.seat.to_string(),
            }
        ));
    }
    let clash = if conflicts.body {
        Some("a message body (inline text or --body-file); put the words in --caption")
    } else if conflicts.command {
        Some("--command")
    } else if conflicts.in_reply_to {
        Some("--in-reply-to")
    } else if conflicts.wake {
        Some("--fyi/--force/--reason, which steer seat wakes; Telegram has none")
    } else {
        None
    };
    if let Some(clash) = clash {
        return Err(format!("--file cannot be combined with {clash}"));
    }
    if attachment.path.trim().is_empty() {
        return Err("--file needs a path".to_string());
    }
    Ok(SendCall {
        wait: SendWait::Never,
        to,
        body: String::new(),
        command: None,
        in_reply_to: None,
        fyi: false,
        force: false,
        reason: None,
        attachment: Some(attachment),
        reply: None,
        limit: None,
        project: None,
    })
}

/// Resolve a typed attachment path the way the caller's shell would have.
pub(crate) fn attachment_path(
    typed: &str,
    caller: Option<&CallerContext>,
) -> Result<PathBuf, String> {
    let path = Path::new(typed);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    match caller.and_then(|caller| caller.cwd.as_deref()) {
        Some(cwd) if Path::new(cwd).is_absolute() => Ok(Path::new(cwd).join(path)),
        _ => Err(format!(
            "--file `{typed}` is relative and the caller sent no absolute cwd to resolve it \
             against; pass an absolute path"
        )),
    }
}

/// `pij send pij-telegram --file …`: stage and queue a Telegram document.
///
/// The receipt says QUEUED, never delivered: the upload happens on the sidecar
/// worker, and a rejected upload fails that job and records
/// `telegram.outbound-delivery-failed` on the spine.
async fn send_attachment(
    state: &AppState,
    caller: Option<&CallerContext>,
    attachment: Attachment,
) -> Response {
    let path = match attachment_path(&attachment.path, caller) {
        Ok(path) => path,
        Err(why) => return refused(SEND, why),
    };
    let from = match subject(state, SEND, caller).await {
        Ok(seat) => seat.id,
        Err(response) => return *response,
    };
    let msg_id = state.services.delivery.next_message_id();
    let request = pij_sidecars::telegram::TelegramDocumentRequest {
        from,
        files: vec![path],
        caption: attachment.caption,
        body: None,
        msg_id,
        chat_id: None,
    };
    match super::enqueue_telegram_document(state, request).await {
        Ok(mut queued) => {
            // One --file and no body: exactly one queued file.
            let Some(file) = queued.files.pop() else {
                return internal(
                    SEND,
                    pij_core::error::PijError::Adapter {
                        adapter: "sidecars/telegram".to_string(),
                        message: "a one-file send queued no file".to_string(),
                    },
                );
            };
            let reason = format!(
                "telegram {} {} ({} bytes, sha256 {}) queued as sidecar job {}",
                file.document.method.api_method(),
                file.document.file_name,
                file.document.size,
                &file.document.sha256[..12],
                file.job_id.0
            );
            envelope(
                axum::http::StatusCode::OK,
                &pij_core::model::Envelope::ok(
                    SEND,
                    serde_json::json!({
                        "msg_id": queued.msg_id,
                        "outcome": {"outcome": "queued", "reason": reason},
                        "job_id": file.job_id,
                        "document": file.document,
                    }),
                ),
            )
        }
        Err(super::DocumentRefusal::Refused(error)) => refused(SEND, error),
        Err(super::DocumentRefusal::Internal(error)) => internal(SEND, error),
    }
}

/// `POST /v1/shim/send` — one message, sender DERIVED.
///
/// The sender is never asserted. `from` on `/v1/send` is a caller-supplied field
/// with no derivation path, which is the same hole plan 117 closed on `report`:
/// a hand-started seat has no `PIJ_SESSION_ID` to assert, so the verb refused
/// the very seats that most needed it. Here the subject comes from the ladder.
pub(crate) async fn shim_send(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    let request = match decode(&body, SEND) {
        Decoded::Request(request) => request,
        Decoded::Refusal(response) => return response,
    };
    send_as_caller(&state, *request).await
}

fn parse_reply(
    mut argv: Vec<String>,
    body_literal: Option<&str>,
    last: Option<crate::delivery::LastRead>,
) -> Result<SendCall, String> {
    let last = last.ok_or(
        "nothing read by this seat since daemon start; read a message with pij inbox first",
    )?;
    argv.splice(
        ..1,
        [
            "send".into(),
            pij_core::address::render_destination(&last.sender),
            format!("--in-reply-to={}", last.msg_id),
        ],
    );
    let call = parse_send(&argv, body_literal)?;
    if call.command.is_some() {
        return Err("pij reply takes a message body, not a control command".into());
    }
    Ok(call)
}

/// One decoded shim send, sender derived from `request.caller`. The turn-end
/// runner (plan 226) calls this for each `send` line, so a block's send meets
/// exactly the parser, ladder and refusals `pij send` does.
pub(crate) async fn send_as_caller(state: &AppState, request: ShimRequest) -> Response {
    if request
        .argv
        .first()
        .is_some_and(|verb| verb == "compact-self")
    {
        if request.argv.iter().skip(1).any(|arg| arg != "--json") || request.body_literal.is_some()
        {
            return refused(
                "pij compact-self",
                "E-RS-CONTROL-BODY: compact-self takes no body or additional arguments",
            );
        }
        return super::send_control(
            state,
            "pij compact-self",
            super::ControlRequest {
                to: None,
                asserted_from: None,
                body: String::new(),
                command: "compact".to_string(),
                msg_id: state.services.delivery.next_message_id(),
                in_reply_to: None,
                caller: request.caller,
            },
        )
        .await;
    }
    let caller = request.caller.as_ref();
    let (parsed, reply_sender) = if request.argv.first().is_some_and(|verb| verb == "reply") {
        let sender = match subject(state, "pij reply", caller).await {
            Ok(seat) => seat,
            Err(response) => return *response,
        };
        let last = state.services.delivery.last_read(&sender.id);
        (
            parse_reply(request.argv, request.body_literal.as_deref(), last),
            Some(sender),
        )
    } else {
        (
            parse_send(&request.argv, request.body_literal.as_deref()),
            None,
        )
    };
    let call = match parsed {
        Ok(call) => call,
        Err(why) => {
            return refused(
                if reply_sender.is_some() {
                    "pij reply"
                } else {
                    SEND
                },
                why,
            );
        }
    };
    if let Some(attachment) = call.attachment {
        return send_attachment(state, request.caller.as_ref(), attachment).await;
    }
    if let Some(command) = call.command {
        return super::send_control(
            state,
            SEND,
            super::ControlRequest {
                to: Some(call.to.seat),
                asserted_from: None,
                body: call.body,
                command,
                msg_id: state.services.delivery.next_message_id(),
                in_reply_to: call.in_reply_to,
                caller: request.caller,
            },
        )
        .await;
    }
    let sender = match reply_sender {
        Some(sender) => sender,
        None => match subject(state, SEND, caller).await {
            Ok(seat) => seat,
            Err(response) => return *response,
        },
    };
    let human = human_pull(&sender);
    if !human && call.explicit_wait() {
        return refused(
            SEND,
            "only a human seat can use --wait; agents send without waiting",
        );
    }
    if human && request.caller.as_ref().and_then(|c| c.pane.as_ref()) != sender.pane.as_ref() {
        return refused(SEND, "send from the human seat's own tmux pane");
    }
    let from = sender.id;
    let msg_id = state.services.delivery.next_message_id();
    // The shim derives its sender from the caller, so the reply check binds.
    let reply = match super::reply_sender(
        state,
        "shim",
        &from,
        call.in_reply_to.as_deref(),
        request.caller.as_ref(),
    )
    .await
    {
        Ok(evidence) => evidence,
        Err(response) => return *response,
    };
    // A send to `role:<id>` resolves through the directory first (plan 199).
    if let Some(response) = super::role_send::route(
        state,
        super::role_send::RoleSendCall {
            command: SEND,
            from: &from,
            to: &call.to,
            body: &call.body,
            msg_id: &msg_id,
            in_reply_to: call.in_reply_to.as_deref(),
            fyi: call.fyi,
            control: false,
            force: call.force,
            reason: call.reason.as_deref(),
            forwarded: false,
            project: call.project.clone(),
            options: crate::delivery::role_send::RoleOptions {
                reply: call.reply.clone(),
                limit: call.limit.clone(),
            },
            caller: request.caller.as_ref(),
        },
    )
    .await
    {
        // A holder's reply addressed to a role answers too, when the role send
        // was accepted; a refused receipt is HTTP 200 too (review of #152, F002).
        if super::role_send::accepted(&response) {
            super::answered_by(state, &from, call.in_reply_to.as_deref(), reply).await;
        }
        return response;
    }
    let answer = if human
        && !call.fyi
        && call.wait != SendWait::Never
        && call.to.seat.as_str() != TELEGRAM_RECIPIENT
    {
        let after = match state.services.queue.answer_boundary().await {
            Ok(id) => id,
            Err(error) => return internal(SEND, error),
        };
        Some(AnswerWait {
            reader: from.clone(),
            filter: AnswerFilter {
                sender: call.to.clone(),
                sent_id: msg_id.clone(),
                after,
            },
            ms: match call.wait {
                SendWait::Millis(ms) => ms,
                _ => pij_store::queue::HUMAN_ANSWER_WAIT_MS,
            },
        })
    } else {
        None
    };
    // `seat@machine`: the receiving daemon applies its own cold-wake guard and
    // holds its own FYIs (plan 164 ruling 6); this one only forwards.
    if call.to.machine.is_some() {
        return super::send_remote(
            state,
            SEND,
            super::SendRequest {
                from,
                to: call.to,
                body: call.body,
                msg_id,
                from_machine: None,
                in_reply_to: call.in_reply_to,
                fyi: call.fyi,
                force: call.force,
                reason: call.reason,
            },
            answer,
        )
        .await;
    }
    let to = call.to.seat;
    // FYIs never wake a seat, so only a real send meets the cold-wake guard.
    let cold_check = if call.fyi {
        None
    } else {
        match super::cold_wake::guard(
            state,
            SEND,
            &from,
            &to,
            &msg_id,
            super::cold_wake::Override {
                force: call.force,
                reason: call.reason.as_deref(),
                from_machine: None,
            },
        )
        .await
        {
            Ok(label) => label,
            Err(response) => return *response,
        }
    };
    let msg = Msg {
        from,
        to,
        body: call.body,
        msg_id,
        from_machine: None,
        in_reply_to: call.in_reply_to,
        command: None,
    };
    let warning = call
        .fyi
        .then(|| pij_core::fyi::hold_warning(&msg.body))
        .flatten();
    let recipient = msg.to.clone();
    let (reply_from, reply_to) = (msg.from.clone(), msg.in_reply_to.clone());
    let accepted = if call.fyi {
        state.services.delivery.hold_fyi(msg).await
    } else {
        state.services.delivery.accept(msg).await
    };
    match accepted {
        Ok(mut receipt) => {
            receipt.cold_check = cold_check;
            if call.fyi {
                super::fyi::after_hold(state, &recipient, warning, &mut receipt).await;
            }
            if !matches!(
                receipt.outcome,
                pij_core::model::DeliveryOutcome::Refused { .. }
            ) {
                if let Some(note) =
                    super::answered_by(state, &reply_from, reply_to.as_deref(), reply).await
                {
                    super::add_warning(&mut receipt, note);
                }
                if !call.fyi {
                    super::note_turn_wait(state, &recipient, &mut receipt).await;
                }
            }
            send_receipt(SEND, receipt, answer)
        }
        // Every failure below is a REFUSAL with an envelope, never a bare status:
        // the shim classifies an undecodable 404/405 as route absence and falls
        // back to legacy, which would send the message from the other store.
        Err(error) => super::send_failure(SEND, error),
    }
}

pub(crate) fn send_receipt(
    command: &str,
    receipt: Receipt,
    answer: Option<AnswerWait>,
) -> Response {
    let accepted = matches!(
        receipt.outcome,
        DeliveryOutcome::Queued { .. } | DeliveryOutcome::Delivered { .. }
    );
    let mut result = Envelope::ok(command, receipt);
    if accepted && let Some(answer) = answer {
        result.details = Some(serde_json::json!({"answer_wait":answer}));
    }
    envelope(axum::http::StatusCode::OK, &result)
}

/// `POST /v1/shim/inbox` — claim this seat's mail, reader DERIVED.
///
/// `GET /v1/inbox?seat=<id>` is never issued straight from shim argv. The reader
/// is resolved from the caller's pane, and a seat supplied alongside it must
/// AGREE — the ladder refuses a disagreement rather than preferring the claim.
pub(crate) async fn shim_inbox(State(state): State<AppState>, body: axum::body::Bytes) -> Response {
    let request = match decode(&body, INBOX) {
        Decoded::Request(request) => request,
        Decoded::Refusal(response) => return response,
    };
    let wait = match parse_inbox(&request.argv) {
        Ok(wait) => wait,
        Err(why) => return refused(INBOX, why),
    };
    let reader = match subject(&state, INBOX, request.caller.as_ref()).await {
        Ok(seat) => seat,
        Err(response) => return *response,
    };
    let human = human_pull(&reader);
    if let Some(answer) = &request.answer
        && (!human
            || answer.reader != reader.id
            || answer.ms == 0
            || wait != InboxWait::Timeout(Duration::from_millis(answer.ms)))
    {
        return refused(
            INBOX,
            "an answer wait requires the original human seat and a finite timeout",
        );
    }
    let pull = paneless_pull(&reader) || human;
    if wait != InboxWait::NoWait && !pull {
        return refused(
            INBOX,
            "inbox --wait requires a verified paneless pull seat or a human seat; pushed seats cannot wait",
        );
    }
    // A human seat is read from its own pane only: no native session exists
    // to prove the reader, so the pane it was adopted in is the proof.
    if human
        && request
            .caller
            .as_ref()
            .and_then(|caller| caller.pane.as_ref())
            != reader.pane.as_ref()
    {
        return refused(
            INBOX,
            "a human seat's inbox is read from its own tmux pane (the one `pij adopt --human` bound)",
        );
    }
    let identity = inbox_identity(request.caller.as_ref(), &reader);
    if wait != InboxWait::NoWait && !human && !identity.matches(&reader) {
        return refused(
            INBOX,
            "inbox --wait requires the registered native session and live host tuple",
        );
    }
    let manual = match manual_native_identity(request.caller.as_ref(), &reader) {
        Ok(identity) => identity,
        Err(reason) => return refused(INBOX, reason),
    };
    let result = if let Some(identity) = manual {
        state
            .services
            .delivery
            .claim_manual_native_inbox(&reader.id, &identity)
            .await
    } else if pull && (human || identity.native_session.is_some()) {
        state
            .services
            .delivery
            .claim_pull_inbox(
                &reader.id,
                wait != InboxWait::NoWait,
                match wait {
                    InboxWait::Timeout(duration) => Some(duration),
                    _ => None,
                },
                &identity,
                state.services.liveness.as_ref(),
                request.answer.as_ref().map(|a| &a.filter),
            )
            .await
    } else {
        state
            .services
            .delivery
            .claim_native_inbox(&reader.id, false, &identity)
            .await
    };
    super::native_inbox_reply(&state, &reader.id, result).await
}

/// The acknowledgement half of a routed inbox read.
///
/// `InboxClaim` is a two-step contract: a claim moves the job to `running` and
/// records nothing, and the CLIENT acknowledges only after it has received and
/// DECODED the message (`delivery/mod.rs`). The native rs client does exactly
/// that (`crates/cli/src/client.rs`). Without this the routed read left the job
/// `running`, recorded no `ReaderRead`, and let the same message be claimed
/// again after the lease expired — rendering "claimed" honestly while the
/// operation was half-finished.
///
/// Why a shim path rather than reusing `/v1/inbox/ack`: that route takes a
/// caller-supplied `seat`, and this endpoint family exists precisely so a seat
/// is never asserted. Here the reader is DERIVED, exactly as the claim was, so
/// the two halves of one read are attributed the same way. (The existing route
/// already ignores its `seat` field for attribution — it keys on the job's
/// serial key — so nothing is weakened by not sending one.)
///
/// External pull readers forward the same native session and host incarnation
/// used at claim time; the service rechecks it before retiring the queue row.
pub(crate) async fn shim_inbox_ack(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Response {
    let request = match decode_ack(&body) {
        DecodedAck::Request(request) => request,
        DecodedAck::Refusal(response) => return response,
    };
    // The reader is derived BEFORE the ack, so an unresolvable caller cannot
    // retire another seat's message.
    let reader = match subject(&state, INBOX, request.caller.as_ref()).await {
        Ok(reader) => reader,
        Err(response) => return *response,
    };
    let identity = match manual_native_identity(request.caller.as_ref(), &reader) {
        Ok(Some(identity)) => identity,
        Ok(None) => inbox_identity(request.caller.as_ref(), &reader),
        Err(reason) => return refused(INBOX, reason),
    };
    match state
        .services
        .delivery
        .acknowledge_cli_read(&reader.id, request.job_id, &identity)
        .await
    {
        Ok(acknowledged) => super::envelope(
            axum::http::StatusCode::OK,
            &pij_core::model::Envelope::ok(INBOX, acknowledged.origin),
        ),
        Err(error) => super::inbox_failure(error),
    }
}

/// A decoded acknowledgement, or the refusal. Same shape and same reason as
/// [`Decoded`]: an axum `Response` is a large error variant.
enum DecodedAck {
    Request(Box<ShimAckRequest>),
    Refusal(Response),
}

/// The ack body. `deny_unknown_fields` for the same reason [`ShimRequest`] has
/// it: a field this daemon does not understand must be refused, never dropped.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShimAckRequest {
    #[serde(default)]
    pub caller: Option<CallerContext>,
    pub job_id: pij_core::model::JobId,
}

fn decode_ack(body: &[u8]) -> DecodedAck {
    match serde_json::from_slice::<ShimAckRequest>(body) {
        Ok(request) => DecodedAck::Request(Box::new(request)),
        Err(error) => DecodedAck::Refusal(refused(
            INBOX,
            format!(
                "this acknowledgement does not match the shim wire contract: {error}. The \
                 contract is {{caller, job_id}} and unknown fields are REFUSED on purpose."
            ),
        )),
    }
}

/// Optional inbox wait; the only finite completion without a claim is timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InboxWait {
    NoWait,
    Infinite,
    Timeout(Duration),
}

/// Registration has its own native `/v1/register` contract, never this argv route.
pub(crate) fn parse_inbox(argv: &[String]) -> Result<InboxWait, String> {
    let mut tokens = argv.iter().map(String::as_str).peekable();
    match tokens.next() {
        Some("inbox") => {}
        Some(other) => return Err(format!("'{other}' is not the inbox verb")),
        None => return Err("usage: pij inbox [check] [--wait [ms]]".to_string()),
    }
    let mut wait = InboxWait::NoWait;
    while let Some(token) = tokens.next() {
        match token {
            "check" | "--json" => {}
            "register" => return Err("pij inbox register uses the native /v1/register endpoint, not the shim inbox route".to_string()),
            token if token == "--wait" || token.starts_with("--wait=") => {
                if wait != InboxWait::NoWait {
                    return Err("--wait may be supplied only once".to_string());
                }
                let value = token.split_once('=').map(|(_, value)| value).or_else(|| {
                    tokens.peek().filter(|next| !next.starts_with("--")).copied()
                        .and_then(|_| tokens.next())
                });
                wait = match value {
                    None => InboxWait::Infinite,
                    Some(value) => {
                        let ms = value.parse::<u64>().ok().filter(|ms| *ms > 0)
                            .ok_or_else(|| "--wait needs a positive integer duration in milliseconds".to_string())?;
                        InboxWait::Timeout(Duration::from_millis(ms))
                    }
                };
            }
            other => return Err(format!("unknown inbox argument `{other}`")),
        }
    }
    Ok(wait)
}

fn inbox_identity(caller: Option<&CallerContext>, seat: &SeatDescriptor) -> NativeInboxIdentity {
    if seat.harness != Harness::Copilot && !paneless_pull(seat) {
        return NativeInboxIdentity::default();
    }
    let Some(caller) = caller else {
        return NativeInboxIdentity::default();
    };
    let native_session = match seat.harness {
        Harness::Claude => caller.claude_session.as_ref(),
        Harness::Copilot => caller.copilot_session.as_ref(),
        Harness::Codex => caller.codex_session.as_ref(),
        _ => None,
    }
    .or(caller.harness_session.as_ref())
    .cloned();
    // Existing non-Copilot asserted-id callers remain machine-grade. A PID
    // without native session evidence is still diagnostic, not a pull identity.
    if seat.harness != Harness::Copilot && native_session.is_none() {
        return NativeInboxIdentity::default();
    }
    NativeInboxIdentity {
        native_session,
        pid: caller.pid,
        proc_start: caller.proc_start,
    }
}

fn manual_native_identity(
    caller: Option<&CallerContext>,
    seat: &SeatDescriptor,
) -> Result<Option<NativeInboxIdentity>, &'static str> {
    if seat.harness != Harness::Copilot || seat.pane.is_none() || !seat.native_extension_delivery {
        return Ok(None);
    }
    let caller =
        caller.ok_or("manual native inbox requires the registered pane and Copilot session")?;
    if caller.pane != seat.pane
        || caller
            .copilot_session
            .as_ref()
            .or(caller.harness_session.as_ref())
            != seat.harness_session.as_ref()
        || seat.harness_session.as_deref().is_none_or(str::is_empty)
    {
        return Err(
            "native incarnation mismatch: manual inbox pane and Copilot session must match the registered seat",
        );
    }
    // The shared ladder already verified the pane. The registry, never a
    // self-asserted/diagnostic CLI PID, supplies the binding at claim and ACK.
    Ok(Some(NativeInboxIdentity {
        native_session: seat.harness_session.clone(),
        pid: seat.proc.map(|proc| proc.pid),
        proc_start: seat.proc.map(|proc| proc.proc_start),
    }))
}

/// A decode's two answers.
///
/// A plain enum rather than `Result<_, Response>`, for the reason
/// [`Resolved`] gives one module over: an axum `Response` is a large error
/// variant, and the two arms are not success-and-failure anyway — a refusal is
/// an answer this route gives on purpose.
enum Decoded {
    Request(Box<ShimRequest>),
    Refusal(Response),
}

/// Decode the shim envelope, naming a shape mismatch instead of letting axum
/// answer a bare 422 the shim would read as a hard rs error with no reason.
fn decode(body: &[u8], command: &'static str) -> Decoded {
    match serde_json::from_slice::<ShimRequest>(body) {
        Ok(request) => Decoded::Request(Box::new(request)),
        Err(error) => Decoded::Refusal(refused(
            command,
            format!(
                "this request does not match the shim wire contract for {command}: {error}. The \
                 contract is {{argv, caller, body_literal}} and unknown fields are REFUSED on \
                 purpose — a field this daemon does not understand must not be silently \
                 dropped, because dropping caller evidence is how an asserted identity goes \
                 unchallenged."
            ),
        )),
    }
}

/// Resolve the acting seat through the shared identity ladder.
///
/// Pane first, checked against the live roster; an asserted id second; a
/// DISAGREEMENT between them refused rather than resolved in either direction.
async fn subject(
    state: &AppState,
    command: &'static str,
    caller: Option<&CallerContext>,
) -> std::result::Result<SeatDescriptor, Box<Response>> {
    let asserted = caller.and_then(|caller| caller.session_id.clone());
    let pane = caller.and_then(|caller| caller.pane.clone());
    let resolved = identity::resolve_seat(state, command, asserted, pane).await;
    let seat = match &resolved {
        Resolved::Seat(descriptor, _) => Some(descriptor),
        Resolved::Refusal(_) => None,
    };
    let claimed_pane = caller.and_then(|caller| caller.pane.as_deref());
    if let Some(refusal) =
        super::codex_caller::refusal_for(state, command, caller, seat, claimed_pane).await
    {
        return Err(Box::new(refusal));
    }
    match resolved {
        Resolved::Seat(descriptor, _) => {
            let native = inbox_identity(caller, &descriptor);
            if paneless_pull(&descriptor)
                && (descriptor.harness == Harness::Copilot || native.native_session.is_some())
            {
                if !native.matches(&descriptor) {
                    return Err(Box::new(refused(
                        command,
                        "native incarnation mismatch: caller session and host tuple must match the registered paneless pull seat",
                    )));
                }
                let proc = descriptor.proc.expect("paneless pull has a host identity");
                match state.services.liveness.proc_start(proc.pid).await {
                    Ok(Some(start)) if start == proc.proc_start => {}
                    Ok(_) => {
                        return Err(Box::new(refused(
                            command,
                            "paneless pull host is no longer live at its registered process start",
                        )));
                    }
                    Err(error) => return Err(Box::new(internal(command, error))),
                }
            }
            Ok(descriptor)
        }
        Resolved::Refusal(response) => Err(Box::new(response)),
    }
}

#[cfg(test)]
mod role_flag_tests {
    use super::{SendWait, parse_reply, parse_send};

    fn argv(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn reply_requires_the_last_read_and_uses_its_address_and_id() {
        let last = crate::delivery::LastRead {
            sender: pij_core::model::Destination {
                seat: "pij-peer".into(),
                machine: Some("lab".into()),
            },
            msg_id: "original".into(),
        };
        let args = argv(&["reply", "two words", "--no-wait"]);
        assert!(
            parse_reply(args.clone(), None, None)
                .unwrap_err()
                .contains("nothing read")
        );
        let call = parse_reply(args, None, Some(last.clone())).unwrap();
        assert_eq!(call.to, last.sender);
        assert_eq!(call.in_reply_to.as_deref(), Some("original"));
        assert_eq!(call.body, "two words");
        assert_eq!(call.wait, SendWait::Never);
        assert!(
            parse_reply(
                argv(&["reply", "x", "--in-reply-to", "other"]),
                None,
                Some(last)
            )
            .is_err()
        );
    }

    #[test]
    fn answer_wait_is_finite_unambiguous_and_only_for_seat_bodies() {
        let parse = |args: &[&str]| parse_send(&argv(args), None).map(|call| call.wait);
        assert_eq!(parse(&["send", "peer", "hi"]), Ok(SendWait::Automatic));
        assert_eq!(
            parse(&["send", "peer", "hi", "--wait", "25"]),
            Ok(SendWait::Millis(25))
        );
        assert_eq!(
            parse(&["send", "peer", "hi", "--no-wait"]),
            Ok(SendWait::Never)
        );
        for invalid in [
            &["send", "peer", "hi", "--wait"][..],
            &["send", "peer", "hi", "--wait=0"],
            &["send", "peer", "hi", "--wait", "x"],
            &["send", "peer", "hi", "--no-wait", "--wait=1"],
            &["send", "peer", "hi", "--wait=1", "--wait=2"],
            &["send", "peer", "--fyi", "hi", "--wait=1"],
            &["send", "peer", "--command", "compact", "--wait=1"],
            &["send", "role:reader", "hi", "--wait=1"],
        ] {
            assert!(parse(invalid).is_err(), "{invalid:?}");
        }
    }

    /// Plan 199: the shim carries `--reply`, `--limit` and `--project` to the
    /// role route, in either spelling, once each.
    #[test]
    fn role_flags_parse_once_each_in_either_spelling() {
        let call = parse_send(
            &argv(&[
                "send",
                "role:pm-001",
                "hello",
                "--reply",
                "fyi",
                "--limit=45m",
                "--project",
                "fleet",
            ]),
            None,
        )
        .expect("parses");
        assert_eq!(call.to.seat.as_str(), "role:pm-001");
        assert_eq!(
            (
                call.reply.as_deref(),
                call.limit.as_deref(),
                call.project.as_deref()
            ),
            (Some("fyi"), Some("45m"), Some("fleet"))
        );
        let twice = parse_send(
            &argv(&["send", "role:pm", "x", "--reply", "wake", "--reply", "none"]),
            None,
        );
        assert_eq!(
            twice.err().as_deref(),
            Some("--reply may be supplied only once")
        );
        let empty = parse_send(&argv(&["send", "role:pm", "x", "--limit"]), None);
        assert_eq!(empty.err().as_deref(), Some("--limit needs a value"));
    }

    /// One `--to` with a body names the positional form and `--body`; two
    /// stay the broadcast refusal.
    #[test]
    fn one_to_names_the_fix_and_two_stay_a_broadcast() {
        for one in [
            &["send", "--to", "role:scribe", "the notes"][..],
            &["send", "--to=role:scribe", "the notes"],
        ] {
            let why = parse_send(&argv(one), None).expect_err("refused");
            assert!(why.contains("pij send <recipient> '<text>'"), "{why}");
            assert!(why.contains("--body <text>"), "{why}");
            assert!(!why.contains("broadcast"), "{why}");
        }
        let two = parse_send(&argv(&["send", "--to", "a", "--to", "b", "x"]), None);
        assert!(two.expect_err("refused").contains("broadcast"));
    }
}
