//! Stacked Git actions: optional feature branch, commit, push and pull request,
//! run as one user action with progress events.
//!
//! Commit and pull-request text comes from a [`TextGenerator`], and pull
//! requests from a [`PullRequestProvider`], so the forge and the model stay
//! outside this crate.

use std::sync::{Arc, Mutex};

use t3rs_contracts::*;

use crate::branch_names::{resolve_auto_feature_branch_name, sanitize_feature_branch_name};
use crate::commit::{CommitError, CommitOptions, PushOptions, PushStatus};
use crate::git::{Git, StatusOptions};

const MAX_PROGRESS_TEXT_LENGTH: usize = 500;
const SHORT_SHA_LENGTH: usize = 7;
const TOAST_DESCRIPTION_MAX: usize = 72;
const STAGED_SUMMARY_CONTEXT_CHARS: usize = 8_000;
const STAGED_PATCH_CONTEXT_CHARS: usize = 50_000;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{detail}")]
pub struct GitManagerError {
    pub operation: String,
    pub cwd: String,
    pub detail: String,
    pub git: Option<GitCommandError>,
}

impl GitManagerError {
    fn new(operation: &str, cwd: &str, detail: impl Into<String>) -> Self {
        Self {
            operation: operation.to_string(),
            cwd: cwd.to_string(),
            detail: detail.into(),
            git: None,
        }
    }
}

impl From<GitCommandError> for GitManagerError {
    fn from(error: GitCommandError) -> Self {
        Self {
            operation: error.operation.clone(),
            cwd: error.cwd.clone(),
            detail: error.detail.clone(),
            git: Some(error),
        }
    }
}

