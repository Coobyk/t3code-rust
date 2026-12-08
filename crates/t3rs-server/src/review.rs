//! Review branch commit, diff preview and file-content RPCs.
//!
//! These handlers expose real Git data through the review contract. The first
//! composition implements the main checkout cases directly; upstream's checkpoint-aware
//! import filtering, progressive completion tokens and untracked-file patch synthesis
//! belong to the orchestration/checkpoint layer.

use std::path::Path;

use serde_json::{json, Value};
use t3rs_contracts::{
    ReviewBranchCommitsInput, ReviewDiffFileContentsInput, ReviewDiffPreviewInput,
    ReviewDiffPreviewInputFileSourceKind, ReviewDiffPreviewInputSourceKind,
    ReviewDiffPreviewSourceKind,
};
use t3rs_git::diffs::parse_turn_diff_files_from_numstat;
use t3rs_git::git::{Git, GitOptions};

use crate::rpc::server::{decode_payload, RpcCall, RpcError, RpcReply, RpcRouter};

const DIFF_MAX_BYTES: usize = 2 * 1024 * 1024;
const COMMIT_LIMIT: usize = 200;

fn git_error(error: t3rs_contracts::GitCommandError) -> RpcError {
    RpcError::fail(error)
}

fn stable_hash(text: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

async fn run_git(
    cwd: &str,
    operation: &str,
    args: &[String],
) -> Result<t3rs_git::process::ProcessOutput, RpcError> {
    let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    Git::default()
        .run(
            operation,
            cwd,
            &refs,
            GitOptions::default()
                .timeout(60_000)
                .max_output(DIFF_MAX_BYTES),
        )
        .await
        .map_err(git_error)
}

async fn comparison_base(git: &Git, cwd: &str, explicit: Option<&String>) -> Option<String> {
    if let Some(base) = explicit.filter(|base| !base.trim().is_empty()) {
        return Some(base.clone());
    }
    let branch = git
        .current_branch("Review.comparisonBase.branch", cwd)
        .await
        .ok()
        .flatten()?;
    git.comparison_base_ref(cwd, &branch).await.ok().flatten()
}

async fn branch_commits(input: ReviewBranchCommitsInput) -> Result<RpcReply, RpcError> {
    let git = Git::default();
    let Some(base) = comparison_base(&git, &input.cwd, input.base_ref.as_ref()).await else {
        return RpcReply::value(json!({"commits": [], "truncated": false}));
    };
    let range = format!("{base}..HEAD");
    let output = run_git(
        &input.cwd,
        "Review.getBranchCommits",
        &[
            "log".into(),
            format!("--max-count={}", COMMIT_LIMIT + 1),
            "--format=%H%x00%s%x00%cI".into(),
            range,
        ],
    )
    .await?;
    let mut commits = output
        .stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            Some(json!({
                "sha": fields.next()?,
                "subject": fields.next().unwrap_or(""),
                "committedAt": fields.next().unwrap_or(""),
            }))
        })
        .collect::<Vec<_>>();
    let truncated = commits.len() > COMMIT_LIMIT;
    commits.truncate(COMMIT_LIMIT);
    RpcReply::value(json!({"commits": commits, "truncated": truncated}))
}

fn diff_pathspecs(input: &ReviewDiffPreviewInput) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(file) = &input.file {
        if let Some(previous) = &file.previous_path {
            paths.push(previous.clone());
        }
        paths.push(file.path.clone());
    }
    paths.sort();
    paths.dedup();
    paths
}

fn diff_kind(input: &ReviewDiffPreviewInput) -> ReviewDiffPreviewSourceKind {
    if input.commit_sha.is_some()
        || input
            .file
            .as_ref()
            .is_some_and(|file| file.source_kind == ReviewDiffPreviewInputFileSourceKind::Commit)
    {
        ReviewDiffPreviewSourceKind::Commit
    } else if input.source_kind == Some(ReviewDiffPreviewInputSourceKind::BranchRange)
        || input.file.as_ref().is_some_and(|file| {
            file.source_kind == ReviewDiffPreviewInputFileSourceKind::BranchRange
        })
    {
        ReviewDiffPreviewSourceKind::BranchRange
    } else {
        ReviewDiffPreviewSourceKind::WorkingTree
    }
}

