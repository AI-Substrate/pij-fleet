//! `pij claim`, `pij claims` and `pij delivered` (plan 196, roadmap 001 s11).
//!
//! Claims hand out the next number per (project, kind) with the claiming seat
//! on record; the checkout floor is read in-process, so neither verb launches
//! anything. `pij delivered` is the verb the merger runs once (ruling C23): one
//! gh read, the delivery recorded with one event on the PM's card, and the
//! ddocs edits printed for the PM's next docs PR. It writes no project file;
//! the holdings the PR finished end in one governance writer commit (plan 215).

use std::collections::BTreeSet;
use std::path::Path;

use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::Response;
use pij_core::claims::{self, Address, Cell, Edit};
use pij_core::model::{Envelope, ErrorKind, SeatId};
use pij_core::render;
use pij_store::{ClaimKey, DeliveryRecord, ReleaseOutcome};
use serde_json::{Value, json};

use super::directory::project_and_repo;
use super::governance::GovernanceRequest;
use super::identity::{CallerContext, Resolved, resolve_seat};
use super::{AppState, envelope, system_time_ms};
use crate::community::Refusal;
use crate::community::directory::{E_NOT_HELD, HoldingReceipt, Unmatched};
use crate::community::gh::{self, E_GH, E_GH_AUTH, E_GH_MISSING, PullRequest};

/// The PR is not merged.
pub const E_NOT_MERGED: &str = "E-RS-PR-NOT-MERGED";
/// The PR body has no usable `Delivers:` line.
pub const E_DELIVERS: &str = "E-RS-DELIVERS";
/// The PR body's `Fixes:` line doesn't parse (F122).
pub const E_FIXES: &str = "E-RS-FIXES";
/// No such claim.
pub const E_CLAIM_UNKNOWN: &str = "E-RS-CLAIM-UNKNOWN";
/// The claim was already released.
pub const E_CLAIM_RELEASED: &str = "E-RS-CLAIM-RELEASED";
/// The checkout could not be read, so the next number is unknown.
pub const E_CLAIM_SCAN: &str = "E-RS-CLAIM-SCAN";

/// Flags each verb takes; `--json` is always accepted and ignored here.
const CLAIM_FLAGS: [&str; 2] = ["for", "project"];
const RELEASE_FLAGS: [&str; 2] = ["why", "project"];
const CLAIMS_FLAGS: [&str; 1] = ["project"];
const DELIVERED_FLAGS: [&str; 3] = ["pm", "project", "repo"];

/// Kind names that are verbs of `pij claim`, so never claimable.
const RESERVED_KINDS: [&str; 1] = ["release"];

#[derive(Debug, Default)]
pub(super) struct Arguments {
    pub(super) positions: Vec<String>,
    pub(super) flags: std::collections::BTreeMap<String, String>,
    open: bool,
}

impl Arguments {
    pub(super) fn parse(tokens: &[String], allowed: &[&str], usage: &str) -> Result<Self, Refusal> {
        let mut call = Self::default();
        let mut tokens = tokens.iter();
        while let Some(token) = tokens.next() {
            let Some(flag) = token.strip_prefix("--") else {
                call.positions.push(token.clone());
                continue;
            };
            if flag == "json" {
                continue;
            }
            if flag == "open" && allowed == CLAIMS_FLAGS.as_slice() {
                call.open = true;
                continue;
            }
            let (name, value) = match flag.split_once('=') {
                Some((name, value)) => (name.to_string(), value.to_string()),
                None => (
                    flag.to_string(),
                    tokens
                        .next()
                        .ok_or_else(|| {
                            Refusal::new("E-RS-ARG", format!("--{flag} requires a value"))
                        })?
                        .clone(),
                ),
            };
            if !allowed.contains(&name.as_str()) {
                return Err(Refusal::new(
                    "E-RS-ARG",
                    format!("unsupported --{name}; usage: {usage}"),
                ));
            }
            if call.flags.insert(name.clone(), value).is_some() {
                return Err(Refusal::new("E-RS-ARG", format!("duplicate --{name}")));
            }
        }
        Ok(call)
    }

    pub(super) fn get(&self, name: &str) -> Option<String> {
        self.flags
            .get(name)
            .filter(|value| !value.trim().is_empty())
            .cloned()
    }
}

/// `POST /v1/claim`, `/v1/claims` and `/v1/delivered`: the verb is argv's first token.
pub(crate) async fn handle(
    State(state): State<AppState>,
    Json(request): Json<GovernanceRequest>,
) -> Response {
    let verb = request.argv.first().cloned().unwrap_or_default();
    let command = format!("pij {verb}");
    if pij_core::directory::wants_help(request.argv.get(1..).unwrap_or_default()) {
        return envelope(
            StatusCode::OK,
            &Envelope::ok(command, json!({"help": claims::HELP})),
        );
    }
    let actor = match resolve_seat(
        &state,
        &command,
        request.caller.session_id.clone(),
        request.caller.pane.clone(),
    )
    .await
    {
        Resolved::Seat(seat, _) => seat.id,
        Resolved::Refusal(response) => return response,
    };
    let args = &request.argv[1..];
    let result = match verb.as_str() {
        "claim" if args.first().is_some_and(|leaf| leaf == "release") => {
            release(&state, &actor, &request.caller, &args[1..]).await
        }
        "claim" => claim(&state, &actor, &request.caller, args).await,
        "claims" => list(&state, &request.caller, args).await,
        "delivered" => delivered(&state, &actor, &request.caller, args).await,
        _ => Err(Refusal::new(
            "E-RS-UNPORTED",
            format!("{verb}: not a claims verb"),
        )),
    };
    match result {
        Ok(data) => envelope(StatusCode::OK, &Envelope::ok(command, data)),
        Err(refusal) => refused(&command, &refusal),
    }
}