type ManagerResult<T> = Result<T, GitManagerError>;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GeneratedCommitMessage {
    pub subject: String,
    pub body: String,
    pub branch: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CommitMessageRequest {
    pub cwd: String,
    pub branch: Option<String>,
    pub staged_summary: String,
    pub staged_patch: String,
    pub include_branch: bool,
}

#[derive(Debug, Clone)]
pub struct PullRequestContentRequest {
    pub cwd: String,
    pub base_branch: String,
    pub head_branch: String,
    pub commit_summary: String,
    pub diff_summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestContent {
    pub title: String,
    pub body: String,
}

/// Writes commit messages and pull request text, normally with a model.
#[async_trait::async_trait]
pub trait TextGenerator: Send + Sync {
    /// Whether subjects follow Conventional Commits, which lowercases the description.
    fn conventional_commits(&self) -> bool {
        false
    }
    async fn generate_commit_message(
        &self,
        request: CommitMessageRequest,
    ) -> Result<GeneratedCommitMessage, String>;
    async fn generate_pull_request_content(
        &self,
        request: PullRequestContentRequest,
    ) -> Result<PullRequestContent, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestSummary {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub base_branch: String,
    pub head_branch: String,
}

#[derive(Debug, Clone)]
pub struct CreatePullRequest {
    pub cwd: String,
    pub base_branch: String,
    pub head_branch: String,
    pub title: String,
    pub body: String,
}

/// The forge hosting the repository's pull requests.
#[async_trait::async_trait]
pub trait PullRequestProvider: Send + Sync {
    /// What the forge calls a change request, e.g. "PR" or "MR".
    fn short_label(&self) -> String {
        "PR".to_string()
    }
    async fn find_open(
        &self,
        cwd: &str,
        head_branch: &str,
    ) -> Result<Option<PullRequestSummary>, String>;
    async fn create(&self, request: CreatePullRequest) -> Result<PullRequestSummary, String>;
}

pub trait ProgressReporter: Send + Sync {
    fn publish(&self, event: GitActionProgressEvent);
}

fn limit_context(value: &str, max_chars: usize) -> String {
    match value.char_indices().nth(max_chars) {
        None => value.to_string(),
        Some((end, _)) => format!("{}\n\n[truncated]", &value[..end]),
    }
}

fn truncate_text(value: Option<&str>, max: usize) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    if value.chars().count() <= max {
        return Some(value.to_string());
    }
    let cut: String = value.chars().take(max.saturating_sub(3)).collect();
    Some(format!("{}...", cut.trim_end()))
}

pub fn sanitize_progress_text(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(
        trimmed
            .chars()
            .take(MAX_PROGRESS_TEXT_LENGTH)
            .collect::<String>()
            .trim_end()
            .to_string(),
    )
}

/// First line only, no trailing periods, at most 72 characters, never empty.
pub fn sanitize_commit_message(
    generated: GeneratedCommitMessage,
    conventional_commits: bool,
) -> GeneratedCommitMessage {
    let first_line = generated.subject.trim().lines().next().unwrap_or("").trim();
    let mut subject = first_line.trim_end_matches('.').trim().to_string();
    if conventional_commits {
        // A backstop for models that ignore the lowercase instruction; acronyms and names
        // like GitHub are left alone.
        if let Some((prefix, rest)) = subject.split_once(": ") {
            let type_ok = prefix
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_lowercase())
                && prefix.chars().all(|c| {
                    c.is_ascii_lowercase() || matches!(c, '(' | ')' | '!') || !c.is_ascii()
                });
            let word_len = rest.chars().take_while(char::is_ascii_alphanumeric).count();
            let word = &rest[..word_len];
            let plain_word = word.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && word.chars().skip(1).all(|c| c.is_ascii_lowercase());
            if type_ok && plain_word {
                subject = format!("{prefix}: {}{}", word.to_lowercase(), &rest[word_len..]);
            }
        }
    }
    let cut: String = subject.chars().take(72).collect();
    let cut = cut.trim_end();
    GeneratedCommitMessage {
        subject: if cut.is_empty() {
            "Update project files".to_string()
        } else {
            cut.to_string()
        },
        body: generated.body.trim().to_string(),
        branch: generated.branch,
    }
}

/// Splits a user-written message into subject and body. `None` when it is blank.
pub fn parse_custom_commit_message(raw: &str) -> Option<(String, String)> {
    let normalized = raw.replace("\r\n", "\n");
    let normalized = normalized.trim();
    let (first, rest) = normalized.split_once('\n').unwrap_or((normalized, ""));
    let subject = first.trim();
    (!subject.is_empty()).then(|| (subject.to_string(), rest.trim().to_string()))
}

pub fn summarize_git_action_result(
    commit: &GitRunStackedActionResultCommit,
    push: &GitRunStackedActionResultPush,
    pr: &GitRunStackedActionResultPr,
    short_label: &str,
) -> (String, Option<String>) {
    use GitRunStackedActionResultPrStatus as Pr;
    let short_sha = commit
        .commit_sha
        .as_ref()
        .map(|sha| sha.chars().take(SHORT_SHA_LENGTH).collect::<String>());
    if matches!(pr.status, Pr::Created | Pr::OpenedExisting) {
        let verb = if pr.status == Pr::Created {
            "Created"
        } else {
            "Opened"
        };
        let number = pr.number.map(|n| format!(" #{n}")).unwrap_or_default();
        return (
            format!("{verb} {short_label}{number}"),
            truncate_text(pr.title.as_deref(), TOAST_DESCRIPTION_MAX),
        );
    }
    if push.status == GitRunStackedActionResultPushStatus::Pushed {
        let sha = short_sha.map(|s| format!(" {s}")).unwrap_or_default();
        let branch = push
            .upstream_branch
            .as_ref()
            .or(push.branch.as_ref())
            .map(|b| format!(" to {b}"))
            .unwrap_or_default();
        return (
            format!("Pushed{sha}{branch}"),
            truncate_text(commit.subject.as_deref(), TOAST_DESCRIPTION_MAX),
        );
    }
    if commit.status == GitRunStackedActionResultCommitStatus::Created {
        let title = short_sha
            .map(|s| format!("Committed {s}"))
            .unwrap_or_else(|| "Committed changes".to_string());
        return (
            title,
            truncate_text(commit.subject.as_deref(), TOAST_DESCRIPTION_MAX),
        );
    }
    ("Done".to_string(), None)
}

fn is_commit_action(action: &GitStackedAction) -> bool {
    matches!(
        action,
        GitStackedAction::Commit | GitStackedAction::CommitPush | GitStackedAction::CommitPushPr
    )
}

struct Suggestion {
    subject: String,
    body: String,
    branch: Option<String>,
}

pub struct GitManager {
    git: Git,
    text: Arc<dyn TextGenerator>,
    pull_requests: Arc<dyn PullRequestProvider>,
}

struct Progress<'a> {
    input: &'a GitRunStackedActionInput,
    reporter: Option<&'a dyn ProgressReporter>,
    phase: Mutex<Option<GitActionProgressPhase>>,
}

impl Progress<'_> {
    fn phase(&self, phase: GitActionProgressPhase, label: impl Into<String>) {
        *self.phase.lock().expect("phase lock") = Some(phase.clone());
        if let Some(reporter) = self.reporter {
            reporter.publish(GitActionProgressEvent::PhaseStarted(
                GitActionProgressEventPhaseStarted {
                    action_id: self.input.action_id.clone(),
                    cwd: self.input.cwd.clone(),
                    action: self.input.action.clone(),
                    kind: Default::default(),
                    phase,
                    label: label.into(),
                },
            ));
        }
    }
}

impl GitManager {
    pub fn new(
        git: Git,
        text: Arc<dyn TextGenerator>,
        pull_requests: Arc<dyn PullRequestProvider>,
    ) -> Self {
        Self {
            git,
            text,
            pull_requests,
        }
    }

