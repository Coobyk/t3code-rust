use crate::commit::{CommitError, CommitOptions, PullStatus, PushOptions, PushStatus};
use crate::git::{CreateWorktreeInput, Git, ListRefsInput, StatusOptions};
use crate::testing::{git_in, TestRepo};
use t3rs_contracts::GitCommandErrorReason;

#[tokio::test]
async fn detects_repositories_and_non_repositories() {
    let git = Git::default();
    let repo = TestRepo::new();
    let identity = git.detect_repository(&repo.cwd()).await.unwrap().unwrap();
    assert_eq!(identity.root_path, repo.cwd());
    let plain = tempfile::tempdir().unwrap();
    assert!(git
        .detect_repository(&plain.path().to_string_lossy())
        .await
        .unwrap()
        .is_none());
    assert!(git
        .detect_repository("/t3rs/does/not/exist")
        .await
        .unwrap()
        .is_none());
    let status = git
        .status_details(&plain.path().to_string_lossy(), StatusOptions::default())
        .await
        .unwrap();
    assert!(!status.is_repo);
}

#[tokio::test]
async fn status_reports_files_renames_and_untracked() {
    let git = Git::default();
    let repo = TestRepo::new();
    repo.write("README.md", "hello\nworld\n");
    repo.write("new file.txt", "a\nb\n");
    let status = git
        .status_details(&repo.cwd(), StatusOptions::default())
        .await
        .unwrap();
    assert!(status.is_repo && status.has_working_tree_changes && status.is_default_branch);
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert!(!status.has_upstream);
    let paths: Vec<_> = status
        .working_tree
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.insertions))
        .collect();
    assert_eq!(paths, vec![("README.md", 1), ("new file.txt", 0)]);
    assert_eq!(status.working_tree.insertions, 1);
}

#[tokio::test]
async fn status_handles_unborn_head_and_index_lock() {
    let git = Git::default();
    let repo = TestRepo::empty();
    repo.write("a.txt", "a\n");
    repo.git(&["add", "a.txt"]);
    let status = git
        .status_details(&repo.cwd(), StatusOptions::default())
        .await
        .unwrap();
    assert!(status.is_unborn_head);
    assert_eq!(status.working_tree.files[0].insertions, 1);
    std::fs::write(repo.path().join(".git/index.lock"), "").unwrap();
    let error = git
        .status_details(&repo.cwd(), StatusOptions::default())
        .await
        .unwrap_err();
    assert!(error.detail.contains("index is locked"));
}

#[tokio::test]
async fn status_counts_divergence_against_upstream_and_default() {
    let git = Git::default();
    let repo = TestRepo::new();
    let _remote = repo.with_origin();
    repo.write("b.txt", "b\n");
    repo.commit_all("second");
    let status = git
        .status_details(&repo.cwd(), StatusOptions::default())
        .await
        .unwrap();
    assert_eq!((status.ahead_count, status.behind_count), (1, 0));
    assert_eq!(status.upstream_ref.as_deref(), Some("origin/main"));
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.write("c.txt", "c\n");
    repo.commit_all("third");
    let status = git
        .status_details(&repo.cwd(), StatusOptions::default())
        .await
        .unwrap();
    assert!(!status.has_upstream && !status.is_default_branch);
    assert_eq!(status.ahead_count, 2);
    assert_eq!(status.ahead_of_default_count, 2);
}