async fn claim(
    state: &AppState,
    actor: &SeatId,
    caller: &CallerContext,
    args: &[String],
) -> Result<Value, Refusal> {
    let usage = "pij claim <kind> --for <subject> [--project <slug>]";
    let call = Arguments::parse(args, &CLAIM_FLAGS, usage)?;
    let [kind] = call.positions.as_slice() else {
        return Err(Refusal::new("E-RS-ARG", format!("usage: {usage}")));
    };
    if !claims::valid_kind(kind) || RESERVED_KINDS.contains(&kind.as_str()) {
        return Err(Refusal::new(
            "E-RS-ARG",
            format!(
                "{kind:?} is not a claimable kind: lowercase letters, digits and `-`, starting with a letter"
            ),
        ));
    }
    let typed = kind.as_str();
    let kind = claims::canonical(typed);
    let subject = call.get("for").ok_or_else(|| {
        Refusal::new(
            "E-RS-ARG",
            "--for <subject> is required: it says what the number is for",
        )
    })?;
    let (project, repo) = project_and_repo(state, caller, call.get("project")).await?;
    let floor = floor(&repo, kind)?;
    let at = now()?;
    let result = state
        .services
        .governance
        .store()
        .claim_number(&project, kind, actor, &subject, floor.highest, at)
        .await;
    let claim = match result {
        Ok(claim) => claim,
        Err(error) => return Err(project_store_refusal(state, &project, error).await),
    };
    let formatted = claims::format(kind, claim.number);
    let mut line = format!(
        "{kind} {formatted} claimed by {} for {} in {project}",
        render::seat(actor.as_str()),
        render::fenced(&subject, render::FENCE_MAX)
    );
    if typed != kind {
        line.push_str(&format!(" ({typed} is {kind}'s old name)"));
    }
    line.push_str("; ");
    line.push_str(&floor.scanned(&repo, kind));
    let warning = (!floor.found)
        .then(|| unseeded_warning(&repo, kind, claim.number))
        .flatten();
    if let Some(warning) = &warning {
        line.push('\n');
        line.push_str(warning);
    }
    let mut data = serde_json::to_value(&claim).expect("a claim serialises");
    data["formatted"] = json!(formatted);
    data["floor"] = json!(floor.highest);
    data["scanned"] = json!({
        "repo": repo.display().to_string(),
        "folders": floor.folders,
        "highest": floor.highest,
    });
    data["line"] = json!(line);
    if let Some(warning) = warning {
        data["warning"] = json!(warning);
    }
    Ok(data)
}

async fn release(
    state: &AppState,
    actor: &SeatId,
    caller: &CallerContext,
    args: &[String],
) -> Result<Value, Refusal> {
    let usage = "pij claim release <kind> <number> [--why <text>] [--project <slug>]";
    let call = Arguments::parse(args, &RELEASE_FLAGS, usage)?;
    let [kind, number] = call.positions.as_slice() else {
        return Err(Refusal::new("E-RS-ARG", format!("usage: {usage}")));
    };
    let kind = claims::canonical(kind);
    let number: u64 = number
        .parse()
        .map_err(|_| Refusal::new("E-RS-ARG", format!("{number:?} is not a number")))?;
    let (project, _) = project_and_repo(state, caller, call.get("project")).await?;
    let prime = project_prime(state, &project).await?;
    let reason = call
        .get("why")
        .unwrap_or_else(|| "released by hand".to_string());
    let outcome = state
        .services
        .governance
        .store()
        .release_claim(
            &ClaimKey {
                project: project.clone(),
                kind: kind.to_string(),
                number,
            },
            actor,
            prime.as_ref(),
            &reason,
            now()?,
        )
        .await
        .map_err(store_refusal)?;
    let named = format!("{kind} {} in {project}", claims::format(kind, number));
    match outcome {
        ReleaseOutcome::Released(claim) => {
            let mut data = serde_json::to_value(&claim).expect("a claim serialises");
            data["line"] = json!(format!(
                "{named} released by {}",
                render::seat(actor.as_str())
            ));
            Ok(data)
        }
        ReleaseOutcome::Unknown => {
            if let Some(current) = state
                .services
                .governance
                .store()
                .renamed_project(&project)
                .await
                .map_err(store_refusal)?
            {
                return Err(Refusal::new(
                    "E-RS-PROJECT-RENAMED",
                    format!("project {project:?} was renamed to {current:?}"),
                )
                .with_next(format!(
                    "pij claim release {} {number} --project {}",
                    pij_core::directory::shell_word(kind),
                    pij_core::directory::shell_word(&current)
                )));
            }
            Err(
                Refusal::new(E_CLAIM_UNKNOWN, format!("no claim for {named}"))
                    .with_next(format!("List them: pij claims --project {project}")),
            )
        }
        ReleaseOutcome::AlreadyReleased(claim) => Err(Refusal::new(
            E_CLAIM_RELEASED,
            format!(
                "{named} was already released, reason {}",
                render::fenced(
                    claim.release_reason.as_deref().unwrap_or_default(),
                    render::FENCE_MAX
                )
            ),
        )),
        ReleaseOutcome::NotOwner(claim) => Err(Refusal::new(
            "E-RS-OWNERSHIP",
            format!(
                "{named} is held by {}; only that seat or the prime releases it",
                render::seat(&claim.seat)
            ),
        )),
    }
}