    async fn suggestion(
        &self,
        cwd: &str,
        branch: Option<&str>,
        commit_message: Option<&str>,
        include_branch: bool,
        file_paths: &[String],
    ) -> ManagerResult<Option<Suggestion>> {
        let custom = parse_custom_commit_message(commit_message.unwrap_or(""));
        let Some(context) = self.git.prepare_commit_context(cwd, file_paths).await? else {
            return Ok(None);
        };
        if let Some((subject, body)) = custom {
            let branch = include_branch.then(|| sanitize_feature_branch_name(&subject));
            return Ok(Some(Suggestion {
                subject,
                body,
                branch,
            }));
        }
        let generated = self
            .text
            .generate_commit_message(CommitMessageRequest {
                cwd: cwd.to_string(),
                branch: branch.map(str::to_string),
                staged_summary: limit_context(
                    &context.staged_summary,
                    STAGED_SUMMARY_CONTEXT_CHARS,
                ),
                staged_patch: limit_context(&context.staged_patch, STAGED_PATCH_CONTEXT_CHARS),
                include_branch,
            })
            .await
            .map_err(|detail| {
                GitManagerError::new("resolveCommitAndBranchSuggestion", cwd, detail)
            })?;
        let generated = sanitize_commit_message(generated, self.text.conventional_commits());
        Ok(Some(Suggestion {
            subject: generated.subject,
            body: generated.body,
            branch: generated.branch,
        }))
    }

    // A detached checkout is identified by its commit; an unborn one has neither.
    async fn start_point(&self, cwd: &str, branch: Option<&str>) -> Option<String> {
        match branch {
            Some(branch) => Some(format!("refs/heads/{branch}")),
            None => self.git.resolve_commit(cwd, "HEAD").await.ok().flatten(),
        }
    }

    async fn feature_branch_step(
        &self,
        input: &GitRunStackedActionInput,
        branch: Option<&str>,
        created: &Mutex<Option<String>>,
    ) -> ManagerResult<(String, Suggestion)> {
        const OP: &str = "runFeatureBranchStep";
        let cwd = input.cwd.as_str();
        let file_paths = input.file_paths.clone().unwrap_or_default();
        let start_point = self.start_point(cwd, branch).await;
        let Some(suggestion) = self
            .suggestion(
                cwd,
                branch,
                input.commit_message.as_deref(),
                true,
                &file_paths,
            )
            .await?
        else {
            return Err(GitManagerError::new(
                OP,
                cwd,
                "Cannot create a feature branch because there are no changes to commit.",
            ));
        };
        let preferred = suggestion
            .branch
            .clone()
            .unwrap_or_else(|| sanitize_feature_branch_name(&suggestion.subject));
        let existing = self.git.list_local_branch_names(cwd).await?;
        let resolved = resolve_auto_feature_branch_name(&existing, Some(&preferred));
        // Another checkout can switch HEAD while the branch name is generated.
        let checked_out = self
            .git
            .current_branch("GitManager.readCurrentBranch", cwd)
            .await?;
        if checked_out.as_deref() != branch
            || self.start_point(cwd, checked_out.as_deref()).await != start_point
        {
            let name = branch.unwrap_or("The starting commit");
            return Err(GitManagerError::new(
                OP,
                cwd,
                format!("{name} is no longer checked out at {cwd}. Nothing was changed."),
            ));
        }
        self.git
            .create_ref(cwd, &resolved, start_point.as_deref())
            .await?;
        let switched = self.git.switch_ref(cwd, &resolved).await;
        // A failing post-checkout hook can leave HEAD on the new branch.
        let on_new_branch = switched.is_ok()
            || self
                .git
                .current_branch("GitManager.readCurrentBranch", cwd)
                .await
                .ok()
                .flatten()
                .as_deref()
                == Some(&resolved);
        if on_new_branch {
            *created.lock().expect("branch lock") = Some(resolved.clone());
        }
        switched?;
        Ok((resolved, suggestion))
    }

    async fn commit_step(
        &self,
        input: &GitRunStackedActionInput,
        progress: &Progress<'_>,
        branch: Option<&str>,
        pre_resolved: Option<Suggestion>,
        expected_branch: Option<String>,
    ) -> ManagerResult<GitRunStackedActionResultCommit> {
        use GitRunStackedActionResultCommitStatus as Status;
        let cwd = input.cwd.as_str();
        let file_paths = input.file_paths.clone().unwrap_or_default();
        let skipped = || GitRunStackedActionResultCommit {
            status: Status::SkippedNoChanges,
            commit_sha: None,
            subject: None,
        };
        let custom = parse_custom_commit_message(input.commit_message.as_deref().unwrap_or(""));
        let suggestion = match (pre_resolved, custom) {
            (Some(suggestion), _) => suggestion,
            (None, Some((subject, body))) => Suggestion {
                subject,
                body,
                branch: None,
            },
            (None, None) => {
                progress.phase(
                    GitActionProgressPhase::Commit,
                    "Generating commit message...",
                );
                match self
                    .suggestion(cwd, branch, None, false, &file_paths)
                    .await?
                {
                    Some(suggestion) => suggestion,
                    None => return Ok(skipped()),
                }
            }
        };
        progress.phase(GitActionProgressPhase::Commit, "Committing...");
        let committed = self
            .git
            .commit(
                cwd,
                &suggestion.subject,
                &suggestion.body,
                CommitOptions {
                    stage: Some(file_paths),
                    expected_branch,
                    ..Default::default()
                },
            )
            .await;
        match committed {
            Ok(result) => Ok(GitRunStackedActionResultCommit {
                status: Status::Created,
                commit_sha: Some(result.commit_sha),
                subject: Some(suggestion.subject),
            }),
            Err(CommitError::NothingToCommit { .. }) => Ok(skipped()),
            Err(CommitError::Git(error)) => Err(error.into()),
        }
    }

