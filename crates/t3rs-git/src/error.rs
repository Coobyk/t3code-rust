//! Git command errors and their classification.
//!
//! Stderr can echo credentials from argv or URLs, so failures are classified by
//! fixed patterns and never carry the matched text.

use std::sync::OnceLock;

use regex::Regex;
use t3rs_contracts::{GitCommandError, GitCommandErrorReason, VcsError};

use crate::process::vcs_error_message;

pub type GitResult<T> = Result<T, GitCommandError>;

fn patterns() -> &'static [(Regex, GitCommandErrorReason)] {
    static PATTERNS: OnceLock<Vec<(Regex, GitCommandErrorReason)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        use GitCommandErrorReason as R;
        [
            (r"(?i)would clobber existing tag", R::TagWouldBeClobbered),
            (r"(?i)is already (?:used by worktree at|checked out at)", R::BranchCheckedOutInWorktree),
            (r"(?i)a branch named .+ already exists", R::BranchAlreadyExists),
            // A ref cannot nest under an existing ref, nor contain one.
            (r"(?i)'refs/[^'\n]+' exists; cannot create 'refs/", R::RefNameConflict),
            // The same prefix also reports permission errors, which retrying cannot fix.
            (r"(?i)could not lock config file .+: File exists", R::ConfigLocked),
            (
                r"(?i)(?:authentication failed|could not read Username|could not read Password|permission denied \([a-z-]+(?:,[a-z-]+)*\)|permission denied, please try again)",
                R::AuthenticationFailed,
            ),
            (r"(?i)host key verification failed", R::HostKeyUnverified),
            (
                r"(?i)(?:could not read from remote repository|does not appear to be a git repository|repository .+ not found)",
                R::RemoteUnreachable,
            ),
            // Unquoted already-exists errors also describe ref/tag collisions; require quoted paths.
            (r"(?i)fatal: '[^']+' already exists|destination path .+ already exists", R::PathAlreadyExists),
            // Anchor to a diagnostic line to avoid matching quoted paths in other errors.
            (
                r"(?im)^fatal: (?:invalid reference: |not a valid object name|needed a single revision|bad revision |'.+' is not a commit and a branch '.+' cannot be created from it)",
                R::RefNotFound,
            ),
            // `[remote rejected]` is only printed for a push.
            (r"(?im)^[ \t]*![ \t]+\[remote rejected\]", R::PushRejectedByRemote),
            // A fetch into a diverged local branch prints the same `[rejected]` line, but
            // only a push goes on to report "failed to push some refs".
            (
                r"(?im)^[ \t]*![ \t]+\[rejected\][^\n]*\((?:non-fast-forward|fetch first)\)(?s:.*)^error: failed to push some refs",
                R::PushRejectedNonFastForward,
            ),
        ]
        .into_iter()
        .map(|(pattern, reason)| (Regex::new(pattern).expect("valid regex"), reason))
        .collect()
    })
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

/// Git 2.56+ reports a `.git` gitfile pointing nowhere differently from older releases.
pub fn is_non_repository_stderr(stderr: &str) -> bool {
    let normalized = stderr.to_lowercase();
    normalized.contains("not a git repository")
        || normalized.contains("gitfile does not point to a valid repository")
}

pub fn is_unborn_head_stderr(stderr: &str) -> bool {
    let normalized = stderr.to_lowercase();
    normalized.contains("bad revision 'head'")
        || (normalized.contains("unknown revision")
            && normalized.contains("path not in the working tree"))
}

/// Git reports missing worktree registrations and registered-but-deleted paths differently.
pub fn is_missing_worktree_stderr(stderr: &str) -> bool {
    let normalized = stderr.to_lowercase();
    normalized.contains("is not a working tree")
        || normalized.contains("cannot remove working tree")
}

/// Checkout stderr lists the blocking file paths, so only this fixed diagnosis
/// may replace the generic failure message.
pub fn checkout_failure_detail(stderr: &str) -> &'static str {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    if re(
        &PATTERN,
        r"(?m)^error: Your local changes to the following files would be overwritten by checkout:",
    )
    .is_match(stderr)
    {
        "Your local changes would be overwritten by switching branches. Commit, stash, or discard them, then switch again."
    } else {
        "git checkout failed"
    }
}