async fn list(state: &AppState, caller: &CallerContext, args: &[String]) -> Result<Value, Refusal> {
    let usage = "pij claims [--project <slug>] [--open]";
    let call = Arguments::parse(args, &CLAIMS_FLAGS, usage)?;
    if !call.positions.is_empty() {
        return Err(Refusal::new("E-RS-ARG", format!("usage: {usage}")));
    }
    let (project, _) = project_and_repo(state, caller, call.get("project")).await?;
    let rows = state
        .services
        .governance
        .store()
        .claims(&project)
        .await
        .map_err(store_refusal)?;
    let claims: Vec<Value> = rows
        .iter()
        .filter(|claim| !call.open || claim.released_at.is_none())
        .map(|claim| {
            let mut row = serde_json::to_value(claim).expect("a claim serialises");
            row["formatted"] = json!(claims::format(&claim.kind, claim.number));
            row
        })
        .collect();
    let open = rows
        .iter()
        .filter(|claim| claim.released_at.is_none())
        .count();
    Ok(json!({"project": project, "open": open, "claims": claims}))
}

async fn delivered(
    state: &AppState,
    actor: &SeatId,
    caller: &CallerContext,
    args: &[String],
) -> Result<Value, Refusal> {
    let usage = "pij delivered <pr> [--repo <owner/name>] [--pm <seat>] [--project <slug>]";
    let call = Arguments::parse(args, &DELIVERED_FLAGS, usage)?;
    let [pr] = call.positions.as_slice() else {
        return Err(Refusal::new("E-RS-ARG", format!("usage: {usage}")));
    };
    let number: u64 = pr
        .trim_start_matches('#')
        .parse()
        .map_err(|_| Refusal::new("E-RS-ARG", format!("{pr:?} is not a PR number")))?;
    let (project, repo) = project_and_repo(state, caller, call.get("project")).await?;
    let named = match call.get("repo") {
        Some(text) => Some(gh::owner_name(text.trim()).ok_or_else(|| {
            Refusal::new(
                "E-RS-ARG",
                format!(
                    "--repo {}: not a GitHub owner/name",
                    render::fenced(&text, render::FENCE_MAX)
                ),
            )
        })?),
        None => None,
    };
    // The project's own repository is its checkout's origin. A PR in any
    // other repository is keyed by that repository, so it never reads as a
    // same-numbered PR of the project's own (the umx/Unimatrix #99 mix-up).
    let own = gh::github_repo(&repo);
    let other = named.clone().filter(|named| {
        !own.as_ref()
            .is_some_and(|own| own.eq_ignore_ascii_case(named))
    });
    let key = other
        .as_deref()
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let flag_pm = match call.get("pm") {
        Some(seat) => Some(live_seat(state, &seat).await?.ok_or_else(|| {
            Refusal::new(
                "E-RS-NOT-FOUND",
                format!("--pm {}: no live seat by that name", render::seat(&seat)),
            )
        })?),
        None => None,
    };

    let pulls = std::sync::Arc::clone(&state.services.gh);
    let read_from = repo.clone();
    let github = named.clone();
    let pull =
        tokio::task::spawn_blocking(move || pulls.view(&read_from, github.as_deref(), number))
            .await
            .map_err(|error| Refusal::new(E_GH, format!("the gh read failed: {error}")))??;
    // Every receipt names the repository it read, so a PR can't be taken
    // for a same-numbered one elsewhere.
    let read = named
        .clone()
        .or(own)
        .or_else(|| pull.url.as_deref().and_then(repo_of_url));
    let shown_pr = match &read {
        Some(read) => format!("{read}#{number}"),
        None => format!(
            "#{number} of the checkout at {}",
            render::caller_text(&repo.display().to_string())
        ),
    };
    if !pull.merged() {
        return Err(Refusal::new(
            E_NOT_MERGED,
            format!("PR {shown_pr} is {}, not merged", pull.state),
        )
        .with_next("Run `pij delivered` after the merge, once."));
    }
    let merge_commit = pull.merge_commit.clone().ok_or_else(|| {
        Refusal::new(
            E_GH,
            format!("PR {shown_pr} is merged but gh named no merge commit"),
        )
    })?;
    // F119: a project with no docs/project has no rows to deliver, so a
    // missing Delivers: line there reads as `none` (with a note), and the
    // holdings still end. Where docs/project exists, the line is required.
    let mut missing_line = None;
    let addresses = match claims::delivers(&pull.body) {
        Ok(addresses) => addresses,
        Err(claims::DeliversError::Missing) if !has_project_docs(&repo)? => {
            missing_line = Some(format!(
                "PR #{number} has no Delivers: line; {} has no {PROJECT_DOCS}, so it is read as `Delivers: none`",
                repo.display()
            ));
            Vec::new()
        }
        Err(error) => {
            return Err(Refusal::new(E_DELIVERS, format!("PR #{number}: {error}")));
        }
    };

    let (pm, pm_source) = match holder_pm(state, &project, &addresses).await? {
        Some(holder) => (Some(holder), "holder"),
        None => match flag_pm {
            Some(seat) => (Some(seat), "flag"),
            None => (None, "none"),
        },
    };
    // F122: the F-items the PR fixes, as strictly as Delivers:. A malformed
    // line refuses before anything is recorded; no line ends no F-item holding.
    let fixes = claims::fixes(&pull.body)
        .map_err(|error| Refusal::new(E_FIXES, format!("PR #{number}: {error}")))?;
    let mut notes: Vec<String> = missing_line.into_iter().collect();
    if let (Some(flag), Some(told)) = (call.get("pm"), &pm)
        && pm_source == "holder"
        && flag != told.as_str()
    {
        notes.push(format!(
            "--pm {} not used: {} holds the PM role for this workstream",
            render::seat(&flag),
            render::seat(told.as_str())
        ));
    }
    // A BRAKE, not a policy: claims and holdings are keyed by number alone,
    // so a PR in another repository releases none of them (removing this only
    // releases more, and could end the project's own #N's holdings).
    let releases: Vec<(String, u64)> = if other.is_some() {
        Vec::new()
    } else {
        claims::numbers_in_paths(pull.files.iter().map(String::as_str))
            .into_iter()
            .collect()
    };

    let record = DeliveryRecord {
        project: project.clone(),
        repo: key.clone(),
        pr: number,
        merge_commit: merge_commit.clone(),
        recorded_by: actor.to_string(),
        pm: pm.as_ref().map(ToString::to_string),
        addresses: addresses.iter().map(ToString::to_string).collect(),
        releases,
        at: now()?,
    };
    let store = state.services.governance.store().clone();
    let result = state
        .services
        .event_bus
        .publish_committed_batch(async move {
            let commit = store.record_delivery_committed(&record).await?;
            Ok((commit.events.clone(), commit))
        })
        .await;
    let commit = match result {
        Ok(commit) => commit,
        Err(error) => return Err(project_store_refusal(state, &project, error).await),
    };
    // Built after the record, so every PR recorded for a row is in its edit.
    let edits = edits(state, &project, &repo, &key, &pull, &addresses, &mut notes).await?;
    let plans: BTreeSet<u64> = claims::numbers_in_paths(pull.files.iter().map(String::as_str))
        .into_iter()
        .filter(|(kind, _)| kind == "plan")
        .map(|(_, number)| number)
        .collect();
    let fixes: BTreeSet<u64> = fixes.into_iter().collect();
    let ended = if other.is_some() {
        notes.push(format!(
            "no claim or holding released: PR {shown_pr} is not in {project}'s own repository ({}), and claims and holdings are keyed by number alone; release by hand",
            render::caller_text(&repo.display().to_string())
        ));
        Vec::new()
    } else {
        end_holdings(
            state,
            actor,
            &project,
            &repo,
            &pull,
            &merge_commit,
            &plans,
            &fixes,
            &mut notes,
        )
        .await?
    };

    // The card a replay names is the one the first record told (review of
    // #131, N001): a replay neither moves nor resends a delivery.
    let replay = commit.recorded.is_empty();
    let told_pm = if replay {
        commit.earlier_pm.clone()
    } else {
        pm.as_ref().map(ToString::to_string)
    };
    let told = if addresses.is_empty() {
        "it delivers no row (`Delivers: none`)".to_string()
    } else {
        match (replay, &told_pm) {
            (false, Some(pm)) => format!("posted on {}'s card", render::seat(pm)),
            (false, None) => {
                "no PM was told: no live pm holder for this workstream and no --pm".to_string()
            }
            (true, Some(pm)) => format!(
                "already recorded; {}'s card was told the first time",
                render::seat(pm)
            ),
            (true, None) => "already recorded; no PM was told the first time".to_string(),
        }
    };
    if replay
        && !addresses.is_empty()
        && let Some(requested) = &pm
        && told_pm.as_deref() != Some(requested.as_str())
    {
        notes.push(format!(
            "{} was not told: PR {shown_pr} was already recorded{}, and a replay does not resend it",
            render::seat(requested.as_str()),
            told_pm
                .as_deref()
                .map(|earlier| format!(" for {}", render::seat(earlier)))
                .unwrap_or_default()
        ));
    }
    let line = format!(
        "PR {shown_pr} ({}) delivered {} address(es) in {project}: {} new, {} already recorded; {} claim(s) released; {} holding(s) released; {told}",
        merge_commit.get(..12).unwrap_or(&merge_commit),
        addresses.len(),
        commit.recorded.len(),
        commit.already.len(),
        commit.released.len(),
        ended.len(),
    );
    Ok(json!({
        "project": project,
        "repo": read,
        "pr": number,
        "url": pull.url,
        "merge_commit": merge_commit,
        "addresses": addresses.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "recorded": commit.recorded,
        "already": commit.already,
        "released": commit.released,
        "pm": told_pm,
        "requested_pm": pm,
        "pm_source": pm_source,
        "earlier_pm": commit.earlier_pm,
        "event_seq": commit.events.first().and_then(|event| event.seq).map(|seq| seq.0),
        "edits": edits,
        "holdings": ended,
        "notes": notes,
        "line": line,
    }))
}

