//! The community writer: one per daemon, serialised per governance worktree.
//!
//! Ruling C8. The writer writes into the standing governance worktree and
//! commits with `git add -- <its paths>` then `git commit --only -- <its
//! paths>`, so whatever else is staged, unstaged or untracked there stays
//! exactly as it was, and the checkout's own next commit sees pij's files as
//! committed, never as deleted. No plumbing moves the ref under a checkout.
//!
//! Cost: three git launches to find the root, one status, one add, one commit
//! and one rev-parse per write, plus a ddocs validate and build per document.
//! Nothing runs on a timer.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::ddocs::Validator;
use super::git::{Locks, git};
use super::layout::{self, rendered};
use super::root::{self, GovernanceRoot};
use super::{E_FOREIGN_EDIT, E_GOV_GIT, E_GOV_LOCKED, E_GOV_SYMLINK, Refusal};

/// How long to wait for a held `index.lock` before refusing: the waits between
/// attempts. Never forced.
pub const LOCK_RETRY: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
];

/// One file the writer puts in the governance worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFile {
    /// Relative to the governance worktree's top level.
    pub path: PathBuf,
    /// The whole content.
    pub bytes: Vec<u8>,
    /// `true` for a `.dd.json`: validated, then rendered to its `.dd.md`.
    pub document: bool,
    /// What an existing file at `path` means.
    pub existing: Existing,
}

/// What a write does when its path already holds a committed file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Existing {
    /// Refuse with this refusal (`directory add` of a role that exists).
    Refuse(Refusal),
    /// Overwrite it.
    Replace,
    /// Skip this file, writing and checking nothing, when the given
    /// worktree-relative path (a folder, usually) already exists: adopting a
    /// hand-written role keeps its own memory and outputs (plan 195, AC13).
    Skip(PathBuf),
}

/// A landed write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written {
    /// The governance worktree it was committed in.
    pub root: GovernanceRoot,
    /// The new commit on the governance branch.
    pub commit: String,
    /// Every path in the commit, relative to the worktree, sorted.
    pub paths: Vec<String>,
}