    async fn pr_base_branch(&self, cwd: &str, branch: &str) -> ManagerResult<Option<String>> {
        let configured = self
            .git
            .read_config_value(cwd, &format!("branch.{branch}.t3-merge-base-ref"))
            .await?;
        if let Some(reference) = &configured {
            let remotes = self.git.list_remote_names(cwd).await.unwrap_or_default();
            if let Some(name) = reference.strip_prefix("refs/heads/") {
                return Ok(Some(name.to_string()));
            }
            if let Some(remote_ref) = reference.strip_prefix("refs/remotes/") {
                if let Some((_, name)) = crate::git::parse_remote_ref(remote_ref, &remotes) {
                    return Ok(Some(name.to_string()));
                }
            }
        }
        Ok(self.git.default_branch(cwd).await?)
    }

    async fn pr_step(
        &self,
        cwd: &str,
        head_branch: &str,
    ) -> ManagerResult<GitRunStackedActionResultPr> {
        const OP: &str = "runPrStep";
        use GitRunStackedActionResultPrStatus as Status;
        let label = self.pull_requests.short_label();
        let details = self
            .git
            .status_details(cwd, StatusOptions::default())
            .await?;
        // The push sent this branch, so the request must not follow a later checkout.
        if details.branch.as_deref() != Some(head_branch) {
            return Err(GitManagerError::new(
                OP,
                cwd,
                format!("{head_branch} is no longer checked out at {cwd}. No {label} was created."),
            ));
        }
        if !details.has_upstream {
            return Err(GitManagerError::new(
                OP,
                cwd,
                format!("Current branch has not been pushed. Push before creating a {label}."),
            ));
        }
        let remotes = self.git.list_remote_names(cwd).await.unwrap_or_default();
        let remote_head = details
            .upstream_ref
            .as_deref()
            .and_then(|upstream| crate::git::parse_remote_ref(upstream, &remotes))
            .map_or(head_branch, |(_, name)| name)
            .to_string();
        let to_result = |status: Status, pr: PullRequestSummary| GitRunStackedActionResultPr {
            status,
            url: Some(pr.url),
            number: Some(pr.number),
            base_branch: Some(pr.base_branch),
            head_branch: Some(pr.head_branch),
            title: Some(pr.title),
        };
        let provider_error = |detail: String| GitManagerError::new(OP, cwd, detail);
        if let Some(existing) = self
            .pull_requests
            .find_open(cwd, &remote_head)
            .await
            .map_err(provider_error)?
        {
            return Ok(to_result(Status::OpenedExisting, existing));
        }
        let Some(base_branch) = self.pr_base_branch(cwd, head_branch).await? else {
            return Err(GitManagerError::new(
                OP,
                cwd,
                format!("Could not determine the base branch for the {label}."),
            ));
        };
        if base_branch == remote_head {
            return Err(GitManagerError::new(
                "runStackedAction",
                cwd,
                format!("{base_branch} is the base branch. Check out a feature branch to create a {label}."),
            ));
        }
        let base_ref = match self.git.comparison_base_ref(cwd, head_branch).await? {
            Some(reference) => reference,
            None => base_branch.clone(),
        };
        let range = format!("{base_ref}..HEAD");
        let commit_summary = self
            .git
            .stdout(
                OP,
                cwd,
                &["log", "--no-merges", "--format=- %s", "-n", "100", &range],
            )
            .await
            .unwrap_or_default();
        let diff_range = format!("{base_ref}...HEAD");
        let diff_summary = self
            .git
            .stdout(
                OP,
                cwd,
                &["diff", "--stat", "--no-color", "--no-ext-diff", &diff_range],
            )
            .await
            .unwrap_or_default();
        let content = self
            .text
            .generate_pull_request_content(PullRequestContentRequest {
                cwd: cwd.to_string(),
                base_branch: base_branch.clone(),
                head_branch: remote_head.clone(),
                commit_summary: limit_context(&commit_summary, 20_000),
                diff_summary: limit_context(&diff_summary, 20_000),
            })
            .await
            .map_err(provider_error)?;
        let created = self
            .pull_requests
            .create(CreatePullRequest {
                cwd: cwd.to_string(),
                base_branch,
                head_branch: remote_head,
                title: content.title,
                body: content.body,
            })
            .await
            .map_err(provider_error)?;
        Ok(to_result(Status::Created, created))
    }