/// `owner/name` of a `https://github.com/<owner>/<name>/pull/<n>` URL.
fn repo_of_url(url: &str) -> Option<String> {
    let path = url.strip_prefix("https://github.com/")?;
    let mut parts = path.splitn(3, '/');
    let (owner, name) = (parts.next()?, parts.next()?);
    gh::owner_name(&format!("{owner}/{name}"))
}

/// End the holdings PR `number` finished (plan 215, F70): `reviewer`,
/// `security` and `performance` keyed by the PR, `coder` keyed by each plan
/// the PR's files deliver, and `coder/f<N>` for each F-item its `Fixes:` line
/// names (F122; no line, no F-item holding ends). The plan paths select which coder holdings
/// end; they are not proof the plan's work is complete. One writer commit for
/// all of them, never one per holding, and none when nothing is open, so a
/// re-run is a no-op. A holding the store lists but the holders document does
/// not is left alone and named in `notes`. Each live seat's window then
/// follows what it still holds.
///
/// # Errors
/// A writer refusal, naming the re-run that finishes it: the delivery is
/// already recorded, and the holdings are read from the store each time.
#[allow(clippy::too_many_arguments)]
async fn end_holdings(
    state: &AppState,
    actor: &SeatId,
    project: &str,
    repo: &Path,
    pull: &PullRequest,
    merge_commit: &str,
    plans: &BTreeSet<u64>,
    fixes: &BTreeSet<u64>,
    notes: &mut Vec<String>,
) -> Result<Vec<HoldingReceipt>, Refusal> {
    let number = pull.number;
    // Releases are bound to the work the PR ended: only a holding that began
    // before the merge ends (review of #168). A holding assigned later is new
    // work under the same key and stays, so a re-run never ends it, while a
    // retry after a refused first run still ends what predates the merge.
    // mergedAt is GitHub's clock and `from` is this machine's: skew only
    // matters for a holding assigned within seconds of the merge, which is
    // accepted.
    // The store read here is outside the writer lock, so each target is
    // pinned to its exact holding: a release and post-merge reassignment that
    // land before the writer runs leave the new holding open, named.
    let Some(merged) = pull
        .merged_at
        .as_deref()
        .and_then(crate::community::holders::parse_time)
    else {
        notes.push(format!(
            "no holding released: gh gave no merge time for PR #{number}, so pij cannot tell its work from later work; release by hand"
        ));
        return Ok(Vec::new());
    };
    let (targets, later) = state
        .services
        .directory
        .finished_by(project, number, plans, fixes, merged)
        .await?;
    notes.extend(later);
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let why = format!(
        "PR #{number} merged ({})",
        merge_commit.get(..12).unwrap_or(merge_commit)
    );
    let released = match state
        .services
        .directory
        .release_many(
            project,
            repo.to_path_buf(),
            targets,
            actor,
            &why,
            Unmatched::Skip,
        )
        .await
    {
        Ok(released) => released,
        Err(refusal) if refusal.code == E_NOT_HELD => {
            notes.push(format!("no holding released: {}", refusal.message));
            return Ok(Vec::new());
        }
        Err(refusal) => {
            return Err(Refusal::new(
                refusal.code,
                format!(
                    "PR #{number}'s delivery is recorded, but its holdings were not released: {}",
                    refusal.message
                ),
            )
            .with_next(format!(
                "Run `pij delivered {number}` again: it ends the holdings still open"
            )));
        }
    };
    notes.extend(
        released
            .skipped
            .iter()
            .map(|skipped| format!("holding left open: {skipped}")),
    );
    let mut receipts = released.receipts;
    super::directory::windows_after_release(state, &mut receipts).await;
    Ok(receipts)
}

