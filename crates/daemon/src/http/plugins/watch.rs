use super::*;
use pij_core::background::BackgroundJob;
use pij_store::SqliteOrchestration;
use sha2::{Digest, Sha256};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;

pub(super) struct Approved {
    pub command: Option<Script>,
    pub watch: Option<Script>,
    pub digest: String,
}

pub(super) async fn scripts(repo: &Path, p: &Plugin) -> Result<Approved, Refusal> {
    let (root, p) = (repo.to_owned(), p.clone());
    spawn_blocking(move || {
        let load = |args: &Vec<String>| Script::load(&root, args);
        let command = p.command.as_ref().map(load).transpose()?;
        let watch = p.watch.as_ref().map(load).transpose()?;
        let digest = match (&command, &watch) {
            (Some(c), None) => c.digest.clone(),
            (c, Some(w)) => format!(
                "{:x}",
                Sha256::digest(format!(
                    "watch:{}:{}",
                    w.digest,
                    c.as_ref().map_or("", |c| &c.digest)
                ))
            ),
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        };
        io::Result::Ok(Approved {
            command,
            watch,
            digest,
        })
    })
    .await
    .map_err(error)?
    .map_err(|_| error("expected a readable script with a shebang inside the checkout"))
}

pub(crate) struct Watch {
    pub project: String,
    pub name: String,
    pub repo: PathBuf,
    pub digest: String,
    pub(super) script: Script,
    pub(super) status: Status,
}

impl Watch {
    pub(crate) fn prepare(
        &self,
        cmd: &mut std::process::Command,
        job: &BackgroundJob,
    ) -> io::Result<()> {
        let path = Path::new(&job.out_path).with_extension("script");
        let previous = path.with_extension("previous");
        let write = |path: &Path, bytes: &[u8], mode| {
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(mode)
                .open(path)?
                .write_all(bytes)
        };
        write(&path, &self.script.bytes, 0o700)?;
        if let Some(text) = &self.status.delivered {
            write(&previous, text.as_bytes(), 0o600)?;
        }
        // Replace the gated shell with the watcher: the persisted PID and
        // process group survive exec, with no extra waiting shell per plugin.
        cmd.args([
            "-c",
            r#"trap '' HUP
umask 077
: > "$PIJ_BG_EXIT.ready" || exit 125
IFS= read -r gate && test "$gate" = start || exit 125
exec </dev/null
exec "$@""#,
            "watch",
        ])
        .arg(path)
        .args(&self.script.args)
        .env(
            "PIJ_FYI_PREVIOUS",
            if self.status.unread {
                "unread"
            } else if self.status.delivered.is_some() {
                "delivered"
            } else {
                "none"
            },
        )
        .env(
            "PIJ_FYI_LAST_DELIVERED_MS",
            self.status
                .delivered_ms
                .map(|n| n.to_string())
                .unwrap_or_default(),
        )
        .env(
            "PIJ_FYI_LAST_DELIVERED_FILE",
            if self.status.delivered.is_some() {
                previous
            } else {
                PathBuf::new()
            },
        );
        Ok(())
    }
    pub(crate) fn cleanup(job: &BackgroundJob) {
        for ext in ["previous", "script"] {
            let _ = std::fs::remove_file(Path::new(&job.out_path).with_extension(ext));
        }
    }
}

pub(crate) async fn watch_approved(
    store: &SqliteOrchestration,
    state: &Path,
    project: &str,
    name: &str,
    digest: &str,
) -> pij_core::error::Result<bool> {
    let Some(root) = store
        .project(project)
        .await?
        .and_then(|p| p.repo)
        .map(PathBuf::from)
    else {
        return Ok(false);
    };
    let config = Plugins::new(state).config(&root).await;
    let Ok(cfg) = config else { return Ok(false) };
    let Some(p) = cfg.plugin.get(name) else {
        return Ok(false);
    };
    if p.enabled != Some(true) || p.watch.is_none() {
        return Ok(false);
    }
    let status = store.plugin_status(project, name, None).await?;
    Ok(status.approval.as_deref() == Some(digest)
        && scripts(&root, p).await.is_ok_and(|a| a.digest == digest))
}

pub(super) async fn start(
    services: &Services,
    project: &str,
    repo: &Path,
    name: &str,
    p: &Plugin,
    status: &Status,
) -> Result<(), Refusal> {
    if status.watch_retry_ms > system_time_ms().map_err(error)? as i64 {
        return Ok(());
    }
    let approved = scripts(repo, p).await?;
    if status.approval.as_ref() != Some(&approved.digest) {
        return Err(unapproved(name));
    }
    if let Some(script) = approved.watch {
        services
            .background
            .ensure_watch(&Watch {
                project: project.into(),
                name: name.into(),
                repo: repo.into(),
                status: status.clone(),
                script,
                digest: approved.digest,
            })
            .await
            .map_err(error)?;
    }
    Ok(())
}

pub(super) fn unapproved(name: &str) -> Refusal {
    error(format!(
        "not approved; review the script then run `pij fyi-plugins approve {name}`"
    ))
}
