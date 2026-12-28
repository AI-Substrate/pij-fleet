use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use pij_core::render;

pub fn run(repo: &Path, largest: usize, _previous: &pij_store::plugins::Status) -> String {
    let git = PathBuf::from(pij_core::program::resolve("git"));
    if !git.is_absolute() {
        return "repo-health: git unavailable".into();
    }
    pij_core::spawns::record("git.fyi-repo-health");
    let output = Command::new(git)
        .current_dir(repo)
        .env_clear()
        .args(["worktree", "list", "--porcelain", "-z"])
        .output();
    let Ok(output) = output else {
        return "repo-health: git unavailable".into();
    };
    if !output.status.success() {
        return "repo-health: git worktree list failed".into();
    }
    report(&output.stdout, largest)
}

fn report(bytes: &[u8], largest: usize) -> String {
    let mut trees = Vec::new();
    let mut prunable = 0;
    for item in bytes.split(|b| *b == 0) {
        if let Some(path) = item.strip_prefix(b"worktree ") {
            trees.push(PathBuf::from(OsStr::from_bytes(path)));
        } else if item.starts_with(b"prunable") {
            prunable += 1;
        }
    }
    let roots: HashSet<_> = trees.iter().cloned().collect();
    let mut errors = 0;
    let mut sizes = trees.iter().map(|root| {
        let mut stack = vec![root.clone()];
        let mut bytes = 0u64;
        while let Some(dir) = stack.pop() {
            let Ok(entries) = dir.read_dir() else {
                errors += 1;
                continue;
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    errors += 1;
                    continue;
                };
                let Ok(meta) = entry.metadata() else {
                    errors += 1;
                    continue;
                };
                if meta.is_dir() {
                    let path = entry.path();
                    if !roots.contains(&path) {
                        stack.push(path);
                    }
                } else if meta.is_file() {
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
        (bytes, root)
    });
    let Some((main, _)) = sizes.next() else {
        return "repo-health: no main checkout".into();
    };
    let mut linked: Vec<_> = sizes.collect();
    linked.sort_unstable_by(|a, b| b.cmp(a));
    let total = linked.iter().map(|(n, _)| n).sum();
    let mut text = format!(
        "repo-health: {} linked worktrees, {}; main checkout {}.",
        linked.len(),
        size(total),
        size(main)
    );
    let top = linked
        .iter()
        .take(largest)
        .map(|(n, path)| {
            format!(
                "{} {}",
                render::caller_text(&path.file_name().unwrap_or_default().to_string_lossy()),
                size(*n)
            )
        })
        .collect::<Vec<_>>();
    if !top.is_empty() {
        text.push_str(&format!(" Largest: {}.", top.join(", ")));
    }
    if errors + prunable > 0 {
        text.push_str(&format!(
            " Partial: {prunable} prunable, {errors} missing/unreadable entries."
        ));
    }
    text
}

fn size(bytes: u64) -> String {
    if bytes < 1024 * 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / 1048576.)
    } else {
        format!("{:.2} GiB", bytes as f64 / 1073741824.)
    }
}

#[test]
fn nested_worktrees_count_once_and_missing_is_explicit() {
    let root = pij_testkit::fresh_dir("plugin-health");
    let linked = root.join("scratch/one");
    let inner = linked.join("two");
    std::fs::create_dir_all(&inner).unwrap();
    for (dir, n) in [(&root, 3), (&linked, 5), (&inner, 7)] {
        std::fs::write(dir.join("file"), vec![0; n]).unwrap();
    }
    std::os::unix::fs::symlink(&root, inner.join("cycle")).unwrap();
    let input = format!(
        "worktree {}\0\0worktree {}\0\0worktree {}\0\0worktree {}/gone\0prunable stale\0",
        root.display(),
        linked.display(),
        inner.display(),
        root.display()
    );
    let text = report(input.as_bytes(), 1);
    assert!(
        text.contains("3 linked worktrees, 12 B; main checkout 3 B"),
        "{text}"
    );
    assert!(
        text.contains("two") && !text.contains("one ") && text.contains("1 prunable, 1 missing"),
        "{text}"
    );
    std::fs::remove_dir_all(root).unwrap();
}