/// The folder whose PRDs and workstreams a `Delivers:` line addresses.
const PROJECT_DOCS: &str = "docs/project";

/// Whether the project's checkout has [`PROJECT_DOCS`], read in-process. Only
/// a folder that is not there is absent: a read that fails refuses, so the
/// `Delivers:` line stays required unless pij can see it isn't needed.
fn has_project_docs(repo: &Path) -> Result<bool, Refusal> {
    match std::fs::symlink_metadata(repo.join(PROJECT_DOCS)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Refusal::new(
            E_DELIVERS,
            format!(
                "cannot tell whether {} has {PROJECT_DOCS} ({error}), so the Delivers: line is required",
                repo.display()
            ),
        )),
    }
}

/// The live holder of the project's `pm-<workstream>` role for the workstreams
/// (or roadmaps, their old name) the addresses' steps belong to, when exactly
/// one seat holds them.
async fn holder_pm(
    state: &AppState,
    project: &str,
    addresses: &[Address],
) -> Result<Option<SeatId>, Refusal> {
    let roles: BTreeSet<String> = addresses
        .iter()
        .filter_map(Address::workstream)
        .map(|workstream| format!("pm-{}", claims::format("workstream", workstream)))
        .collect();
    if roles.is_empty() {
        return Ok(None);
    }
    let holdings = state
        .services
        .governance
        .store()
        .assignments(project)
        .await
        .map_err(store_refusal)?;
    let mut holders = BTreeSet::new();
    for holding in holdings
        .iter()
        .filter(|holding| holding.to.is_none() && roles.contains(&holding.role))
    {
        if let Some(seat) = live_seat(state, &holding.seat).await? {
            holders.insert(seat);
        }
    }
    Ok(match holders.len() {
        1 => holders.into_iter().next(),
        _ => None,
    })
}