async fn diff_commands(
    input: &ReviewDiffPreviewInput,
) -> Result<
    (
        ReviewDiffPreviewSourceKind,
        Vec<String>,
        Vec<String>,
        Option<String>,
        Option<String>,
    ),
    RpcError,
> {
    let git = Git::default();
    let kind = diff_kind(input);
    let mut diff = vec![
        "-c".into(),
        "diff.relative=false".into(),
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--patch".into(),
    ];
    let mut numstat = vec![
        "-c".into(),
        "diff.relative=false".into(),
        "diff".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
        "--numstat".into(),
        "-z".into(),
    ];
    if input.ignore_whitespace == Some(true) {
        diff.push("-w".into());
        numstat.push("-w".into());
    }
    let mut base_ref = None;
    let mut head_ref = None;
    match kind {
        ReviewDiffPreviewSourceKind::Commit => {
            let commit = input.commit_sha.clone().unwrap_or_else(|| "HEAD".into());
            diff = vec![
                "-c".into(),
                "diff.relative=false".into(),
                "show".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--format=".into(),
                "--patch".into(),
            ];
            numstat = vec![
                "-c".into(),
                "diff.relative=false".into(),
                "show".into(),
                "--no-ext-diff".into(),
                "--no-textconv".into(),
                "--format=".into(),
                "--numstat".into(),
                "-z".into(),
            ];
            if input.ignore_whitespace == Some(true) {
                diff.push("-w".into());
                numstat.push("-w".into());
            }
            diff.push(commit.clone());
            numstat.push(commit);
        }
        ReviewDiffPreviewSourceKind::BranchRange => {
            let base = comparison_base(&git, &input.cwd, input.base_ref.as_ref())
                .await
                .ok_or_else(|| {
                    git_error(t3rs_git::error::git_error(
                        "Review.getDiffPreview",
                        &input.cwd,
                        "Could not resolve a branch comparison base.",
                    ))
                })?;
            base_ref = Some(base.clone());
            head_ref = Some("HEAD".into());
            let range = if input.merge_base.is_some() {
                format!("{base}...HEAD")
            } else {
                format!("{base}..HEAD")
            };
            diff.push(range.clone());
            numstat.push(range);
        }
        ReviewDiffPreviewSourceKind::WorkingTree => {
            diff.push("HEAD".into());
            numstat.push("HEAD".into());
        }
        _ => {}
    }
    let paths = diff_pathspecs(input);
    if !paths.is_empty() {
        diff.push("--".into());
        numstat.push("--".into());
        diff.extend(paths.clone());
        numstat.extend(paths);
    }
    Ok((kind, diff, numstat, base_ref, head_ref))
}

async fn diff_preview(input: ReviewDiffPreviewInput) -> Result<RpcReply, RpcError> {
    let cwd = input.cwd.clone();
    let metadata_only = input.metadata_only == Some(true);
    let (kind, diff_args, numstat_args, base_ref, head_ref) = diff_commands(&input).await?;
    let numstat = run_git(&cwd, "Review.getDiffPreview.numstat", &numstat_args).await?;
    let files = parse_turn_diff_files_from_numstat(&numstat.stdout)
        .into_iter()
        .map(|file| {
            let mut value = json!({
                "path": file.path,
                "previousPath": file.previous_path,
                "additions": file.additions,
                "deletions": file.deletions,
            });
            if file.previous_path.is_some() {
                value["changeType"] = json!(if file.additions + file.deletions == 0 {
                    "rename-pure"
                } else {
                    "rename-changed"
                });
            }
            if input.include_file_fingerprints == Some(true) {
                value["fingerprint"] = json!(stable_hash(&value.to_string()));
            }
            value
        })
        .collect::<Vec<_>>();
    let diff_output = if metadata_only {
        t3rs_git::process::ProcessOutput::default()
    } else {
        run_git(&cwd, "Review.getDiffPreview", &diff_args).await?
    };
    let diff = if metadata_only {
        String::new()
    } else {
        diff_output.stdout
    };
    let diff_hash = stable_hash(&diff);
    let kind_text = match kind {
        ReviewDiffPreviewSourceKind::WorkingTree => "working-tree",
        ReviewDiffPreviewSourceKind::BranchRange => "branch-range",
        ReviewDiffPreviewSourceKind::Commit => "commit",
        _ => "working-tree",
    };
    let title = match kind {
        ReviewDiffPreviewSourceKind::WorkingTree => "Working tree".to_string(),
        ReviewDiffPreviewSourceKind::BranchRange => "Branch changes".to_string(),
        ReviewDiffPreviewSourceKind::Commit => {
            input.commit_sha.clone().unwrap_or_else(|| "Commit".into())
        }
        _ => "Changes".to_string(),
    };
    let mut source = json!({
        "id": kind_text,
        "kind": kind_text,
        "title": title,
        "baseRef": base_ref,
        "headRef": head_ref,
        "mergeBase": if input.merge_base.is_some() { base_ref.clone() } else { None },
        "diff": diff,
        "diffHash": diff_hash,
        "truncated": diff_output.stdout_truncated,
        "files": files,
    });
    if kind == ReviewDiffPreviewSourceKind::Commit {
        source["commitSubject"] = json!(input.commit_sha.unwrap_or_default());
    }
    RpcReply::value(json!({
        "cwd": cwd,
        "generatedAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        "sources": [source],
    }))
}

