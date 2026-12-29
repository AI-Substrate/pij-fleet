//! Turn-end scheduling and the machine-local `pij fyi-plugins` command.
mod config;
mod custom;
mod health;
mod watch;
pub(crate) use watch::{Watch, watch_approved};
#[cfg(test)]
mod tests;

use axum::extract::{Json, State};
use axum::http::StatusCode;
use axum::response::Response;
use pij_core::model::{Envelope, SeatId};
use pij_store::plugins::Status;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::spawn_blocking;

use super::{
    AppState, claims, directory::project_and_repo, envelope, governance::GovernanceRequest,
    system_time_ms,
};
use crate::{Services, community::Refusal};
use config::{Config, HEALTH, Plugin};
use custom::{Script, read_file};

type Lock = Arc<tokio::sync::Mutex<()>>;
pub(crate) struct Plugins {
    state: PathBuf,
    locks: Mutex<HashMap<(String, String), Lock>>,
}

impl Plugins {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            state: state.into(),
            locks: Mutex::default(),
        }
    }
    fn lock(&self, project: &str, name: &str) -> Lock {
        let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        locks
            .entry((project.into(), name.into()))
            .or_default()
            .clone()
    }
    async fn config(&self, repo: &Path) -> Result<Config, Refusal> {
        let (state, root) = (self.state.clone(), repo.to_owned());
        spawn_blocking(move || Config::read(&state, &root))
            .await
            .map_err(error)
    }
}

fn error(e: impl std::fmt::Display) -> Refusal {
    Refusal::new("E-RS-PLUGIN", e.to_string())
}

pub(super) fn turn(services: &Services, seat: SeatId) {
    let services = services.clone();
    tokio::spawn(async move {
        if let Err(e) = schedule(&services, &seat).await {
            eprintln!("pij-fyi-plugins: {e}");
        }
    });
}

async fn schedule(services: &Services, seat: &SeatId) -> Result<(), Refusal> {
    let store = services.watchdogs();
    for (project, root, warned) in store.plugin_projects(seat).await.map_err(error)? {
        let repo = PathBuf::from(root);
        if !repo.is_absolute() {
            continue;
        }
        let config = services.plugins.config(&repo).await?;
        let now = system_time_ms().map_err(error)? as i64;
        if warned || !config.errors.is_empty() {
            store
                .plugin_result(
                    &project,
                    ":config",
                    now,
                    0,
                    &config.errors.join("; "),
                    !config.errors.is_empty(),
                )
                .await
                .map_err(error)?;
        }
        for (name, plugin) in config.plugin {
            if plugin.enabled != Some(true) {
                continue;
            }
            let lock = services.plugins.lock(&project, &name);
            let counted = store
                .plugin_status(&project, &name, Some(now))
                .await
                .map_err(error)?;
            if !plugin.due(&counted, now) && plugin.watch.is_none() {
                continue;
            }
            let Ok(guard) = lock.try_lock_owned() else {
                continue;
            };
            // A concurrent report may have consumed this turn before we
            // acquired the lock. Never spend the same elapsed period twice.
            let status = store
                .plugin_status(&project, &name, None)
                .await
                .map_err(error)?;
            let (services, repo, project) = (services.clone(), repo.clone(), project.clone());
            tokio::spawn(async move {
                let _guard = guard;
                let watch = if plugin.watch.is_some() {
                    watch::start(&services, &project, &repo, &name, &plugin, &status).await
                } else {
                    Ok(())
                };
                let report = match watch {
                    Err(e) => Err(e),
                    Ok(()) if !plugin.due(&status, now) => return,
                    Ok(()) => execute(&services.plugins, &repo, &name, &plugin, &status).await,
                };
                let (body, warning) = match report {
                    Ok(body) => (body, false),
                    Err(e) => (format!("{name}: {}", e.message), true),
                };
                if let Err(e) = services
                    .watchdogs()
                    .plugin_result(&project, &name, now, status.turns, &body, warning)
                    .await
                {
                    eprintln!("pij-fyi-plugins: {e}");
                }
            });
        }
    }
    Ok(())
}

async fn execute(
    plugins: &Plugins,
    repo: &Path,
    name: &str,
    p: &Plugin,
    status: &Status,
) -> Result<String, Refusal> {
    if name == HEALTH {
        let (repo, n, previous) = (repo.to_owned(), p.largest.unwrap_or(3), status.clone());
        return spawn_blocking(move || health::run(&repo, n, &previous))
            .await
            .map_err(error);
    }
    let approved = watch::scripts(repo, p).await?;
    if status.approval.as_ref() != Some(&approved.digest) {
        return Err(watch::unapproved(name));
    }
    let script = approved.command.ok_or_else(|| error("no report command"))?;
    let text = script
        .run(&plugins.state, repo, Duration::from_secs(5), status)
        .await
        .map_err(error)?;
    if text.is_empty() {
        return Ok(text);
    }
    Ok(format!("{name}: {text}"))
}

pub(super) async fn handle(
    State(state): State<AppState>,
    Json(request): Json<GovernanceRequest>,
) -> Response {
    let cmd = "pij fyi-plugins";
    match command(&state, request).await {
        Ok(data) => envelope(StatusCode::OK, &Envelope::ok(cmd, data)),
        Err(e) => claims::refused(cmd, &e),
    }
}