async fn live_seat(state: &AppState, seat: &str) -> Result<Option<SeatId>, Refusal> {
    let id = SeatId::from(seat);
    let found = state
        .services
        .registry
        .get(&id)
        .await
        .map_err(store_refusal)?;
    Ok(found
        .filter(|descriptor| descriptor.tombstoned_at.is_none())
        .map(|descriptor| descriptor.id))
}

/// The `ddocs set` edits for the PM's next docs PR: each requirement's
/// `delivered_by` gains every PR recorded for it that the cell does not name
/// yet (so edits printed for several merges before the docs PR never drop one,
/// F002), and each step's `plan` names the PR's plan folder. Current values are
/// read in-process from the project's checkout; a cell that cannot be read is
/// never replaced, only noted (F003).
async fn edits(
    state: &AppState,
    project: &str,
    repo: &Path,
    key: &str,
    pull: &PullRequest,
    addresses: &[Address],
    notes: &mut Vec<String>,
) -> Result<Vec<Edit>, Refusal> {
    let plans = claims::plan_folders(pull.files.iter().map(String::as_str));
    let mut edits = Vec::new();
    for address in addresses {
        let document = match std::fs::read_to_string(repo.join(&address.path)) {
            Ok(text) => serde_json::from_str::<Value>(&text)
                .map_err(|error| format!("is not JSON ({error})")),
            Err(error) => Err(format!("cannot be read ({error})")),
        };
        let current = |field: &str| match &document {
            Ok(document) => claims::cell(document, &address.section, &address.id, field),
            Err(why) => Cell::Unknown(why.clone()),
        };
        let skipped = |field: &str, why: &str| {
            format!(
                "{address}: no {field} edit printed: {} in {} {why}, and replacing a cell pij cannot see could erase what it holds; set it by hand",
                address.path,
                repo.display()
            )
        };
        match address.section.as_str() {
            "requirements" => {
                let existing = match current("delivered_by") {
                    Cell::Unknown(why) => {
                        notes.push(skipped("delivered_by", &why));
                        continue;
                    }
                    Cell::Text(text) => text,
                    Cell::Empty => String::new(),
                };
                let mut prs = state
                    .services
                    .governance
                    .store()
                    .delivered_prs(project, &address.to_string())
                    .await
                    .map_err(store_refusal)?;
                let this = pij_store::claims::pr_reference(key, pull.number);
                if !prs.contains(&this) {
                    prs.push(this);
                }
                match claims::delivered_by(&existing, &prs) {
                    Some(value) => edits.push(Edit::set(address, "delivered_by", value)),
                    None => notes.push(format!(
                        "{address}: delivered_by already names every recorded PR"
                    )),
                }
            }
            "steps" => match plans.iter().collect::<Vec<_>>().as_slice() {
                [plan] if !claims::is_plain_folder(plan) => notes.push(format!(
                    "{address}: the PR's plan folder ({}) can't be recorded as it is; set its plan by hand",
                    claims::shown_folder(plan)
                )),
                [plan] => match current("plan") {
                    Cell::Unknown(why) => notes.push(skipped("plan", &why)),
                    Cell::Text(text) if text == **plan => {}
                    _ => edits.push(Edit::set(address, "plan", (*plan).clone())),
                },
                [] => notes.push(format!(
                    "{address}: the PR touches no docs/plans/NNN-* folder; set its plan by hand"
                )),
                _ => notes.push(format!(
                    "{address}: the PR touches several plan folders ({}); set its plan by hand",
                    plans
                        .iter()
                        .map(|plan| claims::shown_folder(plan))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            },
            _ => notes.push(format!(
                "{address}: recorded; no edit is printed for a {} row",
                address.section
            )),
        }
    }
    Ok(edits)
}

/// The highest number of `kind` already in the project's main checkout, read
/// in-process (no launch), and whether any of its [`claims::seed_folders`]
/// exists, under any spelling ([`spellings`]); 0 when none does. A checkout or
/// folder that exists but cannot be read refuses: an unread folder is not an
/// empty one (review of #131, F001).
///
/// A POLICY: the scan decides the number. Reading every spelling (`prds`,
/// `prd`, `PRD`) can only raise it, to past the highest across all of them,
/// never hand out a number a folder already holds.
fn floor(repo: &Path, kind: &str) -> Result<Floor, Refusal> {
    let unreadable = |path: &Path, error: std::io::Error| {
        Refusal::new(
            E_CLAIM_SCAN,
            format!(
                "cannot read {} to find the highest {kind} number ({error}); nothing was claimed",
                path.display()
            ),
        )
        .with_next("Make the project's checkout readable by the daemon (or fix its recorded repo), then claim again.")
    };
    std::fs::read_dir(repo).map_err(|error| unreadable(repo, error))?;
    let mut floor = Floor::default();
    for folder in claims::seed_folders(kind) {
        let dirs =
            spellings(repo, kind, &folder).map_err(|(path, error)| unreadable(&path, error))?;
        for dir in dirs {
            if let Some(highest) =
                highest_in(&dir, kind).map_err(|error| unreadable(&dir, error))?
            {
                floor.highest = floor.highest.max(highest);
                floor.found = true;
                floor
                    .folders
                    .push(dir.strip_prefix(repo).unwrap_or(&dir).display().to_string());
            }
        }
    }
    Ok(floor)
}

/// Every directory under `repo` that spells `folder`: its parent as written,
/// its last segment by [`claims::names_folder`] (`docs/project/prds` finds
/// `prds`, `prd` and `PRD`). Empty when the parent is absent. One read of the
/// parent, and one `stat` per entry whose name matches, in-process.
///
/// An entry is skipped only when its metadata PROVES it is not a directory
/// (or it vanished); a `stat` that fails otherwise (a parent readable but not
/// searchable) refuses, as main's direct read did: an unread folder is not an
/// empty one (review R342-F001).
fn spellings(
    repo: &Path,
    kind: &str,
    folder: &str,
) -> Result<Vec<std::path::PathBuf>, (std::path::PathBuf, std::io::Error)> {
    let (parent, last) = folder.rsplit_once('/').unwrap_or(("", folder));
    let parent = repo.join(parent);
    let entries = match std::fs::read_dir(&parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err((parent, error)),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| (parent.clone(), error))?;
        if !claims::names_folder(kind, last, &entry.file_name().to_string_lossy()) {
            continue;
        }
        let path = entry.path();
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => dirs.push(path),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err((path, error)),
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// What the checkout says about a kind's next number.
#[derive(Debug, Default, PartialEq, Eq)]
struct Floor {
    /// The highest number in the kind's seed folders.
    highest: u64,
    /// Whether any seed folder exists.
    found: bool,
    /// The folders read, relative to the checkout, under the spelling found.
    folders: Vec<String>,
}

impl Floor {
    /// What a claim says it read, so a wrong checkout or folder shows before
    /// the number is used (UMX-CLAIM-PRD-REPO): the folders, the checkout and
    /// the highest number there, or that none of the folders exists. The
    /// checkout is the path a caller recorded with the project, so fenced.
    fn scanned(&self, repo: &Path, kind: &str) -> String {
        let repo = render::caller_text(&repo.display().to_string());
        if self.folders.is_empty() {
            return format!(
                "read {repo}: no {} there, so only earlier claims set the number",
                claims::seed_folders(kind).join(" or "),
            );
        }
        let highest = if self.highest == 0 {
            "none numbered".to_string()
        } else {
            claims::format(kind, self.highest)
        };
        format!(
            "read {} in {repo}: highest {kind} there {highest}",
            self.folders.join(", "),
        )
    }
}

/// The highest `kind` number among `dir`'s entries (0 when none is
/// numbered); `None` when `dir` is absent.
fn highest_in(dir: &Path, kind: &str) -> std::io::Result<Option<u64>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut highest = 0;
    for entry in entries {
        if let Some(number) = claims::number_in_name(kind, &entry?.file_name().to_string_lossy()) {
            highest = highest.max(number);
        }
    }
    Ok(Some(highest))
}

/// A warning when `docs/<kind>` or `docs/<kind>s` (any spelling) already holds
/// `number` or above (F171). Read only when no seed folder exists, and only to
/// warn: it never sets the number and never refuses, so a folder it cannot
/// read warns nothing.
fn unseeded_warning(repo: &Path, kind: &str, number: u64) -> Option<String> {
    claims::warn_folders(kind)
        .into_iter()
        .filter_map(|folder| spellings(repo, kind, &folder).ok())
        .flatten()
        .filter_map(|dir| {
            let highest = highest_in(&dir, kind).ok().flatten()?;
            let shown = dir.strip_prefix(repo).unwrap_or(&dir).display().to_string();
            (highest >= number).then_some((highest, shown))
        })
        .max()
        .map(|(highest, folder)| claims::unseeded_warning(kind, number, &folder, highest))
}

async fn project_prime(state: &AppState, project: &str) -> Result<Option<SeatId>, Refusal> {
    Ok(state
        .services
        .governance
        .store()
        .list_projects()
        .await
        .map_err(store_refusal)?
        .into_iter()
        .find(|candidate| candidate.slug == project)
        .and_then(|project| project.prime_id))
}

fn now() -> Result<u64, Refusal> {
    system_time_ms().map_err(store_refusal)
}

fn store_refusal(error: pij_core::error::PijError) -> Refusal {
    Refusal::new("E-RS-STORE", error.to_string())
}

async fn project_store_refusal(
    state: &AppState,
    project: &str,
    error: pij_core::error::PijError,
) -> Refusal {
    if let Ok(Some(current)) = state
        .services
        .governance
        .store()
        .renamed_project(project)
        .await
    {
        return Refusal::new(
            "E-RS-PROJECT-RENAMED",
            format!("project {project:?} was renamed to {current:?}"),
        )
        .with_next(format!(
            "Retry against {}",
            pij_core::directory::shell_word(&current)
        ));
    }
    store_refusal(error)
}

pub(super) fn refused(command: &str, refusal: &Refusal) -> Response {
    let status = match refusal.code {
        "E-RS-ARG" | "E-RS-UNPORTED" | E_DELIVERS | E_FIXES => StatusCode::BAD_REQUEST,
        "E-RS-OWNERSHIP" => StatusCode::FORBIDDEN,
        "E-RS-NOT-FOUND" | E_CLAIM_UNKNOWN => StatusCode::NOT_FOUND,
        "E-RS-STORE" | E_GH | E_GH_MISSING | E_GH_AUTH => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::CONFLICT,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|token| (*token).to_string()).collect()
    }

    #[test]
    fn arguments_take_their_verbs_flags_and_refuse_others() {
        let call = Arguments::parse(
            &argv(&["plan", "--for", "claims", "--project=pij", "--json"]),
            &CLAIM_FLAGS,
            "u",
        )
        .unwrap();
        assert_eq!(call.positions, ["plan"]);
        assert_eq!(call.get("for").as_deref(), Some("claims"));
        assert_eq!(call.get("project").as_deref(), Some("pij"));
        assert_eq!(
            Arguments::parse(&argv(&["plan", "--pm", "x"]), &CLAIM_FLAGS, "u")
                .unwrap_err()
                .code,
            "E-RS-ARG"
        );
        assert_eq!(
            Arguments::parse(&argv(&["plan", "--for"]), &CLAIM_FLAGS, "u")
                .unwrap_err()
                .message,
            "--for requires a value"
        );
        assert!(
            Arguments::parse(&argv(&["--open"]), &CLAIMS_FLAGS, "u")
                .unwrap()
                .open
        );
        assert!(Arguments::parse(&argv(&["--open"]), &CLAIM_FLAGS, "u").is_err());
    }

    #[test]
    fn the_floor_is_the_highest_number_in_the_kinds_folders() {
        let root = pij_testkit::fresh_dir("pij-claims-floor");
        for dir in [
            "docs/plans/190-a",
            "docs/plans/archive/195-b",
            "docs/plans/notes",
            "crates/store/migrations",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("crates/store/migrations/0032_x.sql"), "").unwrap();
        let highest = |kind: &str| floor(&root, kind).unwrap().highest;
        assert_eq!(highest("plan"), 195);
        assert_eq!(highest("migration"), 32);
        assert_eq!(highest("prd"), 0, "an absent folder is empty");
        assert_eq!(highest("adr"), 0);
        assert_eq!(
            floor(&root.join("missing"), "plan").unwrap_err().code,
            E_CLAIM_SCAN,
            "a checkout that is not there is not an empty one"
        );

        // F171: any other kind is seeded from docs/project/<kind> or
        // docs/project/<kind>s, files and folders alike. A known kind never
        // reads them.
        for dir in [
            "docs/project/usage/003-folder",
            "docs/project/benchmarks",
            "docs/project/plans/400-not-a-plan",
            "docs/adrs",
        ] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in [
            "docs/project/usage/001-a.md",
            "docs/project/usage/019-b.md",
            "docs/project/usage/README.md",
            "docs/project/benchmarks/007-c.md",
            "docs/adrs/012-d.md",
        ] {
            std::fs::write(root.join(file), "").unwrap();
        }
        let usage = floor(&root, "usage").unwrap();
        assert_eq!((usage.highest, usage.found), (19, true));
        assert_eq!(highest("benchmark"), 7, "the plural shape");
        assert_eq!(highest("plan"), 195, "known kinds as before");
        assert_eq!(
            floor(&root, "adr").unwrap(),
            Floor::default(),
            "docs/adrs only ever warns"
        );
        let warned = unseeded_warning(&root, "adr", 12).expect("012 is taken");
        assert!(warned.starts_with("warning: docs/adrs already holds numbers up to 012"));
        assert_eq!(unseeded_warning(&root, "adr", 13), None, "past it");
        let _ = std::fs::remove_dir_all(root);
    }

    /// `prd` and `PRD` side by side (a case-sensitive filesystem; on default
    /// APFS they are one folder): the highest across both, never the first
    /// found. Either way 097 is the floor, so the next claim cannot reuse it.
    #[test]
    fn both_spellings_of_a_folder_count_and_the_highest_wins() {
        let root = pij_testkit::fresh_dir("pij-claims-spellings");
        std::fs::create_dir_all(root.join("docs/project/PRD/090-a")).unwrap();
        std::fs::create_dir_all(root.join("docs/project/prd/097-b")).unwrap();
        std::fs::create_dir_all(root.join("docs/project/Prds/093-c")).unwrap();
        let names: Vec<String> = std::fs::read_dir(root.join("docs/project"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|name| name == "Prds"), "{names:?}");
        let prd = floor(&root, "prd").unwrap();
        assert_eq!(
            (prd.highest, prd.found),
            (97, true),
            "spellings present: {names:?}"
        );
        // A file named like the folder is not the folder.
        std::fs::write(root.join("docs/project/prdS"), "").ok();
        assert_eq!(floor(&root, "prd").unwrap().highest, 97);
        let _ = std::fs::remove_dir_all(root);
    }

    /// UMX-CLAIM-PRD-REPO: a claim says which checkout and folder it read and
    /// the highest number there, so a number from the wrong repo shows at once.
    #[test]
    fn a_claim_names_the_checkout_folder_and_highest_it_read() {
        let root = pij_testkit::fresh_dir("pij-claims-scanned");
        std::fs::create_dir_all(root.join("docs/project/prds/001-concept")).unwrap();
        let read = floor(&root, "prd").unwrap();
        assert_eq!(read.folders, ["docs/project/prds"]);
        assert_eq!(
            read.scanned(&root, "prd"),
            format!(
                "read docs/project/prds in {:?}: highest prd there 001",
                root.display().to_string()
            )
        );
        let none = floor(&root, "blueprint").unwrap();
        assert_eq!(
            none.scanned(&root, "blueprint"),
            format!(
                "read {:?}: no docs/project/blueprints there, so only earlier claims set the number",
                root.display().to_string()
            )
        );
        std::fs::create_dir_all(root.join("docs/project/workshops")).unwrap();
        assert!(
            floor(&root, "workshop")
                .unwrap()
                .scanned(&root, "workshop")
                .ends_with(": highest workshop there none numbered")
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