    async fn completion_toast(
        &self,
        cwd: &str,
        action: &GitStackedAction,
        branch: &GitRunStackedActionResultBranch,
        commit: &GitRunStackedActionResultCommit,
        push: &GitRunStackedActionResultPush,
        pr: &GitRunStackedActionResultPr,
    ) -> GitRunStackedActionResultToast {
        use GitRunStackedActionResultPrStatus as Pr;
        let label = self.pull_requests.short_label();
        let (title, description) = summarize_git_action_result(commit, push, pr, &label);
        let final_status = match action {
            GitStackedAction::Commit => None,
            _ => self
                .git
                .status_details(
                    cwd,
                    StatusOptions {
                        include_divergence: false,
                    },
                )
                .await
                .ok(),
        };
        let on_default = final_status.as_ref().is_some_and(|s| s.is_default_branch);
        let pr_done = matches!(pr.status, Pr::Created | Pr::OpenedExisting);
        let pushed = push.status == GitRunStackedActionResultPushStatus::Pushed;
        let mut open_pr_url = pr.url.clone().filter(|_| pr_done);
        let lookup = matches!(
            action,
            GitStackedAction::CommitPush | GitStackedAction::Push
        ) && pushed
            && branch.status != GitRunStackedActionResultBranchStatus::Created
            && !on_default
            && open_pr_url.is_none();
        if let (true, Some(status)) = (lookup, &final_status) {
            if let (true, Some(head)) = (status.has_upstream, &status.branch) {
                if let Ok(Some(existing)) = self.pull_requests.find_open(cwd, head).await {
                    open_pr_url = Some(existing.url);
                }
            }
        }
        let run_action = |label: String, kind: GitStackedAction| {
            GitRunStackedActionResultToastCta::RunAction(
                GitRunStackedActionResultToastCtaRunAction {
                    kind: Default::default(),
                    label,
                    action: GitRunStackedActionToastRunAction { kind },
                },
            )
        };
        let cta = if *action == GitStackedAction::Commit
            && commit.status == GitRunStackedActionResultCommitStatus::Created
        {
            run_action("Push".to_string(), GitStackedAction::Push)
        } else if let (Some(url), true) = (
            open_pr_url.filter(|_| *action != GitStackedAction::Commit),
            !on_default || pr_done,
        ) {
            GitRunStackedActionResultToastCta::OpenPr(GitRunStackedActionResultToastCtaOpenPr {
                kind: Default::default(),
                label: format!("View {label}"),
                url,
            })
        } else if matches!(
            action,
            GitStackedAction::Push | GitStackedAction::CommitPush
        ) && pushed
            && final_status.is_some()
            && !on_default
        {
            run_action(format!("Create {label}"), GitStackedAction::CreatePr)
        } else {
            GitRunStackedActionResultToastCta::None(GitRunStackedActionResultToastCtaNone {
                kind: Default::default(),
            })
        };
        GitRunStackedActionResultToast {
            title,
            description,
            cta,
        }
    }

