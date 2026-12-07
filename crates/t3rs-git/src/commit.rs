//! Staging, committing, pushing, pulling and fetching.
//!
//! Ports the write half of upstream `GitVcsDriverCore.ts`. Each operation
//! names the branch it expects, so a checkout that changes underneath it
//! fails instead of committing to or pushing another branch.

use t3rs_contracts::GitCommandError;

use crate::error::{classify_git_failure, git_error, GitResult};
use crate::git::{chomp, parse_remote_ref, trim_ascii, Git, GitOptions, StatusOptions};
use crate::process::EnvOverrides;

const COMMIT_TIMEOUT_MS: u64 = 10 * 60_000;
const NETWORK_TIMEOUT_MS: u64 = 10 * 60_000;
const DIFF_BASE: [&str; 5] = [
    "-c",
    "diff.relative=false",
    "diff",
    "--no-ext-diff",
    "--no-textconv",
];

/// Raised when staging finds nothing to commit.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CommitError {
    #[error("{detail}")]
    NothingToCommit {
        operation: String,
        cwd: String,
        detail: String,
    },
    #[error("{}", .0.detail)]
    Git(GitCommandError),
}

impl From<GitCommandError> for CommitError {
    fn from(error: GitCommandError) -> Self {
        Self::Git(error)
    }
}