async fn command(state: &AppState, request: GovernanceRequest) -> Result<Value, Refusal> {
    let call = claims::Arguments::parse(
        request.argv.get(1..).unwrap_or_default(),
        &["project", "text"],
        "pij fyi-plugins [list|run NAME|approve NAME|fire NAME [--text TEXT]] [--project SLUG]",
    )?;
    let (project, _) = project_and_repo(state, &request.caller, call.get("project")).await?;
    let result = run_command(state, &call, &project).await;
    if result.is_err()
        && let Ok(Some(current)) = state.services.watchdogs().renamed_project(&project).await
    {
        return Err(Refusal::new(
            "E-RS-PROJECT-RENAMED",
            format!("project {project:?} was renamed"),
        )
        .with_next(format!(
            "Retry against {}",
            pij_core::directory::shell_word(&current)
        )));
    }
    result
}

async fn run_command(
    state: &AppState,
    call: &claims::Arguments,
    project: &str,
) -> Result<Value, Refusal> {
    let services = &state.services;
    let store = services.watchdogs();
    let repo = store
        .project(project)
        .await
        .map_err(error)?
        .and_then(|p| p.repo)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or_else(|| error("project needs a recorded main checkout"))?;
    let config = services.plugins.config(&repo).await?;
    let now = system_time_ms().map_err(error)? as i64;
    let args = call
        .positions
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>();
    match args.as_slice() {
        [] | ["list"] => {
            let mut lines = config.errors;
            let mut rows = Vec::new();
            for (name, p) in config.plugin {
                let status = store
                    .plugin_status(project, &name, None)
                    .await
                    .map_err(error)?;
                let left = p
                    .every_turns
                    .filter(|n| *n > 0)
                    .map(|n| (n - status.turns).max(0));
                let last = match status.result.as_deref() {
                    None => "never",
                    Some("") => "silent",
                    Some(text) => text,
                };

                let settings = json!({"enabled":p.enabled,"every_turns":p.every_turns,"every":p.every,"largest":p.largest,"command":p.command,"watch":p.watch,"on_event":p.on_event});
                let summary = p
                    .sources
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{k}={} ({v})",
                            pij_core::render::line(&settings[*k].to_string())
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!(
                    "{name}: {summary}; turns left: {}; last: {last}",
                    left.map_or("-".into(), |n| n.to_string())
                ));
                rows.push(json!({"name":name,"settings":settings,"sources":p.sources,"turns_left":left,"since_ms":status.since_ms,"last":status.result}));
            }
            Ok(json!({"plugins":rows,"text":lines.join("\n")}))
        }
        [action @ ("approve" | "run" | "fire"), name] => {
            let p = config
                .plugin
                .get(*name)
                .ok_or_else(|| error("unknown plugin"))?;
            if *action == "fire" && p.on_event != Some(true) {
                return Err(error("set on_event = true to allow named events"));
            }
            if let Some(text) = call.flags.get("text") {
                if *action != "fire"
                    || text.trim().is_empty()
                    || text.len() > crate::background::EMIT_TEXT_MAX
                {
                    return Err(error("fire --text needs non-empty text up to 16 KiB"));
                }
                if p.enabled != Some(true) {
                    return Err(error("plugin disabled"));
                }
                // A text event runs no code. It must not be refused simply
                // because a scheduled snapshot is in flight.
                services
                    .background
                    .fire_plugin(project, name, text.clone())
                    .await
                    .map_err(error)?;
                return Ok(json!({"text":format!("held {name} for the project prime")}));
            }
            let _guard = services
                .plugins
                .lock(project, name)
                .try_lock_owned()
                .map_err(|_| error("plugin busy"))?;
            if *action == "approve" {
                let script = watch::scripts(&repo, p).await?;
                store
                    .approve_plugin(project, name, &script.digest, now)
                    .await
                    .map_err(error)?;
                if p.enabled == Some(true) && p.watch.is_some() {
                    let status = store
                        .plugin_status(project, name, None)
                        .await
                        .map_err(error)?;
                    watch::start(services, project, &repo, name, p, &status).await?;
                }
                return Ok(json!({"text":format!("approved {name} {}",script.digest)}));
            }
            if p.enabled != Some(true) {
                return Err(error("plugin disabled"));
            }
            let status = store
                .plugin_status(project, name, None)
                .await
                .map_err(error)?;
            if *action == "fire" {
                let text = execute(&services.plugins, &repo, name, p, &status).await?;
                if text.is_empty() {
                    return Ok(json!({"text":""}));
                }
                services
                    .background
                    .fire_plugin(project, name, text)
                    .await
                    .map_err(error)?;
                return Ok(json!({"text":format!("held {name} for the project prime")}));
            }
            Ok(json!({"text":execute(&services.plugins,&repo,name,p,&status).await?}))
        }
        _ => Err(error(
            "usage: pij fyi-plugins [list|run NAME|approve NAME|fire NAME [--text TEXT]] [--project SLUG]",
        )),
    }
}