/// The daemon's single community writer.
pub struct CommunityWriter {
    validator: Arc<dyn Validator>,
    schemas: Vec<(PathBuf, &'static [u8])>,
    lock_retry: Vec<Duration>,
    worktrees: Mutex<BTreeMap<PathBuf, Arc<Mutex<()>>>>,
}

impl CommunityWriter {
    /// A writer over `validator`, carrying `schemas` as the copies the
    /// governance branch must hold (ruling C9), waiting `lock_retry` between
    /// attempts on a held index lock.
    pub fn new(
        validator: Arc<dyn Validator>,
        schemas: Vec<(PathBuf, &'static [u8])>,
        lock_retry: &[Duration],
    ) -> Self {
        Self {
            validator,
            schemas,
            lock_retry: lock_retry.to_vec(),
            worktrees: Mutex::new(BTreeMap::new()),
        }
    }

    /// Write `files` into the governance worktree of the repository holding
    /// `repo`, refreshing stale schema copies, and commit only those paths with
    /// `message`. Blocking: call it off the async runtime.
    ///
    /// # Errors
    /// A named [`Refusal`]; on any refusal the worktree and branch are as they
    /// were.
    pub fn write(
        &self,
        repo: &Path,
        files: Vec<NewFile>,
        message: &str,
    ) -> Result<Written, Refusal> {
        self.write_with(repo, |_| Ok(files), message)
    }

    /// [`Self::write`], with the files built from the resolved governance root
    /// while this worktree's lock is held, so a read-modify-write (a holders
    /// document gaining a row) cannot interleave with another write. No extra
    /// launch: the root is resolved once, here.
    ///
    /// # Errors
    /// Whatever `build` refuses with, or any [`Self::write`] refusal.
    pub fn write_with(
        &self,
        repo: &Path,
        build: impl FnOnce(&GovernanceRoot) -> Result<Vec<NewFile>, Refusal>,
        message: &str,
    ) -> Result<Written, Refusal> {
        self.write_with_pre_commit(repo, build, message, || Ok(()))
    }

    pub(crate) fn write_with_pre_commit(
        &self,
        repo: &Path,
        build: impl FnOnce(&GovernanceRoot) -> Result<Vec<NewFile>, Refusal>,
        message: &str,
        pre_commit: impl FnOnce() -> Result<(), Refusal>,
    ) -> Result<Written, Refusal> {
        let root = root::resolve(repo)?;
        let lock = {
            let mut worktrees = self
                .worktrees
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(worktrees.entry(root.worktree.clone()).or_default())
        };
        let _serial = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let files = build(&root)?;
        self.write_serialised(root, files, message, pre_commit)
    }

    fn write_serialised(
        &self,
        root: GovernanceRoot,
        mut files: Vec<NewFile>,
        message: &str,
        pre_commit: impl FnOnce() -> Result<(), Refusal>,
    ) -> Result<Written, Refusal> {
        let top = root.worktree.clone();
        for (path, bytes) in &self.schemas {
            if std::fs::read(top.join(path)).ok().as_deref() != Some(*bytes) {
                files.push(NewFile {
                    path: path.clone(),
                    bytes: bytes.to_vec(),
                    document: false,
                    existing: Existing::Replace,
                });
            }
        }
        // Only paths this write will actually write are checked (AC14).
        files.retain(|file| match &file.existing {
            Existing::Skip(guard) => std::fs::symlink_metadata(top.join(guard)).is_err(),
            _ => true,
        });
        let mut paths: Vec<PathBuf> = Vec::new();
        for file in &files {
            paths.push(file.path.clone());
            if file.document {
                paths.push(rendered(&file.path));
            }
        }
        paths.sort();
        paths.dedup();

        for path in &paths {
            confined(&top, path)?;
        }
        let foreign = foreign_edits(&top, &paths)?;
        if !foreign.is_empty() {
            return Err(Refusal::new(
                E_FOREIGN_EDIT,
                format!(
                    "these paths carry edits pij did not make, so it wrote nothing: {}",
                    foreign.join(", ")
                ),
            )
            .with_next(format!(
                "The prime commits or removes hand edits in the governance worktree ({}): \
                 send it these paths, then retry once they are committed.",
                top.display()
            )));
        }
        // Every refusal at once, so a batch names each existing role (F11).
        let mut taken: Vec<&Refusal> = Vec::new();
        for file in &files {
            if let Existing::Refuse(refusal) = &file.existing
                && std::fs::symlink_metadata(top.join(&file.path)).is_ok()
                && !taken.contains(&refusal)
            {
                taken.push(refusal);
            }
        }
        match taken.as_slice() {
            [] => {}
            [one] => return Err((*one).clone()),
            many => {
                return Err(Refusal {
                    code: many[0].code,
                    message: many
                        .iter()
                        .map(|refusal| refusal.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; "),
                    next: many[0].next.clone(),
                });
            }
        }

        for file in files.iter().filter(|file| file.document) {
            super::role::check_brief(&file.bytes, &top)?;
        }

        let mut undo = Undo::new(&top, &paths);
        for file in &files {
            let target = top.join(&file.path);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|error| io_refusal(&target, &error))?;
            }
            // Again now the directories exist, immediately before the write.
            confined(&top, &file.path)?;
            std::fs::write(&target, &file.bytes).map_err(|error| io_refusal(&target, &error))?;
        }
        for file in files.iter().filter(|file| file.document) {
            self.validator
                .validate(&top, &top.join(&file.path))
                .map_err(|refusal| naming(refusal, &file.path))?;
        }
        for file in files.iter().filter(|file| file.document) {
            self.validator.build(&top, &top.join(&file.path))?;
        }

        let names: Vec<String> = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        // Held from staging to the commit, so a human whose commit fails on
        // index.lock can see who holds the index (F18).
        let _marker = Marker::new(&top, message);
        let mut add = vec!["add".to_string(), "--".to_string()];
        add.extend(names.iter().cloned());
        self.git_write(&top, &add)?;
        undo.staged = true;
        let mut commit = vec![
            "commit".to_string(),
            "--only".to_string(),
            "--quiet".to_string(),
            "--message".to_string(),
            message.to_string(),
            "--".to_string(),
        ];
        commit.extend(names.iter().cloned());
        pre_commit()?;
        self.git_write(&top, &commit)?;
        undo.committed = true;
        let head = run(&top, &["rev-parse", "HEAD"], Locks::Read)?;
        Ok(Written {
            root,
            commit: head.trim().to_string(),
            paths: names,
        })
    }