#[tokio::test]
async fn lists_files_remotes_and_filters_ignored_paths() {
    let git = Git::default();
    let repo = TestRepo::new();
    let _remote = repo.with_origin();
    repo.write(".gitignore", "*.log\n");
    repo.write("debug.log", "x");
    repo.write(":odd", "x");
    let files = git.list_workspace_files(&repo.cwd()).await.unwrap();
    assert_eq!(files.paths, vec![".gitignore", ":odd", "README.md"]);
    let kept = git
        .filter_ignored_paths(
            &repo.cwd(),
            vec![
                "debug.log".into(),
                ":odd".into(),
                "x/y.log".into(),
                "src/a.rs".into(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(kept, vec![":odd", "src/a.rs"]);
    let remotes = git.list_remotes(&repo.cwd()).await.unwrap();
    assert_eq!(remotes.len(), 1);
    assert!(remotes[0].is_primary);
}

#[tokio::test]
async fn lists_creates_switches_renames_and_deletes_branches() {
    let git = Git::default();
    let repo = TestRepo::new();
    let _remote = repo.with_origin();
    let cwd = repo.cwd();
    git.create_ref(&cwd, "feature/a", None).await.unwrap();
    let error = git.create_ref(&cwd, "feature/a", None).await.unwrap_err();
    assert_eq!(
        error.reason,
        Some(GitCommandErrorReason::BranchAlreadyExists)
    );
    assert!(git.create_ref(&cwd, "-bad", None).await.is_err());
    assert_eq!(
        git.switch_ref(&cwd, "feature/a").await.unwrap().as_deref(),
        Some("feature/a")
    );
    let listed = git
        .list_refs(ListRefsInput {
            cwd: cwd.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(listed.refs[0].name, "feature/a");
    assert!(listed.refs[0].current);
    assert!(listed.refs[1].is_default && listed.refs[1].name == "main");
    assert!(listed
        .refs
        .iter()
        .any(|r| r.name == "origin/main" && r.is_remote));
    assert!(!listed.refs.iter().any(|r| r.name == "origin/HEAD"));
    let page = git
        .list_refs(ListRefsInput {
            cwd: cwd.clone(),
            limit: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        (page.refs.len(), page.next_cursor, page.total_count),
        (1, Some(1), 3)
    );
    assert_eq!(
        git.rename_branch(&cwd, "feature/a", "main", false)
            .await
            .unwrap(),
        "main-2"
    );
    git.switch_ref(&cwd, "main").await.unwrap();
    git.delete_local_branch(&cwd, "main-2", false)
        .await
        .unwrap();
    assert!(!git.branch_exists(&cwd, "main-2").await.unwrap());
}

#[tokio::test]
async fn switching_to_a_remote_branch_creates_a_tracking_branch() {
    let git = Git::default();
    let repo = TestRepo::new();
    let _remote = repo.with_origin();
    repo.git(&["checkout", "-q", "-b", "topic"]);
    repo.git(&["push", "-q", "origin", "topic"]);
    repo.git(&["checkout", "-q", "main"]);
    repo.git(&["branch", "-D", "topic"]);
    let cwd = repo.cwd();
    assert_eq!(
        git.switch_ref(&cwd, "origin/topic")
            .await
            .unwrap()
            .as_deref(),
        Some("topic")
    );
    assert_eq!(
        git.upstream_ref(&cwd, "topic").await.unwrap().as_deref(),
        Some("origin/topic")
    );
    repo.write("README.md", "dirty\n");
    repo.git(&["checkout", "-q", "main"]);
    repo.write("README.md", "changed on main\n");
    repo.commit_all("main change");
    repo.write("README.md", "dirty\n");
    repo.git(&["branch", "-f", "topic", "HEAD~1"]);
    let error = git.switch_ref(&cwd, "topic").await.unwrap_err();
    assert!(error
        .detail
        .starts_with("Your local changes would be overwritten"));
}

#[tokio::test]
async fn creates_lists_and_removes_worktrees() {
    let git = Git::default();
    let repo = TestRepo::new();
    let cwd = repo.cwd();
    let parent = tempfile::tempdir().unwrap();
    let path = std::fs::canonicalize(parent.path())
        .unwrap()
        .join("wt")
        .to_string_lossy()
        .into_owned();
    let worktree = git
        .create_worktree(CreateWorktreeInput {
            cwd: cwd.clone(),
            ref_name: "main".into(),
            new_ref_name: Some("wt-branch".into()),
            path: path.clone(),
        })
        .await
        .unwrap();
    assert_eq!(worktree.ref_name, "wt-branch");
    let entries = git.list_worktrees(&cwd).await.unwrap();
    assert!(entries
        .iter()
        .any(|e| e.path == path && e.branch.as_deref() == Some("wt-branch")));
    let error = git.switch_ref(&cwd, "wt-branch").await.unwrap_err();
    assert_eq!(
        error.reason,
        Some(GitCommandErrorReason::BranchCheckedOutInWorktree)
    );
    std::fs::write(format!("{path}/dirty.txt"), "x").unwrap();
    assert!(git.remove_worktree(&cwd, &path, false).await.is_err());
    git.remove_worktree(&cwd, &path, true).await.unwrap();
    assert!(!std::path::Path::new(&path).exists());
    // Already gone: pruned without error.
    git.remove_worktree(&cwd, &path, true).await.unwrap();
}

#[tokio::test]
async fn commits_selected_files_and_reports_nothing_to_commit() {
    let git = Git::default();
    let repo = TestRepo::new();
    let cwd = repo.cwd();
    repo.write("a.txt", "a\n");
    repo.write("b.txt", "b\n");
    let context = git
        .prepare_commit_context(&cwd, &["a.txt".into()])
        .await
        .unwrap()
        .unwrap();
    assert!(context.staged_summary.contains("a.txt") && !context.staged_summary.contains("b.txt"));
    assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "");
    let result = git
        .commit(
            &cwd,
            "add a",
            "body",
            CommitOptions {
                stage: Some(vec!["a.txt".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.commit_sha, repo.git(&["rev-parse", "HEAD"]));
    assert_eq!(
        repo.git(&["show", "--name-only", "--format=%s%n%b", "HEAD"]),
        "add a\nbody\n\n\na.txt"
    );
    assert_eq!(repo.git(&["status", "--porcelain"]), "?? b.txt");
    let error = git
        .commit(
            &cwd,
            "x",
            "",
            CommitOptions {
                stage: Some(vec!["a.txt".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, CommitError::NothingToCommit { .. }));
    let error = git
        .commit(
            &cwd,
            "x",
            "",
            CommitOptions {
                stage: Some(vec![]),
                expected_branch: Some("other".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("no longer checked out"));
    assert!(git
        .prepare_commit_context(&cwd, &["a.txt".into()])
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn failing_commit_hooks_surface_as_errors() {
    let git = Git::default();
    let repo = TestRepo::new();
    let hook = repo.path().join(".git/hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\necho nope >&2\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    repo.write("a.txt", "a\n");
    let error = git
        .commit(
            &repo.cwd(),
            "x",
            "",
            CommitOptions {
                stage: Some(vec![]),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    let CommitError::Git(error) = error else {
        panic!("git error")
    };
    assert!(error.cause.unwrap()["stderr"]
        .as_str()
        .unwrap()
        .contains("nope"));
}

#[tokio::test]
async fn pushes_publish_then_skip_then_pull() {
    let git = Git::default();
    let repo = TestRepo::new();
    let remote = repo.with_origin();
    let cwd = repo.cwd();
    let skipped = git
        .push_current_branch(&cwd, None, PushOptions::default())
        .await
        .unwrap();
    assert_eq!(skipped.status, PushStatus::SkippedUpToDate);
    repo.git(&["checkout", "-q", "-b", "feature"]);
    repo.write("f.txt", "f\n");
    repo.commit_all("feature");
    let pushed = git
        .push_current_branch(&cwd, None, PushOptions::default())
        .await
        .unwrap();
    assert_eq!(pushed.status, PushStatus::Pushed);
    assert!(pushed.set_upstream);
    assert_eq!(pushed.upstream_branch.as_deref(), Some("origin/feature"));
    assert_eq!(
        git.upstream_ref(&cwd, "feature").await.unwrap().as_deref(),
        Some("origin/feature")
    );
    let again = git
        .push_current_branch(&cwd, None, PushOptions::default())
        .await
        .unwrap();
    assert_eq!(again.status, PushStatus::SkippedUpToDate);
    let error = git
        .push_current_branch(
            &cwd,
            None,
            PushOptions {
                expected_branch: Some("main".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(error.detail.contains("Nothing was pushed"));

    // Another clone advances the remote; pull fast-forwards.
    let other = tempfile::tempdir().unwrap();
    git_in(
        other.path(),
        &[
            "clone",
            "-q",
            "-b",
            "feature",
            &remote.path().to_string_lossy(),
            ".",
        ],
    );
    git_in(other.path(), &["config", "user.name", "T"]);
    git_in(other.path(), &["config", "user.email", "t@example.com"]);
    std::fs::write(other.path().join("g.txt"), "g").unwrap();
    git_in(other.path(), &["add", "-A"]);
    git_in(other.path(), &["commit", "-q", "-m", "remote"]);
    git_in(other.path(), &["push", "-q"]);
    let pulled = git.pull_current_branch(&cwd).await.unwrap();
    assert_eq!(pulled.status, PullStatus::Pulled);
    assert_eq!(pulled.upstream_ref.as_deref(), Some("origin/feature"));
    assert_eq!(
        git.pull_current_branch(&cwd).await.unwrap().status,
        PullStatus::SkippedUpToDate
    );

    // Diverge: push is rejected with an actionable reason.
    repo.git(&["reset", "-q", "--hard", "HEAD~1"]);
    repo.write("h.txt", "h\n");
    repo.commit_all("local");
    let error = git
        .push_current_branch(&cwd, None, PushOptions::default())
        .await
        .unwrap_err();
    assert_eq!(
        error.reason,
        Some(GitCommandErrorReason::PushRejectedNonFastForward)
    );
    assert!(error.detail.contains("Pull or rebase"));
    let error = git.pull_current_branch(&cwd).await.unwrap_err();
    assert!(error.detail.contains("diverged"));
}

#[tokio::test]
async fn push_without_remote_or_branch_fails_clearly() {
    let git = Git::default();
    let repo = TestRepo::new();
    let error = git
        .push_current_branch(&repo.cwd(), None, PushOptions::default())
        .await
        .unwrap_err();
    assert!(error.detail.contains("no git remote is configured"));
    repo.git(&["checkout", "-q", "--detach"]);
    let error = git
        .push_current_branch(&repo.cwd(), None, PushOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.detail, "Cannot push from detached HEAD.");
    let error = git.pull_current_branch(&repo.cwd()).await.unwrap_err();
    assert_eq!(error.detail, "Cannot pull from detached HEAD.");
}
