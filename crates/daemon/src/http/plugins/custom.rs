use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

pub(super) fn read_file(path: &Path) -> io::Result<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

pub(super) struct Script {
    pub digest: String,
    pub(super) bytes: Vec<u8>,
    pub(super) args: Vec<String>,
}

impl Script {
    pub fn load(repo: &Path, args: &[String]) -> io::Result<Self> {
        let root = repo.canonicalize()?;
        let path = root.join(&args[0]).canonicalize()?;
        if !path.starts_with(&root) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let bytes = read_file(&path)?;
        if !bytes.starts_with(b"#!") {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(&(root, args))?);
        hash.update(&bytes);
        Ok(Self {
            digest: format!("{:x}", hash.finalize()),
            bytes,
            args: args[1..].to_vec(),
        })
    }

    // Never reopen a pathname from the checkout after comparing the digest.
    fn snapshot(state: &Path, bytes: &[u8], mode: u32) -> io::Result<Snapshot> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| io::ErrorKind::Other)?;
        let path =
            std::path::absolute(state)?.join(format!("plugin-{:032x}", u128::from_ne_bytes(nonce)));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&path)?;
        let snapshot = Snapshot(path);
        file.write_all(bytes)?;
        Ok(snapshot)
    }

    pub async fn run(
        &self,
        state: &Path,
        repo: &Path,
        limit: Duration,
        status: &pij_store::plugins::Status,
    ) -> Result<String, &'static str> {
        let snapshot = Self::snapshot(state, &self.bytes, 0o700)
            .map_err(|_| "cannot stage approved script")?;
        let previous = status
            .delivered
            .as_ref()
            .map(|s| Self::snapshot(state, s.as_bytes(), 0o600))
            .transpose()
            .map_err(|_| "cannot stage last delivery")?;
        let state = if status.unread {
            "unread"
        } else if previous.is_some() {
            "delivered"
        } else {
            "none"
        };
        let mut child = pij_core::program::launch(&snapshot.0, |program| {
            pij_core::spawns::record("script.fyi-plugin");
            tokio::process::Command::new(program)
                .args(&self.args)
                .env("PIJ_FYI_PREVIOUS", state)
                .env(
                    "PIJ_FYI_LAST_DELIVERED_MS",
                    status
                        .delivered_ms
                        .map(|n| n.to_string())
                        .unwrap_or_default(),
                )
                .env(
                    "PIJ_FYI_LAST_DELIVERED_FILE",
                    previous
                        .as_ref()
                        .map(|s| s.0.as_path())
                        .unwrap_or(Path::new("")),
                )
                .current_dir(repo)
                .process_group(0)
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
        })
        .map_err(|_| "launch failed")?;
        let group = Pid::from_raw(child.id().ok_or("missing child")? as i32);
        let mut bytes = Vec::new();
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let result = tokio::time::timeout(limit, async {
            // Descendants may inherit the pipe. Observe the leader separately
            // so a successful exit never waits on their stdout or leaves them running.
            let read = async {
                stdout
                    .take(4097)
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(|_| "read failed")?;
                if bytes.len() > 4096 {
                    return Err("output exceeds 4096 bytes");
                }
                Ok(())
            };
            let reap = async {
                let status = child.wait().await.map_err(|_| "wait failed")?;
                let _ = killpg(group, Signal::SIGKILL);
                Ok(status)
            };
            let (_, status) = tokio::try_join!(read, reap)?;
            if !status.success() {
                return Err("command failed");
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| "invalid UTF-8")?
                .trim();
            if text.is_empty() {
                return Ok(String::new());
            }
            Ok(pij_core::render::caller_text(text))
        })
        .await
        .unwrap_or(Err("timed out"));
        if child.id().is_some() {
            let _ = killpg(group, Signal::SIGKILL);
            let _ = child.wait().await;
        }
        result
    }
}

struct Snapshot(PathBuf);
impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