    async fn run_action(
        &self,
        input: &GitRunStackedActionInput,
        progress: &Progress<'_>,
        created_branch: &Mutex<Option<String>>,
    ) -> ManagerResult<GitRunStackedActionResult> {
        const OP: &str = "runStackedAction";
        let cwd = input.cwd.as_str();
        let action = &input.action;
        let feature_branch = input.feature_branch.unwrap_or(false);
        let initial = self
            .git
            .status_details(cwd, StatusOptions::default())
            .await?;
        let wants_commit = is_commit_action(action);
        // Creating a request needs the branch on the remote, including commits made since.
        let wants_push = matches!(
            action,
            GitStackedAction::Push | GitStackedAction::CommitPush | GitStackedAction::CommitPushPr
        ) || (*action == GitStackedAction::CreatePr
            && (!initial.has_upstream || initial.ahead_count > 0));
        let wants_pr = matches!(
            action,
            GitStackedAction::CreatePr | GitStackedAction::CommitPushPr
        );
        if feature_branch && !wants_commit {
            return Err(GitManagerError::new(
                OP,
                cwd,
                "Feature-branch checkout is only supported for commit actions.",
            ));
        }
        let mut phases = Vec::new();
        for (wanted, phase) in [
            (feature_branch, GitActionProgressPhase::Branch),
            (wants_commit, GitActionProgressPhase::Commit),
            (wants_push, GitActionProgressPhase::Push),
            (wants_pr, GitActionProgressPhase::Pr),
        ] {
            if wanted {
                phases.push(phase);
            }
        }
        if let Some(reporter) = progress.reporter {
            reporter.publish(GitActionProgressEvent::ActionStarted(
                GitActionProgressEventActionStarted {
                    action_id: input.action_id.clone(),
                    cwd: input.cwd.clone(),
                    action: action.clone(),
                    kind: Default::default(),
                    phases,
                },
            ));
        }
        if !feature_branch && wants_push && initial.branch.is_none() {
            return Err(GitManagerError::new(
                OP,
                cwd,
                "Cannot push from detached HEAD.",
            ));
        }
        if !feature_branch && wants_pr && initial.branch.is_none() {
            return Err(GitManagerError::new(
                OP,
                cwd,
                "Cannot create a pull request from detached HEAD.",
            ));
        }
        if let Some(expected) = &input.expected_branch {
            if initial.branch.as_ref() != Some(expected) {
                return Err(GitManagerError::new(
                    OP,
                    cwd,
                    format!("{expected} is no longer checked out at {cwd}. Nothing was changed."),
                ));
            }
        }
        // A feature branch moves the checkout on purpose; otherwise later steps keep the same branch.
        let step_branch = if feature_branch {
            None
        } else {
            input.expected_branch.clone()
        };

        let mut pre_resolved = None;
        let branch_step = if feature_branch {
            progress.phase(
                GitActionProgressPhase::Branch,
                "Preparing feature branch...",
            );
            let (name, suggestion) = self
                .feature_branch_step(input, initial.branch.as_deref(), created_branch)
                .await?;
            pre_resolved = Some(suggestion);
            GitRunStackedActionResultBranch {
                status: GitRunStackedActionResultBranchStatus::Created,
                name: Some(name),
            }
        } else {
            GitRunStackedActionResultBranch {
                status: GitRunStackedActionResultBranchStatus::SkippedNotRequested,
                name: None,
            }
        };
        let current_branch = branch_step.name.clone().or(initial.branch.clone());

        let commit = if wants_commit {
            *progress.phase.lock().expect("phase lock") = Some(GitActionProgressPhase::Commit);
            self.commit_step(
                input,
                progress,
                current_branch.as_deref(),
                pre_resolved,
                step_branch.clone(),
            )
            .await?
        } else {
            GitRunStackedActionResultCommit {
                status: GitRunStackedActionResultCommitStatus::SkippedNotRequested,
                commit_sha: None,
                subject: None,
            }
        };

        let push = if wants_push {
            progress.phase(GitActionProgressPhase::Push, "Pushing...");
            // The request is opened for the pushed branch, so push it by name.
            let expected_branch = step_branch
                .clone()
                .or_else(|| current_branch.clone().filter(|_| wants_pr));
            let result = self
                .git
                .push_current_branch(
                    cwd,
                    current_branch.as_deref(),
                    PushOptions {
                        expected_branch,
                        remote_name: None,
                    },
                )
                .await?;
            GitRunStackedActionResultPush {
                status: match result.status {
                    PushStatus::Pushed => GitRunStackedActionResultPushStatus::Pushed,
                    PushStatus::SkippedUpToDate => {
                        GitRunStackedActionResultPushStatus::SkippedUpToDate
                    }
                },
                branch: Some(result.branch),
                upstream_branch: result.upstream_branch,
                set_upstream: Some(result.set_upstream),
            }
        } else {
            GitRunStackedActionResultPush {
                status: GitRunStackedActionResultPushStatus::SkippedNotRequested,
                branch: None,
                upstream_branch: None,
                set_upstream: None,
            }
        };

        let pr = if wants_pr {
            progress.phase(
                GitActionProgressPhase::Pr,
                format!("Preparing {}...", self.pull_requests.short_label()),
            );
            let head = current_branch.as_deref().unwrap_or_default();
            self.pr_step(cwd, head).await?
        } else {
            GitRunStackedActionResultPr {
                status: GitRunStackedActionResultPrStatus::SkippedNotRequested,
                url: None,
                number: None,
                base_branch: None,
                head_branch: None,
                title: None,
            }
        };
        let toast = self
            .completion_toast(cwd, action, &branch_step, &commit, &push, &pr)
            .await;
        Ok(GitRunStackedActionResult {
            action: action.clone(),
            branch: branch_step,
            commit,
            push,
            pr,
            toast,
        })
    }