async fn show_file(cwd: &str, revision: &str, path: &str) -> Result<String, RpcError> {
    let output = Git::default()
        .run(
            "Review.getDiffFileContents.show",
            cwd,
            &["show", &format!("{revision}:{path}")],
            GitOptions::allow_fail()
                .timeout(20_000)
                .max_output(8 * 1024 * 1024),
        )
        .await
        .map_err(git_error)?;
    if output.exit_code != 0 {
        return Ok(String::new());
    }
    Ok(output.stdout)
}

async fn file_contents(input: ReviewDiffFileContentsInput) -> Result<RpcReply, RpcError> {
    let git = Git::default();
    let (old_contents, new_contents) = match input.source_kind {
        ReviewDiffPreviewSourceKind::WorkingTree => {
            let old = show_file(&input.cwd, "HEAD", &input.old_path).await?;
            let new = if input.change_type == t3rs_contracts::ReviewDiffChangeType::Deleted {
                String::new()
            } else {
                std::fs::read_to_string(Path::new(&input.cwd).join(&input.new_path))
                    .unwrap_or_default()
            };
            (old, new)
        }
        ReviewDiffPreviewSourceKind::BranchRange => {
            let base = comparison_base(&git, &input.cwd, input.base_ref.as_ref())
                .await
                .unwrap_or_else(|| "HEAD".into());
            let head = input.head_ref.clone().unwrap_or_else(|| "HEAD".into());
            (
                show_file(&input.cwd, &base, &input.old_path).await?,
                show_file(&input.cwd, &head, &input.new_path).await?,
            )
        }
        ReviewDiffPreviewSourceKind::Commit => {
            let commit = input.head_ref.clone().unwrap_or_else(|| "HEAD".into());
            (
                show_file(&input.cwd, &format!("{commit}^"), &input.old_path).await?,
                show_file(&input.cwd, &commit, &input.new_path).await?,
            )
        }
        _ => (String::new(), String::new()),
    };
    RpcReply::value(json!({
        "oldContents": old_contents,
        "newContents": new_contents,
    }))
}

/// Registers review methods.
pub fn register(router: &mut RpcRouter<()>) {
    macro_rules! unary {
        ($name:literal, $input:ty, $handler:expr) => {
            router
                .register($name, |_call: RpcCall<()>, payload: Value| async move {
                    let input = decode_payload::<$input>(payload)?;
                    $handler(input).await
                })
                .expect(concat!($name, " is a declared RPC"));
        };
    }
    unary!(
        "review.getBranchCommits",
        ReviewBranchCommitsInput,
        branch_commits
    );
    unary!(
        "review.getDiffPreview",
        ReviewDiffPreviewInput,
        diff_preview
    );
    unary!(
        "review.getDiffFileContents",
        ReviewDiffFileContentsInput,
        file_contents
    );
}