    /// A git write, retried while another process holds the index lock.
    fn git_write(&self, top: &Path, args: &[String]) -> Result<(), Refusal> {
        let mut waits = self.lock_retry.iter();
        loop {
            match run(top, args, Locks::Write) {
                Ok(_) => return Ok(()),
                Err(refusal) if refusal.message.contains("index.lock") => match waits.next() {
                    Some(wait) => std::thread::sleep(*wait),
                    None => {
                        return Err(Refusal::new(
                            E_GOV_LOCKED,
                            format!(
                                "the governance worktree's index stayed locked by another process; pij wrote nothing: {}",
                                refusal.message
                            ),
                        )
                        .with_next(format!(
                            "Let the git command running in {} finish, then retry. pij never removes the lock.",
                            top.display()
                        )));
                    }
                },
                Err(refusal) => return Err(refusal),
            }
        }
    }
}

/// Every path in `paths` that git reports as changed, staged or untracked.
fn foreign_edits(top: &Path, paths: &[PathBuf]) -> Result<Vec<String>, Refusal> {
    let mut args = vec![
        "status".to_string(),
        "--porcelain=v1".to_string(),
        "-z".to_string(),
        "--untracked-files=all".to_string(),
        "--".to_string(),
    ];
    args.extend(paths.iter().map(|path| path.display().to_string()));
    let listing = run(top, &args, Locks::Read)?;
    let mut foreign = Vec::new();
    let mut records = listing.split('\0').filter(|record| !record.is_empty());
    while let Some(record) = records.next() {
        let (status, path) = record.split_at(record.len().min(3));
        foreign.push(format!("{} ({})", path, status.trim()));
        // A rename or copy record carries its source path next.
        if status.starts_with(['R', 'C']) {
            records.next();
        }
    }
    Ok(foreign)
}

fn run<S: AsRef<str>>(top: &Path, args: &[S], locks: Locks) -> Result<String, Refusal> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let output = git(top, &args, locks)
        .map_err(|error| Refusal::new(E_GOV_GIT, format!("could not run git: {error}")))?;
    if !output.status.success() {
        return Err(Refusal::new(
            E_GOV_GIT,
            format!(
                "git {} failed in {}: {}",
                args.first().copied().unwrap_or_default(),
                top.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Refuse a destination that is, or sits under, a symlink inside the
/// governance worktree, checked with lstat so no link is followed (review of
/// #114, S1). A clean tracked symlink is no foreign edit to git, yet writing
/// through it would land outside the worktree.
fn confined(top: &Path, path: &Path) -> Result<(), Refusal> {
    let mut current = top.to_path_buf();
    for part in path.components() {
        let Component::Normal(name) = part else {
            return Err(Refusal::new(
                E_GOV_SYMLINK,
                format!(
                    "{} is not a plain path inside the governance worktree; pij wrote nothing",
                    path.display()
                ),
            ));
        };
        current.push(name);
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = current.strip_prefix(top).unwrap_or(&current);
                return Err(Refusal::new(
                    E_GOV_SYMLINK,
                    format!(
                        "{} passes through the symlink {}, so pij wrote nothing",
                        path.display(),
                        link.display()
                    ),
                )
                .with_next(format!(
                    "Replace {} with a real file or directory in {}, then retry.",
                    link.display(),
                    top.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(io_refusal(&current, &error)),
        }
    }
    Ok(())
}

/// ddocs' refusal of one document in a write of several, naming which.
fn naming(mut refusal: Refusal, path: &Path) -> Refusal {
    if refusal.code == super::E_DDOCS_INVALID {
        refusal.message = format!("{}: {}", path.display(), refusal.message);
    }
    refusal
}

fn io_refusal(path: &Path, error: &std::io::Error) -> Refusal {
    Refusal::new(
        E_GOV_GIT,
        format!("could not write {}: {error}", path.display()),
    )
}

/// `<git dir>/pij-writer.owner`: names the writer while it stages and
/// commits, removed when the write ends however it ends. Best effort: a
/// marker that cannot be written never stops the write.
pub const MARKER: &str = "pij-writer.owner";

struct Marker(Option<PathBuf>);

impl Marker {
    fn new(top: &Path, message: &str) -> Self {
        let path = git_dir(top).map(|dir| dir.join(MARKER));
        if let Some(path) = &path {
            let subject = message.lines().next().unwrap_or_default();
            let line = format!(
                "pij-rs daemon pid={} at={} writing {subject:?}; retry your git command in a moment\n",
                std::process::id(),
                super::holders::now()
            );
            if std::fs::write(path, line).is_err() {
                return Self(None);
            }
        }
        Self(path)
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The worktree's own git dir, where its `index.lock` lives, read in-process:
/// `<top>/.git` is the directory itself in a main checkout, or a file naming
/// it (`gitdir: <path>`) in a linked worktree.
pub fn git_dir(top: &Path) -> Option<PathBuf> {
    let dot = top.join(".git");
    let meta = std::fs::symlink_metadata(&dot).ok()?;
    if meta.is_dir() {
        return Some(dot);
    }
    let text = std::fs::read_to_string(&dot).ok()?;
    let named = Path::new(text.lines().next()?.strip_prefix("gitdir:")?.trim());
    Some(if named.is_absolute() {
        named.to_path_buf()
    } else {
        top.join(named)
    })
}

/// Puts the worktree back the way the write found it, unless the commit landed.
/// Every path was clean before the write (the foreign-edit check), so its
/// committed content, or its absence, is exactly what was there.
struct Undo {
    top: PathBuf,
    before: Vec<(PathBuf, Option<Vec<u8>>)>,
    staged: bool,
    committed: bool,
}

impl Undo {
    fn new(top: &Path, paths: &[PathBuf]) -> Self {
        Self {
            top: top.to_path_buf(),
            before: paths
                .iter()
                .map(|path| {
                    // lstat: only a regular file is content to restore.
                    let target = top.join(path);
                    let bytes = std::fs::symlink_metadata(&target)
                        .ok()
                        .filter(std::fs::Metadata::is_file)
                        .and_then(|_| std::fs::read(&target).ok());
                    (path.clone(), bytes)
                })
                .collect(),
            staged: false,
            committed: false,
        }
    }
}

impl Drop for Undo {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if self.staged {
            let mut args = vec!["reset".to_string(), "--quiet".to_string(), "--".to_string()];
            args.extend(
                self.before
                    .iter()
                    .map(|(path, _)| path.display().to_string()),
            );
            let _ = run(&self.top, &args, Locks::Write);
        }
        for (path, bytes) in &self.before {
            let target = self.top.join(path);
            match bytes {
                // Checked a regular file, never a link, when the write began.
                Some(bytes) => {
                    let _ = std::fs::write(&target, bytes);
                }
                None => {
                    let _ = std::fs::remove_file(&target);
                    // Drop directories the write created, up to the community root.
                    let mut dir = target.parent();
                    while let Some(current) = dir {
                        if current == self.top.join(layout::COMMUNITY)
                            || current == self.top
                            || std::fs::remove_dir(current).is_err()
                        {
                            break;
                        }
                        dir = current.parent();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "writer_tests.rs"]
mod tests;