    /// Runs one stacked action. Progress, the final result and any failure go to `reporter`.
    pub async fn run_stacked_action(
        &self,
        input: GitRunStackedActionInput,
        reporter: Option<&dyn ProgressReporter>,
    ) -> ManagerResult<GitRunStackedActionResult> {
        let progress = Progress {
            input: &input,
            reporter,
            phase: Mutex::new(None),
        };
        let created_branch = Mutex::new(None);
        let outcome = self.run_action(&input, &progress, &created_branch).await;
        if let Some(reporter) = reporter {
            let base = (
                input.action_id.clone(),
                input.cwd.clone(),
                input.action.clone(),
            );
            reporter.publish(match &outcome {
                Ok(result) => {
                    GitActionProgressEvent::ActionFinished(GitActionProgressEventActionFinished {
                        action_id: base.0,
                        cwd: base.1,
                        action: base.2,
                        kind: Default::default(),
                        result: result.clone(),
                    })
                }
                Err(error) => {
                    GitActionProgressEvent::ActionFailed(GitActionProgressEventActionFailed {
                        action_id: base.0,
                        cwd: base.1,
                        action: base.2,
                        kind: Default::default(),
                        phase: progress
                            .phase
                            .lock()
                            .expect("phase lock")
                            .as_ref()
                            .map(|phase| match phase {
                                GitActionProgressPhase::Branch => {
                                    GitActionProgressEventActionFailedPhase::Branch
                                }
                                GitActionProgressPhase::Commit => {
                                    GitActionProgressEventActionFailedPhase::Commit
                                }
                                GitActionProgressPhase::Push => {
                                    GitActionProgressEventActionFailedPhase::Push
                                }
                                _ => GitActionProgressEventActionFailedPhase::Pr,
                            }),
                        message: error.detail.clone(),
                        created_branch: created_branch.lock().expect("branch lock").clone(),
                    })
                }
            });
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestRepo;

    struct FakeText;

    #[async_trait::async_trait]
    impl TextGenerator for FakeText {
        fn conventional_commits(&self) -> bool {
            true
        }
        async fn generate_commit_message(
            &self,
            request: CommitMessageRequest,
        ) -> Result<GeneratedCommitMessage, String> {
            assert!(request.staged_summary.contains("work.txt"));
            Ok(GeneratedCommitMessage {
                subject: "feat: Add work file.\nsecond line".into(),
                body: " body ".into(),
                branch: request
                    .include_branch
                    .then(|| "feature/add-work".to_string()),
            })
        }
        async fn generate_pull_request_content(
            &self,
            request: PullRequestContentRequest,
        ) -> Result<PullRequestContent, String> {
            assert!(request.commit_summary.contains("feat: add work file"));
            Ok(PullRequestContent {
                title: "Add work".into(),
                body: "Body".into(),
            })
        }
    }

    #[derive(Default)]
    struct FakeForge {
        created: Mutex<Vec<CreatePullRequest>>,
    }

    #[async_trait::async_trait]
    impl PullRequestProvider for FakeForge {
        async fn find_open(
            &self,
            _cwd: &str,
            head_branch: &str,
        ) -> Result<Option<PullRequestSummary>, String> {
            Ok(self
                .created
                .lock()
                .unwrap()
                .iter()
                .find(|pr| pr.head_branch == head_branch)
                .map(|pr| PullRequestSummary {
                    number: 7,
                    url: "https://forge.test/pr/7".into(),
                    title: pr.title.clone(),
                    base_branch: pr.base_branch.clone(),
                    head_branch: pr.head_branch.clone(),
                }))
        }
        async fn create(&self, request: CreatePullRequest) -> Result<PullRequestSummary, String> {
            let summary = PullRequestSummary {
                number: 7,
                url: "https://forge.test/pr/7".into(),
                title: request.title.clone(),
                base_branch: request.base_branch.clone(),
                head_branch: request.head_branch.clone(),
            };
            self.created.lock().unwrap().push(request);
            Ok(summary)
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<GitActionProgressEvent>>);

    impl ProgressReporter for Recorder {
        fn publish(&self, event: GitActionProgressEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    fn input(repo: &TestRepo, action: GitStackedAction) -> GitRunStackedActionInput {
        GitRunStackedActionInput {
            action_id: "action-1".into(),
            cwd: repo.cwd(),
            action,
            commit_message: None,
            feature_branch: None,
            expected_branch: None,
            file_paths: None,
            thread_id: None,
            project_id: None,
        }
    }

    fn manager(forge: Arc<FakeForge>) -> GitManager {
        GitManager::new(Git::default(), Arc::new(FakeText), forge)
    }

    #[test]
    fn sanitizes_messages() {
        let message = sanitize_commit_message(
            GeneratedCommitMessage {
                subject: "fix(web): Stop the GitHub spinner...\nmore".into(),
                body: " b ".into(),
                branch: None,
            },
            true,
        );
        assert_eq!(
            (message.subject.as_str(), message.body.as_str()),
            ("fix(web): stop the GitHub spinner", "b")
        );
        let kept = sanitize_commit_message(
            GeneratedCommitMessage {
                subject: "fix: API returns 500".into(),
                ..Default::default()
            },
            true,
        );
        assert_eq!(kept.subject, "fix: API returns 500");
        assert_eq!(
            sanitize_commit_message(GeneratedCommitMessage::default(), false).subject,
            "Update project files"
        );
        assert_eq!(
            sanitize_commit_message(
                GeneratedCommitMessage {
                    subject: "x".repeat(100),
                    ..Default::default()
                },
                false
            )
            .subject
            .len(),
            72
        );
        assert_eq!(
            parse_custom_commit_message(" subject \r\n\r\n body\nmore \n"),
            Some(("subject".into(), "body\nmore".into()))
        );
        assert_eq!(parse_custom_commit_message(" \n "), None);
        assert_eq!(sanitize_progress_text("  "), None);
        assert_eq!(
            sanitize_progress_text(&"é".repeat(600))
                .unwrap()
                .chars()
                .count(),
            500
        );
        assert_eq!(truncate_text(Some(&"a".repeat(80)), 72).unwrap().len(), 72);
    }

    #[tokio::test]
    async fn commits_on_a_feature_branch_pushes_and_opens_a_pull_request() {
        let repo = TestRepo::new();
        let _remote = repo.with_origin();
        repo.write("work.txt", "work\n");
        let forge = Arc::new(FakeForge::default());
        let manager = manager(forge.clone());
        let recorder = Recorder::default();
        let mut request = input(&repo, GitStackedAction::CommitPushPr);
        request.feature_branch = Some(true);
        let result = manager
            .run_stacked_action(request, Some(&recorder))
            .await
            .unwrap();
        assert_eq!(result.branch.name.as_deref(), Some("feature/add-work"));
        assert_eq!(
            result.commit.subject.as_deref(),
            Some("feat: add work file")
        );
        assert_eq!(
            result.push.upstream_branch.as_deref(),
            Some("origin/feature/add-work")
        );
        assert_eq!(result.pr.status, GitRunStackedActionResultPrStatus::Created);
        assert_eq!(result.toast.title, "Created PR #7");
        assert!(matches!(
            result.toast.cta,
            GitRunStackedActionResultToastCta::OpenPr(_)
        ));
        let created = forge.created.lock().unwrap();
        assert_eq!(
            (
                created[0].base_branch.as_str(),
                created[0].head_branch.as_str()
            ),
            ("main", "feature/add-work")
        );
        drop(created);
        assert_eq!(
            repo.git(&["log", "-1", "--format=%s|%b"]),
            "feat: add work file|body"
        );
        let events = recorder.0.lock().unwrap();
        let GitActionProgressEvent::ActionStarted(started) = &events[0] else {
            panic!("started first")
        };
        assert_eq!(started.phases.len(), 4);
        assert!(matches!(
            events.last(),
            Some(GitActionProgressEvent::ActionFinished(_))
        ));
        drop(events);

        // Asking again opens the existing request and pushes nothing.
        let again = manager
            .run_stacked_action(input(&repo, GitStackedAction::CreatePr), None)
            .await
            .unwrap();
        assert_eq!(
            again.pr.status,
            GitRunStackedActionResultPrStatus::OpenedExisting
        );
        assert_eq!(
            again.push.status,
            GitRunStackedActionResultPushStatus::SkippedNotRequested
        );
        assert_eq!(again.toast.title, "Opened PR #7");
    }

    #[tokio::test]
    async fn commit_only_uses_the_custom_message_and_offers_a_push() {
        let repo = TestRepo::new();
        repo.write("work.txt", "work\n");
        repo.write("other.txt", "other\n");
        let manager = manager(Arc::new(FakeForge::default()));
        let mut request = input(&repo, GitStackedAction::Commit);
        request.commit_message = Some("Custom subject\n\nCustom body".into());
        request.file_paths = Some(vec!["work.txt".into()]);
        let result = manager.run_stacked_action(request, None).await.unwrap();
        assert_eq!(
            result.commit.status,
            GitRunStackedActionResultCommitStatus::Created
        );
        assert!(result.toast.title.starts_with("Committed "));
        assert_eq!(result.toast.description.as_deref(), Some("Custom subject"));
        let GitRunStackedActionResultToastCta::RunAction(cta) = &result.toast.cta else {
            panic!("push cta")
        };
        assert_eq!(cta.action.kind, GitStackedAction::Push);
        assert_eq!(repo.git(&["status", "--porcelain"]), "?? other.txt");

        let mut nothing = input(&repo, GitStackedAction::Commit);
        nothing.file_paths = Some(vec!["work.txt".into()]);
        let result = manager.run_stacked_action(nothing, None).await.unwrap();
        assert_eq!(
            result.commit.status,
            GitRunStackedActionResultCommitStatus::SkippedNoChanges
        );
        assert_eq!(result.toast.title, "Done");
    }

    #[tokio::test]
    async fn refuses_before_changing_anything() {
        let repo = TestRepo::new();
        let _remote = repo.with_origin();
        repo.write("work.txt", "work\n");
        let manager = manager(Arc::new(FakeForge::default()));
        let recorder = Recorder::default();
        let mut moved = input(&repo, GitStackedAction::CommitPush);
        moved.expected_branch = Some("other".into());
        let error = manager
            .run_stacked_action(moved, Some(&recorder))
            .await
            .unwrap_err();
        assert!(error.detail.ends_with("Nothing was changed."));
        assert!(matches!(
            recorder.0.lock().unwrap().last(),
            Some(GitActionProgressEvent::ActionFailed(_))
        ));
        let mut branch = input(&repo, GitStackedAction::Push);
        branch.feature_branch = Some(true);
        assert_eq!(
            manager
                .run_stacked_action(branch, None)
                .await
                .unwrap_err()
                .detail,
            "Feature-branch checkout is only supported for commit actions."
        );
        // A request from the base branch itself is refused, after the commit and push it asked for.
        let error = manager
            .run_stacked_action(input(&repo, GitStackedAction::CommitPushPr), None)
            .await
            .unwrap_err();
        assert!(error.detail.starts_with("main is the base branch."));
        repo.git(&["checkout", "-q", "--detach"]);
        assert_eq!(
            manager
                .run_stacked_action(input(&repo, GitStackedAction::Push), None)
                .await
                .unwrap_err()
                .detail,
            "Cannot push from detached HEAD."
        );
        assert_eq!(repo.git(&["status", "--porcelain"]), "");
    }
}
