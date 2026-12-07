//! Guards for operations that move a checkout other threads may be using.
//!
//! Switching a shared checkout's ref moves every thread working in it, and a
//! checkpoint restore rewrites a whole checkout. The orchestration layer owns
//! the thread records; it passes them in and these checks decide.

use std::path::{Component, Path, PathBuf};

use t3rs_contracts::GitCommandError;

use crate::error::git_error;

pub const SHARED_WORKSPACE_RESTORE_MESSAGE: &str = "File restore requires an isolated worktree. This workspace may contain changes from another thread or a side chat. Rewind the conversation without restoring files instead.";

/// What the guard needs to know about a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutThread {
    pub id: String,
    pub title: String,
    pub project_id: String,
    /// `None` when the thread works in its project's own checkout.
    pub worktree_path: Option<String>,
    /// Whether a run is active. Archiving does not stop a run.
    pub busy: bool,
}

fn normalize(path: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub fn same_path(left: &str, right: &str) -> bool {
    normalize(left) == normalize(right)
}

/// True when `child` is `parent` or lies inside it.
pub fn contains_path(parent: &str, child: &str) -> bool {
    normalize(child).starts_with(normalize(parent))
}

/// True when either folder contains the other, so changing one changes the other.
pub fn paths_overlap(left: &str, right: &str) -> bool {
    contains_path(left, right) || contains_path(right, left)
}

/// Threads with an active run whose working directory is one of `checkout_paths`.
pub fn busy_threads_in_checkout<'a>(
    checkout_paths: &[String],
    project_ids: &[String],
    threads: &'a [CheckoutThread],
) -> Vec<&'a CheckoutThread> {
    threads
        .iter()
        .filter(|thread| {
            thread.busy
                && match &thread.worktree_path {
                    None => project_ids.contains(&thread.project_id),
                    Some(worktree) => checkout_paths.iter().any(|path| same_path(worktree, path)),
                }
        })
        .collect()
}

pub fn describe_busy_checkout(titles: &[String]) -> String {
    let quoted: Vec<String> = titles.iter().map(|title| format!("'{title}'")).collect();
    let names = if quoted.len() <= 2 {
        quoted.join(" and ")
    } else {
        format!("{} and {} more", quoted[..2].join(", "), quoted.len() - 2)
    };
    let (verb, pronoun) = if quoted.len() == 1 {
        ("is", "it")
    } else {
        ("are", "them")
    };
    format!("{names} {verb} still working in this checkout. Wait for {pronoun} to finish, or use a worktree for a separate branch.")
}

/// Fails when a thread is mid-run in the checkout about to be switched.
pub fn assert_checkout_idle(
    operation: &str,
    cwd: &str,
    checkout_paths: &[String],
    project_ids: &[String],
    threads: &[CheckoutThread],
) -> Result<(), GitCommandError> {
    let mut seen: Vec<&str> = Vec::new();
    let mut titles: Vec<String> = Vec::new();
    for thread in busy_threads_in_checkout(checkout_paths, project_ids, threads) {
        if !seen.contains(&thread.id.as_str()) {
            seen.push(&thread.id);
            titles.push(thread.title.clone());
        }
    }
    if titles.is_empty() {
        return Ok(());
    }
    let mut error = git_error(operation, cwd, describe_busy_checkout(&titles));
    error.command = "git checkout".to_string();
    Err(error)
}

/// Whether restoring `restored_folders` can only touch the restoring thread's own files.
/// `other_folders` are the resolved working directories of every other thread that may
/// still write: worktrees, checkpoint scopes, live provider sessions and project roots.
pub fn is_restore_isolated(
    worktree_path: Option<&str>,
    scope_cwd: &str,
    restored_folders: &[String],
    other_folders: &[String],
) -> bool {
    let Some(worktree) = worktree_path else {
        return false;
    };
    same_path(worktree, scope_cwd)
        && !other_folders.iter().any(|other| {
            restored_folders
                .iter()
                .any(|folder| paths_overlap(folder, other))
        })
}

/// The threads sharing a worktree whose recorded branch no longer matches the checkout.
pub fn threads_needing_branch_update<'a, T>(
    cwd: &str,
    ref_name: Option<&str>,
    threads: &'a [T],
    worktree_path: impl Fn(&T) -> Option<&str>,
    branch: impl Fn(&T) -> Option<&str>,
) -> Vec<&'a T> {
    let Some(ref_name) = ref_name else {
        return Vec::new();
    };
    threads
        .iter()
        .filter(|thread| {
            worktree_path(thread).is_some_and(|path| {
                path == cwd || std::fs::canonicalize(path).is_ok_and(|real| real == Path::new(cwd))
            }) && branch(thread) != Some(ref_name)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread(id: &str, worktree: Option<&str>, busy: bool) -> CheckoutThread {
        CheckoutThread {
            id: id.into(),
            title: format!("Thread {id}"),
            project_id: "p1".into(),
            worktree_path: worktree.map(str::to_string),
            busy,
        }
    }

    #[test]
    fn only_busy_threads_in_the_checkout_block_it() {
        let threads = vec![
            thread("a", None, true),
            thread("b", Some("/repo/"), true),
            thread("c", Some("/wt/c"), true),
            thread("d", Some("/repo"), false),
        ];
        let paths = vec!["/repo".to_string()];
        let busy = busy_threads_in_checkout(&paths, &["p1".to_string()], &threads);
        assert_eq!(
            busy.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let error =
            assert_checkout_idle("op", "/repo", &paths, &["p1".to_string()], &threads).unwrap_err();
        assert_eq!(error.detail, "'Thread a' and 'Thread b' are still working in this checkout. Wait for them to finish, or use a worktree for a separate branch.");
        assert!(assert_checkout_idle("op", "/repo", &paths, &[], &threads[2..]).is_ok());
        let titles: Vec<String> = ["x", "y", "z"].map(String::from).to_vec();
        assert!(describe_busy_checkout(&titles).starts_with("'x', 'y' and 1 more are"));
        assert!(describe_busy_checkout(&titles[..1]).starts_with("'x' is still working"));
    }

    #[test]
    fn restore_needs_a_worktree_nobody_else_overlaps() {
        let restored = vec!["/wt/a".to_string()];
        assert!(!is_restore_isolated(None, "/repo", &restored, &[]));
        assert!(!is_restore_isolated(Some("/wt/a"), "/repo", &restored, &[]));
        assert!(is_restore_isolated(
            Some("/wt/a"),
            "/wt/a/",
            &restored,
            &["/wt/b".to_string(), "/wt/ab".to_string()]
        ));
        assert!(!is_restore_isolated(
            Some("/wt/a"),
            "/wt/a",
            &restored,
            &["/wt/a/sub".to_string()]
        ));
        assert!(!is_restore_isolated(
            Some("/wt/a"),
            "/wt/a",
            &restored,
            &["/wt".to_string()]
        ));
    }

    #[test]
    fn finds_threads_whose_branch_is_stale() {
        let threads = vec![("/wt/a", "old"), ("/wt/a", "new"), ("/wt/b", "old")];
        let stale = threads_needing_branch_update(
            "/wt/a",
            Some("new"),
            &threads,
            |t| Some(t.0),
            |t| Some(t.1),
        );
        assert_eq!(stale, vec![&("/wt/a", "old")]);
        assert!(threads_needing_branch_update(
            "/wt/a",
            None,
            &threads,
            |t| Some(t.0),
            |t| Some(t.1)
        )
        .is_empty());
    }
}