#[derive(Debug, Clone, Default)]
pub struct CommitOptions {
    /// Stage before committing. `Some(vec![])` stages everything; a non-empty
    /// list commits only those paths and leaves other staged changes alone.
    pub stage: Option<Vec<String>>,
    pub expected_branch: Option<String>,
    pub env: EnvOverrides,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitResult {
    pub commit_sha: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitContext {
    pub staged_summary: String,
    pub staged_patch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushStatus {
    Pushed,
    SkippedUpToDate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushResult {
    pub status: PushStatus,
    pub branch: String,
    pub upstream_branch: Option<String>,
    pub push_remote: Option<String>,
    pub set_upstream: bool,
}

#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    pub expected_branch: Option<String>,
    /// An exact Git remote name. Not trimmed: Git allows Unicode whitespace in names.
    pub remote_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullStatus {
    Pulled,
    SkippedUpToDate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullResult {
    pub status: PullStatus,
    pub ref_name: String,
    pub upstream_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushDestination {
    pub remote_name: String,
    pub branch_name: String,
    /// The push creates or moves a branch of its own rather than its upstream.
    pub publishes: bool,
    /// `(remote, branch, upstream ref)` of the configured upstream.
    pub upstream: Option<(String, String, String)>,
    pub push_remote: Option<String>,
}

fn publish_branch_name<'a>(branch: &'a str, remote: &str) -> &'a str {
    parse_remote_ref(branch, &[remote.to_string()])
        .map(|(_, b)| b)
        .unwrap_or(branch)
}

/// Fixed explanations for fetch and pull failures; stderr itself can carry credentials.
pub fn fetch_failure_detail(stderr: &str) -> Option<&'static str> {
    let normalized = stderr.to_lowercase();
    if normalized.contains("not possible to fast-forward")
        || normalized.contains("diverging branches")
    {
        return Some(
            "The branch has diverged from its upstream. Rebase or merge manually, then try again.",
        );
    }
    if normalized.contains("would be overwritten by merge") {
        return Some("Your local changes would be overwritten by pulling. Commit or stash them, then pull again.");
    }
    if normalized.contains("couldn't find remote ref") {
        return Some("The upstream branch no longer exists on the remote.");
    }
    None
}

impl Git {
    async fn stage_for_commit(
        &self,
        cwd: &str,
        file_paths: &[String],
        env: &EnvOverrides,
    ) -> GitResult<()> {
        const OP: &str = "GitVcsDriver.prepareCommitContext.stage";
        if file_paths.is_empty() {
            self.run(
                OP,
                cwd,
                &["add", "-A", "--", "."],
                GitOptions::default().env(env.clone()),
            )
            .await?;
            return Ok(());
        }
        // Literal pathspecs: a file named like pathspec magic must stage as itself.
        let mut stdin = Vec::new();
        for path in file_paths {
            stdin.extend_from_slice(path.as_bytes());
            stdin.push(0);
        }
        self.run(
            OP,
            cwd,
            &[
                "--literal-pathspecs",
                "add",
                "-A",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ],
            GitOptions::default().env(env.clone()).stdin(stdin),
        )
        .await
        .map(drop)
    }

    /// Stages into a scratch index and reports what a commit would contain.
    /// Returns `None` when nothing would be committed. The real index is untouched.
    pub async fn prepare_commit_context(
        &self,
        cwd: &str,
        file_paths: &[String],
    ) -> GitResult<Option<CommitContext>> {
        const OP: &str = "GitVcsDriver.prepareCommitContext";
        let git_dir = self
            .stdout(OP, cwd, &["rev-parse", "--absolute-git-dir"])
            .await?;
        let scratch = format!(
            "{}/t3-commit-index-{}",
            chomp(&git_dir),
            uuid::Uuid::new_v4().simple()
        );
        let index = self
            .stdout(
                OP,
                cwd,
                &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            )
            .await?;
        // Copying keeps the stat cache, so staging does not rehash every file.
        let _ = tokio::fs::copy(chomp(&index), &scratch).await;
        let env: EnvOverrides = vec![("GIT_INDEX_FILE".to_string(), Some(scratch.clone()))];
        let result = async {
            if !file_paths.is_empty() {
                let head = self
                    .run(
                        OP,
                        cwd,
                        &["rev-parse", "--verify", "--quiet", "HEAD"],
                        GitOptions::allow_fail(),
                    )
                    .await?;
                // Even with GIT_INDEX_FILE, reset clears the repository's merge state.
                let tree = if head.exit_code == 0 {
                    "HEAD"
                } else {
                    "--empty"
                };
                self.run(
                    OP,
                    cwd,
                    &["read-tree", tree],
                    GitOptions::default().env(env.clone()),
                )
                .await?;
            }
            self.stage_for_commit(cwd, file_paths, &env).await?;
            let mut summary_args = DIFF_BASE.to_vec();
            summary_args.extend(["--cached", "--name-status"]);
            let summary = self
                .run(
                    OP,
                    cwd,
                    &summary_args,
                    GitOptions::default().env(env.clone()),
                )
                .await?;
            if trim_ascii(&summary.stdout).is_empty() {
                return Ok(None);
            }
            let mut patch_args = DIFF_BASE.to_vec();
            patch_args.extend(["--cached", "--patch", "--minimal"]);
            let patch = self
                .run(
                    OP,
                    cwd,
                    &patch_args,
                    GitOptions::default().env(env.clone()).max_output(4_000_000),
                )
                .await?;
            Ok(Some(CommitContext {
                staged_summary: summary.stdout,
                staged_patch: patch.stdout,
            }))
        }
        .await;
        let _ = tokio::fs::remove_file(&scratch).await;
        let _ = tokio::fs::remove_file(format!("{scratch}.lock")).await;
        result
    }

    /// Commits staged changes, optionally staging first.
    pub async fn commit(
        &self,
        cwd: &str,
        subject: &str,
        body: &str,
        options: CommitOptions,
    ) -> Result<CommitResult, CommitError> {
        const OP: &str = "GitVcsDriver.commit";
        if let Some(expected) = &options.expected_branch {
            if self
                .current_branch("GitVcsDriver.commit.branch", cwd)
                .await?
                .as_ref()
                != Some(expected)
            {
                return Err(git_error(
                    OP,
                    cwd,
                    format!("{expected} is no longer checked out at {cwd}. Nothing was committed."),
                )
                .into());
            }
        }
        let selected: Vec<String> = options.stage.clone().unwrap_or_default();
        if options.stage.is_some() {
            if !selected.is_empty() {
                // `commit --only` refuses during a merge; it would drop the other parent's changes.
                let git_dir = self
                    .stdout(OP, cwd, &["rev-parse", "--absolute-git-dir"])
                    .await?;
                for (head, operation) in [
                    ("MERGE_HEAD", "merge"),
                    ("CHERRY_PICK_HEAD", "cherry-pick"),
                    ("REVERT_HEAD", "revert"),
                    ("sequencer", "cherry-pick or revert"),
                ] {
                    if std::path::Path::new(chomp(&git_dir)).join(head).exists() {
                        return Err(git_error(
                            OP,
                            cwd,
                            format!("A {operation} is in progress. Finish or abort it before committing selected files."),
                        )
                        .into());
                    }
                }
            }
            self.stage_for_commit(cwd, &selected, &options.env).await?;
        }
        let mut staged_args = DIFF_BASE.to_vec();
        staged_args.extend(["--cached", "--quiet"]);
        if !selected.is_empty() {
            staged_args.push("--");
            staged_args.extend(selected.iter().map(String::as_str));
        }
        let staged = self
            .run(
                "GitVcsDriver.commit.stagedChanges",
                cwd,
                &staged_args,
                GitOptions {
                    allow_non_zero_exit: true,
                    ..GitOptions::default()
                        .env(vec![("GIT_LITERAL_PATHSPECS".into(), Some("1".into()))])
                },
            )
            .await?;
        if staged.exit_code == 0 {
            // A merge with no content changes still needs its commit.
            let git_dir = self
                .stdout(OP, cwd, &["rev-parse", "--absolute-git-dir"])
                .await?;
            if !std::path::Path::new(chomp(&git_dir))
                .join("MERGE_HEAD")
                .exists()
            {
                return Err(CommitError::NothingToCommit {
                    operation: OP.to_string(),
                    cwd: cwd.to_string(),
                    detail: "Staging found no changes.".to_string(),
                });
            }
        }
        let mut args: Vec<&str> = vec!["commit", "-m", subject];
        let body = body.trim();
        if !body.is_empty() {
            args.extend(["-m", body]);
        }
        let mut env = options.env.clone();
        if !selected.is_empty() {
            env.push(("GIT_LITERAL_PATHSPECS".into(), Some("1".into())));
            args.extend(["--only", "--"]);
            args.extend(selected.iter().map(String::as_str));
        }
        let result = self
            .run(
                OP,
                cwd,
                &args,
                GitOptions::allow_fail()
                    .env(env)
                    .timeout(options.timeout_ms.unwrap_or(COMMIT_TIMEOUT_MS)),
            )
            .await?;
        if result.exit_code != 0 {
            let mut error = git_error(
                OP,
                cwd,
                "git commit failed. A commit hook may have rejected it.",
            );
            error.exit_code = Some(result.exit_code as f64);
            error.stderr_length = Some(result.stderr.len() as f64);
            error.reason = classify_git_failure(&result.stderr);
            // Hook output is the user's own tooling talking to them; keep a bounded tail.
            let tail: String = result
                .stderr
                .chars()
                .rev()
                .take(4_000)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            error.cause = Some(serde_json::json!({ "stderr": tail }));
            return Err(error.into());
        }
        let sha = self
            .stdout(
                "GitVcsDriver.commit.commitSha",
                cwd,
                &["rev-parse", "--verify", "HEAD"],
            )
            .await?;
        Ok(CommitResult {
            commit_sha: chomp(&sha).to_string(),
        })
    }

    async fn configured_push_remote(&self, cwd: &str, branch: &str) -> GitResult<Option<String>> {
        if let Some(remote) = self
            .read_config_value(cwd, &format!("branch.{branch}.pushRemote"))
            .await?
        {
            return Ok(Some(remote));
        }
        self.read_config_value(cwd, "remote.pushDefault").await
    }

    async fn push_remote_name(
        &self,
        cwd: &str,
        branch: &str,
        fallback: Option<&str>,
    ) -> GitResult<Option<String>> {
        if let Some(remote) = self.configured_push_remote(cwd, branch).await? {
            return Ok(Some(remote));
        }
        if let Some(fallback) = fallback {
            return Ok(Some(fallback.to_string()));
        }
        Ok(self.primary_remote_name(cwd).await.unwrap_or(None))
    }

    /// The upstream of `branch` as `remote/branch`, if its tracking ref exists.
    pub async fn upstream_ref(&self, cwd: &str, branch: &str) -> GitResult<Option<String>> {
        let spec = format!("{branch}@{{upstream}}");
        let line = self
            .try_line(
                "GitVcsDriver.readCurrentUpstreamRef",
                cwd,
                &["rev-parse", "--abbrev-ref", "--symbolic-full-name", &spec],
            )
            .await?;
        Ok(line
            .map(|l| trim_ascii(&l).to_string())
            .filter(|l| !l.is_empty()))
    }

    /// Where a push of `branch` goes, or `None` when no remote can take it.
    pub async fn resolve_push_destination(
        &self,
        cwd: &str,
        branch: &str,
        has_upstream: bool,
    ) -> GitResult<Option<PushDestination>> {
        let configured_remote = self
            .read_config_value(cwd, &format!("branch.{branch}.remote"))
            .await?;
        if !has_upstream {
            let merge_branch = self
                .read_config_value(cwd, &format!("branch.{branch}.merge"))
                .await?
                .and_then(|m| m.strip_prefix("refs/heads/").map(str::to_string));
            let mut gone_upstream: Option<(String, String)> = None;
            let mut gone_base: Option<(String, String, String)> = None;
            if let (Some(merge), Some(remote)) = (&merge_branch, &configured_remote) {
                if remote != "." {
                    // A branch tracking its own name was published and its remote ref is gone;
                    // one tracking another name was only based on that branch.
                    if merge == publish_branch_name(branch, remote) {
                        gone_upstream = Some((remote.clone(), merge.clone()));
                    } else {
                        gone_base =
                            Some((remote.clone(), merge.clone(), format!("{remote}/{merge}")));
                    }
                }
            }
            let Some(remote_name) = self
                .push_remote_name(cwd, branch, gone_upstream.as_ref().map(|(r, _)| r.as_str()))
                .await?
            else {
                return Ok(None);
            };
            let branch_name = match &gone_upstream {
                Some((_, name)) => name.clone(),
                None if configured_remote.as_deref() == Some(".") => branch.to_string(),
                None => publish_branch_name(branch, &remote_name).to_string(),
            };
            return Ok(Some(PushDestination {
                remote_name,
                branch_name,
                publishes: true,
                upstream: gone_base,
                push_remote: None,
            }));
        }
        if configured_remote.as_deref() == Some(".") {
            let Some(local_upstream) = self.upstream_ref(cwd, branch).await.unwrap_or(None) else {
                return Ok(None);
            };
            let Some(remote_name) = self
                .push_remote_name(cwd, branch, None)
                .await
                .unwrap_or(None)
            else {
                return Ok(None);
            };
            return Ok(Some(PushDestination {
                remote_name,
                branch_name: branch.to_string(),
                publishes: true,
                upstream: Some((".".to_string(), local_upstream.clone(), local_upstream)),
                push_remote: None,
            }));
        }
        let Some(upstream_ref) = self.upstream_ref(cwd, branch).await.unwrap_or(None) else {
            return Ok(None);
        };
        let remote_names = self.list_remote_names(cwd).await.unwrap_or_default();
        let Some((upstream_remote, upstream_branch)) =
            parse_remote_ref(&upstream_ref, &remote_names).or_else(|| {
                upstream_ref
                    .split_once('/')
                    .filter(|(r, b)| !r.is_empty() && !b.is_empty())
            })
        else {
            return Ok(None);
        };
        let upstream = (
            upstream_remote.to_string(),
            upstream_branch.to_string(),
            upstream_ref.clone(),
        );
        if upstream_branch == publish_branch_name(branch, upstream_remote) {
            let push_remote = self
                .configured_push_remote(cwd, branch)
                .await
                .unwrap_or(None)
                .filter(|remote| remote != upstream_remote);
            return Ok(Some(PushDestination {
                remote_name: push_remote
                    .clone()
                    .unwrap_or_else(|| upstream_remote.to_string()),
                branch_name: upstream_branch.to_string(),
                publishes: false,
                upstream: Some(upstream),
                push_remote,
            }));
        }
        let remote_name = self
            .push_remote_name(cwd, branch, None)
            .await
            .unwrap_or(None)
            .unwrap_or_else(|| upstream_remote.to_string());
        Ok(Some(PushDestination {
            branch_name: publish_branch_name(branch, &remote_name).to_string(),
            remote_name,
            publishes: true,
            upstream: Some(upstream),
            push_remote: None,
        }))
    }

    async fn record_pushed_upstream(
        &self,
        cwd: &str,
        branch: &str,
        remote: &str,
        publish_branch: &str,
    ) -> bool {
        let result: GitResult<()> = async {
            self.write_config_value(
                cwd,
                &format!("branch.{branch}.merge"),
                &format!("refs/heads/{publish_branch}"),
            )
            .await?;
            self.write_config_value(cwd, &format!("branch.{branch}.remote"), remote)
                .await?;
            let rebase = self
                .read_config_value(cwd, "branch.autoSetupRebase")
                .await?;
            if matches!(rebase.as_deref(), Some("always" | "remote")) {
                self.write_config_value(cwd, &format!("branch.{branch}.rebase"), "true")
                    .await?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = &result {
            tracing::warn!(detail = %error.detail, "pushed, but could not record the branch upstream");
        }
        result.is_ok()
    }

    async fn remote_ref_contains(&self, cwd: &str, remote_ref: &str, source: &str) -> bool {
        let reference = format!("refs/remotes/{remote_ref}");
        self.run(
            "GitVcsDriver.remoteRefContainsHead",
            cwd,
            &["merge-base", "--is-ancestor", source, &reference],
            GitOptions::allow_fail(),
        )
        .await
        .is_ok_and(|r| r.exit_code == 0)
    }

    /// True when the remote pushes to the URL it fetches from, so its tracking ref speaks for it.
    async fn pushes_only_to_fetch_url(&self, cwd: &str, remote: &str) -> bool {
        let fetch = self
            .try_line(
                "GitVcsDriver.pushesOnlyToFetchUrl",
                cwd,
                &["remote", "get-url", "--", remote],
            )
            .await;
        let push = self
            .try_line(
                "GitVcsDriver.pushesOnlyToFetchUrl",
                cwd,
                &["remote", "get-url", "--push", "--all", "--", remote],
            )
            .await;
        matches!((fetch, push), (Ok(Some(fetch)), Ok(Some(push))) if fetch == push)
    }

    async fn push_refspec(
        &self,
        operation: &str,
        cwd: &str,
        remote: &str,
        source: &str,
        branch: &str,
    ) -> GitResult<()> {
        let refspec = format!("{source}:refs/heads/{branch}");
        self.run(
            operation,
            cwd,
            &["push", "--", remote, &refspec],
            GitOptions::default().timeout(NETWORK_TIMEOUT_MS),
        )
        .await
        .map(drop)
    }

    /// Pushes the checked-out branch, publishing it when it has no upstream.
    pub async fn push_current_branch(
        &self,
        cwd: &str,
        fallback_branch: Option<&str>,
        options: PushOptions,
    ) -> GitResult<PushResult> {
        const OP: &str = "GitVcsDriver.pushCurrentBranch";
        let details = self.status_details(cwd, StatusOptions::default()).await?;
        if let Some(expected) = &options.expected_branch {
            if details.branch.as_ref() != Some(expected) {
                return Err(git_error(
                    OP,
                    cwd,
                    format!("{expected} is no longer checked out at {cwd}. Nothing was pushed."),
                ));
            }
        }
        let Some(branch) = details
            .branch
            .clone()
            .or_else(|| fallback_branch.map(str::to_string))
        else {
            return Err(git_error(OP, cwd, "Cannot push from detached HEAD."));
        };
        // The branch read above is compared and pushed by its own ref, so a checkout that changes
        // meanwhile cannot send, or vouch for, another branch's commits.
        let source = match &details.branch {
            Some(branch) => format!("refs/heads/{branch}"),
            None => "HEAD".to_string(),
        };
        let pushed = |upstream: Option<String>, push_remote: Option<String>, set_upstream: bool| {
            PushResult {
                status: PushStatus::Pushed,
                branch: branch.clone(),
                upstream_branch: upstream,
                push_remote,
                set_upstream,
            }
        };
        let skipped = |upstream: Option<String>, push_remote: Option<String>| PushResult {
            status: PushStatus::SkippedUpToDate,
            branch: branch.clone(),
            upstream_branch: upstream,
            push_remote,
            set_upstream: false,
        };
        if let Some(remote) = options.remote_name.as_deref().filter(|r| !r.is_empty()) {
            let publish = publish_branch_name(&branch, remote);
            self.push_refspec(
                "GitVcsDriver.pushCurrentBranch.pushWithRequestedRemote",
                cwd,
                remote,
                &source,
                publish,
            )
            .await?;
            let set = self
                .record_pushed_upstream(cwd, &branch, remote, publish)
                .await;
            return Ok(pushed(Some(format!("{remote}/{publish}")), None, set));
        }

        let no_delta = details.ahead_count == 0 && details.behind_count == 0;
        let destination = self
            .resolve_push_destination(cwd, &branch, details.has_upstream)
            .await?;
        if no_delta && details.has_upstream {
            match &destination {
                None => return Ok(skipped(details.upstream_ref.clone(), None)),
                Some(d) if d.push_remote.is_none() => {
                    let local_upstream = d.upstream.as_ref().is_some_and(|u| u.0 == ".");
                    if !local_upstream && self.pushes_only_to_fetch_url(cwd, &d.remote_name).await {
                        return Ok(skipped(details.upstream_ref.clone(), None));
                    }
                }
                Some(d) => {
                    let push_remote = d.push_remote.clone().unwrap_or_default();
                    let push_ref = format!("{push_remote}/{}", d.branch_name);
                    if self.pushes_only_to_fetch_url(cwd, &push_remote).await
                        && self
                            .fetch_remote_branch(cwd, &push_remote, &d.branch_name)
                            .await
                            .is_ok()
                        && self.remote_ref_contains(cwd, &push_ref, &source).await
                    {
                        return Ok(skipped(Some(push_ref), Some(push_remote)));
                    }
                }
            }
        } else if no_delta
            && self
                .comparison_base_ref(cwd, &branch)
                .await
                .unwrap_or(None)
                .is_some()
        {
            match &destination {
                None => return Ok(skipped(None, None)),
                Some(d) => {
                    if self
                        .remote_ref_contains(
                            cwd,
                            &format!("{}/{}", d.remote_name, d.branch_name),
                            &source,
                        )
                        .await
                        && self.pushes_only_to_fetch_url(cwd, &d.remote_name).await
                    {
                        return Ok(skipped(None, None));
                    }
                }
            }
        }

        let Some(destination) = destination else {
            let local_remote = self
                .read_config_value(cwd, &format!("branch.{branch}.remote"))
                .await?
                .as_deref()
                == Some(".");
            if !details.has_upstream || local_remote {
                return Err(git_error(
                    OP,
                    cwd,
                    "Cannot push because no git remote is configured for this repository.",
                ));
            }
            if let Some(expected) = &options.expected_branch {
                return Err(git_error(
                    OP,
                    cwd,
                    format!("Could not resolve where to push {expected}. Nothing was pushed."),
                ));
            }
            self.run(
                "GitVcsDriver.pushCurrentBranch.push",
                cwd,
                &["push"],
                GitOptions::default().timeout(NETWORK_TIMEOUT_MS),
            )
            .await?;
            return Ok(pushed(details.upstream_ref.clone(), None, false));
        };
        if destination.publishes {
            self.push_refspec(
                if destination.upstream.is_some() {
                    "GitVcsDriver.pushCurrentBranch.pushOwnBranch"
                } else {
                    "GitVcsDriver.pushCurrentBranch.pushWithUpstream"
                },
                cwd,
                &destination.remote_name,
                &source,
                &destination.branch_name,
            )
            .await?;
            let set = self
                .record_pushed_upstream(
                    cwd,
                    &branch,
                    &destination.remote_name,
                    &destination.branch_name,
                )
                .await;
            return Ok(pushed(
                Some(format!(
                    "{}/{}",
                    destination.remote_name, destination.branch_name
                )),
                None,
                set,
            ));
        }
        self.push_refspec(
            "GitVcsDriver.pushCurrentBranch.pushUpstream",
            cwd,
            &destination.remote_name,
            &source,
            &destination.branch_name,
        )
        .await?;
        let upstream = match &destination.push_remote {
            Some(_) => Some(format!(
                "{}/{}",
                destination.remote_name, destination.branch_name
            )),
            None => destination.upstream.as_ref().map(|u| u.2.clone()),
        };
        Ok(pushed(upstream, destination.push_remote.clone(), false))
    }

    /// Fast-forwards the checked-out branch to its upstream.
    pub async fn pull_current_branch(&self, cwd: &str) -> GitResult<PullResult> {
        const OP: &str = "GitVcsDriver.pullCurrentBranch";
        let Some(ref_name) = self
            .current_branch("GitVcsDriver.pullCurrentBranch.branch", cwd)
            .await?
        else {
            return Err(git_error(OP, cwd, "Cannot pull from detached HEAD."));
        };
        let mut upstream_ref = self.upstream_ref(cwd, &ref_name).await?;
        let remote = self
            .read_config_value(cwd, &format!("branch.{ref_name}.remote"))
            .await?;
        let merge_ref = self
            .read_config_value(cwd, &format!("branch.{ref_name}.merge"))
            .await?;
        // `@{upstream}` needs the tracking ref, which `git pull` fetches when it is missing
        // (an unborn branch's first pull, or a deleted or pruned ref).
        if upstream_ref.is_none() {
            if let (Some(remote), Some(merge)) = (&remote, &merge_ref) {
                let merge_branch = merge.strip_prefix("refs/heads/").unwrap_or(merge);
                upstream_ref = Some(if remote == "." {
                    merge_branch.to_string()
                } else {
                    format!("{remote}/{merge_branch}")
                });
            }
        }
        let Some(upstream_ref) = upstream_ref else {
            return Err(git_error(
                OP,
                cwd,
                "Current branch has no upstream configured. Push with upstream first.",
            ));
        };
        let before = self
            .try_line(
                "GitVcsDriver.pullCurrentBranch.beforeSha",
                cwd,
                &["rev-parse", "HEAD"],
            )
            .await?;
        let result = self
            .run(
                OP,
                cwd,
                &["pull", "--ff-only"],
                GitOptions::allow_fail().timeout(NETWORK_TIMEOUT_MS),
            )
            .await?;
        if result.exit_code != 0 {
            let mut error = git_error(
                OP,
                cwd,
                fetch_failure_detail(&result.stderr).unwrap_or("git pull failed"),
            );
            error.exit_code = Some(result.exit_code as f64);
            error.reason = classify_git_failure(&result.stderr);
            return Err(error);
        }
        let after = self
            .try_line(
                "GitVcsDriver.pullCurrentBranch.afterSha",
                cwd,
                &["rev-parse", "HEAD"],
            )
            .await?;
        Ok(PullResult {
            status: if before.is_some() && before == after {
                PullStatus::SkippedUpToDate
            } else {
                PullStatus::Pulled
            },
            ref_name,
            upstream_ref: Some(upstream_ref),
        })
    }

    pub async fn fetch_remote(&self, cwd: &str, remote: &str) -> GitResult<()> {
        self.run(
            "GitVcsDriver.fetchRemote",
            cwd,
            &["fetch", "--quiet", "--no-tags", "--", remote],
            GitOptions::default()
                .timeout(NETWORK_TIMEOUT_MS)
                .detail("git fetch failed"),
        )
        .await
        .map(drop)
    }

    /// Fetches one branch into its remote-tracking ref.
    pub async fn fetch_remote_branch(
        &self,
        cwd: &str,
        remote: &str,
        branch: &str,
    ) -> GitResult<()> {
        let refspec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
        self.run(
            "GitVcsDriver.fetchRemoteTrackingBranch",
            cwd,
            &["fetch", "--quiet", "--no-tags", "--", remote, &refspec],
            GitOptions::default()
                .timeout(NETWORK_TIMEOUT_MS)
                .detail("git fetch failed"),
        )
        .await
        .map(drop)
    }

    /// Fetches a remote ref straight into a local branch that is not checked out.
    pub async fn fetch_ref_into_branch(
        &self,
        cwd: &str,
        remote: &str,
        remote_ref: &str,
        local_branch: &str,
    ) -> GitResult<()> {
        let refspec = format!("+{remote_ref}:refs/heads/{local_branch}");
        self.run(
            "GitVcsDriver.fetchRefIntoBranch",
            cwd,
            &["fetch", "--quiet", "--no-tags", "--", remote, &refspec],
            GitOptions::default()
                .timeout(NETWORK_TIMEOUT_MS)
                .detail("git fetch failed"),
        )
        .await
        .map(drop)
    }

    /// Adds `url` as a remote, reusing a remote that already points there.
    pub async fn ensure_remote(
        &self,
        cwd: &str,
        preferred_name: &str,
        url: &str,
    ) -> GitResult<String> {
        const OP: &str = "GitVcsDriver.ensureRemote";
        let remotes = self.list_remotes(cwd).await?;
        if let Some(existing) = remotes.iter().find(|r| r.url == url) {
            return Ok(existing.name.clone());
        }
        let base = crate::git::sanitize_remote_name(preferred_name);
        let mut name = base.clone();
        let mut suffix = 2;
        while remotes.iter().any(|r| r.name == name) {
            name = format!("{base}-{suffix}");
            suffix += 1;
        }
        self.run(
            OP,
            cwd,
            &["remote", "add", "--", &name, url],
            GitOptions::default().detail("git remote add failed"),
        )
        .await?;
        Ok(name)
    }
}