/// Classifies a failed Git command from its diagnostics.
///
/// Only Git's own diagnostic prefixes are trusted: local hooks can write
/// indistinguishable text, and `remote:` prefixes remote hook output too.
pub fn classify_git_failure(stderr: &str) -> Option<GitCommandErrorReason> {
    static DIAGNOSTIC: OnceLock<Regex> = OnceLock::new();
    static SSH: OnceLock<Regex> = OnceLock::new();
    static NOT_A_COMMIT: OnceLock<Regex> = OnceLock::new();
    let diagnostic = re(&DIAGNOSTIC, r"^(?:fatal|error):|^!\s|^\s+!\s");
    // SSH credential refusals are unprefixed; Git's later generic error would
    // otherwise misclassify them as unreachable.
    let ssh = re(
        &SSH,
        r"(?i)Permission denied \((?:publickey|password|keyboard-interactive)|Permission denied, please try again|Host key verification failed",
    );
    let diagnostics: Vec<&str> = stderr
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| {
            diagnostic.is_match(line) || (!line.starts_with("remote:") && ssh.is_match(line))
        })
        .collect();
    let diagnostics = diagnostics.join("\n");
    if diagnostics.is_empty() {
        return None;
    }
    if is_non_repository_stderr(&diagnostics) {
        return Some(GitCommandErrorReason::NotARepository);
    }
    // Existing non-commit objects share the missing-ref fatal diagnostic; Git
    // distinguishes them with a separate error line.
    let not_a_commit = re(
        &NOT_A_COMMIT,
        r"(?im)^error: .+(?:, not a commit|expected commit type)",
    );
    for (pattern, reason) in patterns() {
        if !pattern.is_match(&diagnostics) {
            continue;
        }
        if *reason == GitCommandErrorReason::RefNotFound && not_a_commit.is_match(&diagnostics) {
            continue;
        }
        return Some(reason.clone());
    }
    None
}

/// Reasons the user can act on get a sentence in place of the generic detail.
pub fn git_failure_detail(reason: Option<&GitCommandErrorReason>) -> &'static str {
    match reason {
        Some(GitCommandErrorReason::PushRejectedByRemote) => {
            "The remote rejected the push. Push this branch from a terminal to see the server's message."
        }
        Some(GitCommandErrorReason::PushRejectedNonFastForward) => {
            "The remote has commits this branch doesn't have. Pull or rebase, then push again."
        }
        Some(GitCommandErrorReason::ConfigLocked) => {
            "Another Git process kept the repository's config locked. Wait for it to finish, then retry."
        }
        _ => "Git command exited with a non-zero status.",
    }
}

pub fn git_error(operation: &str, cwd: &str, detail: impl Into<String>) -> GitCommandError {
    GitCommandError {
        tag: Default::default(),
        operation: operation.to_string(),
        command: "git".to_string(),
        cwd: cwd.to_string(),
        argument_count: None,
        exit_code: None,
        stdout_length: None,
        stderr_length: None,
        output_length: None,
        reason: None,
        detail: detail.into(),
        cause: None,
    }
}

/// Wraps a process-level failure. The cause keeps the structured VCS error.
pub fn git_error_from_vcs(
    operation: &str,
    cwd: &str,
    args_len: usize,
    error: &VcsError,
) -> GitCommandError {
    let mut out = git_error(operation, cwd, vcs_error_message(error));
    out.argument_count = Some(args_len as f64);
    out.cause = serde_json::to_value(error).ok();
    out
}

/// True when the command could not start because its cwd no longer exists.
pub fn is_missing_cwd_error(error: &GitCommandError) -> bool {
    error.cause.as_ref().is_some_and(|cause| {
        cause.get("_tag").and_then(|t| t.as_str()) == Some("VcsProcessSpawnError")
            && !std::path::Path::new(&error.cwd).is_dir()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use GitCommandErrorReason as R;

    #[test]
    fn classifies_fixed_patterns_only_from_git_diagnostics() {
        assert_eq!(
            classify_git_failure("fatal: a branch named 'x' already exists"),
            Some(R::BranchAlreadyExists)
        );
        assert_eq!(
            classify_git_failure("hook says: fatal a branch named x already exists"),
            None
        );
        assert_eq!(
            classify_git_failure("remote: Permission denied (publickey)"),
            None
        );
        assert_eq!(
            classify_git_failure("git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository."),
            Some(R::AuthenticationFailed)
        );
        assert_eq!(
            classify_git_failure(
                "fatal: not a git repository (or any of the parent directories): .git"
            ),
            Some(R::NotARepository)
        );
    }

    #[test]
    fn distinguishes_push_rejections_and_non_commits() {
        let rejected = " ! [rejected]        main -> main (non-fast-forward)\nerror: failed to push some refs to 'x'";
        assert_eq!(
            classify_git_failure(rejected),
            Some(R::PushRejectedNonFastForward)
        );
        assert_eq!(
            classify_git_failure(" ! [rejected]        main -> origin/main  (non-fast-forward)"),
            None
        );
        assert_eq!(
            classify_git_failure(" ! [remote rejected] main -> main (pre-receive hook declined)\nerror: failed to push some refs"),
            Some(R::PushRejectedByRemote)
        );
        assert_eq!(
            classify_git_failure(
                "error: object abc is a tree, not a commit\nfatal: not a valid object name"
            ),
            None
        );
        assert_eq!(
            classify_git_failure("fatal: bad revision 'nope'"),
            Some(R::RefNotFound)
        );
    }
}
