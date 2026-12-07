//! The Git driver: repository detection, status, refs, branches and worktrees.
//!
//! Ports the local-repository half of upstream `GitVcsDriverCore.ts`. Every
//! command goes through [`ProcessRunner`], so tests can substitute a fake.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use t3rs_contracts::{GitCommandError, GitCommandErrorReason, VcsError};

use crate::error::{
    checkout_failure_detail, classify_git_failure, git_error, git_error_from_vcs,
    git_failure_detail, is_missing_cwd_error, is_missing_worktree_stderr, is_non_repository_stderr,
    is_unborn_head_stderr, GitResult,
};
use crate::process::{
    EnvOverrides, OutputMode, ProcessInput, ProcessOutput, ProcessRunner, SystemProcessRunner,
    WORKSPACE_GIT_HARDENED_CONFIG_ARGS,
};

pub const WORKSPACE_FILES_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
pub const REVIEW_METADATA_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const WORKTREE_REMOVE_TIMEOUT_MS: u64 = 120_000;
const CHECK_IGNORE_MAX_STDIN_BYTES: usize = 256 * 1024;

/// Options for one Git invocation.
#[derive(Clone, Default)]
pub struct GitOptions {
    pub stdin: Option<Vec<u8>>,
    pub env: EnvOverrides,
    pub allow_non_zero_exit: bool,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub output_mode: OutputMode,
    pub append_truncation_marker: bool,
    pub fallback_error_detail: Option<String>,
}

impl GitOptions {
    pub fn allow_fail() -> Self {
        Self {
            allow_non_zero_exit: true,
            ..Self::default()
        }
    }
    pub fn timeout(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }
    pub fn detail(mut self, detail: &str) -> Self {
        self.fallback_error_detail = Some(detail.to_string());
        self
    }
    pub fn env(mut self, env: EnvOverrides) -> Self {
        self.env = env;
        self
    }
    pub fn stdin(mut self, stdin: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }
    pub fn max_output(mut self, bytes: usize) -> Self {
        self.max_output_bytes = Some(bytes);
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryIdentity {
    pub root_path: String,
    pub metadata_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRemote {
    pub name: String,
    pub url: String,
    pub push_url: Option<String>,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkspaceFiles {
    pub paths: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileStat {
    pub path: String,
    pub insertions: u64,
    pub deletions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkingTree {
    pub root_path: Option<String>,
    pub files: Vec<FileStat>,
    pub insertions: u64,
    pub deletions: u64,
}

/// Local and upstream state of a checkout.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StatusDetails {
    pub is_repo: bool,
    pub has_origin_remote: bool,
    pub is_default_branch: bool,
    pub branch: Option<String>,
    pub upstream_ref: Option<String>,
    pub has_working_tree_changes: bool,
    pub working_tree: WorkingTree,
    pub has_upstream: bool,
    pub ahead_count: u64,
    pub behind_count: u64,
    pub ahead_of_default_count: u64,
    pub head_oid: Option<String>,
    pub is_unborn_head: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusOptions {
    pub include_divergence: bool,
}

impl Default for StatusOptions {
    fn default() -> Self {
        Self {
            include_divergence: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitRef {
    pub name: String,
    pub is_remote: bool,
    pub remote_name: Option<String>,
    pub upstream_ref: Option<String>,
    pub current: bool,
    pub is_default: bool,
    pub worktree_path: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ListRefsInput {
    pub cwd: String,
    pub query: Option<String>,
    pub cursor: Option<usize>,
    pub limit: Option<usize>,
    /// `None` lists local and remote refs.
    pub remote: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListRefsResult {
    pub refs: Vec<GitRef>,
    pub is_repo: bool,
    pub has_primary_remote: bool,
    pub next_cursor: Option<usize>,
    pub total_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct CreateWorktreeInput {
    pub cwd: String,
    /// The ref to check out, or the start point when `new_ref_name` is set.
    pub ref_name: String,
    pub new_ref_name: Option<String>,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: String,
    pub ref_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorktreeEntry {
    pub path: String,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub bare: bool,
    pub detached: bool,
    pub locked: bool,
    pub prunable: bool,
}

/// Runs Git commands. Cheap to clone.
#[derive(Clone)]
pub struct Git {
    runner: Arc<dyn ProcessRunner>,
}

impl Default for Git {
    fn default() -> Self {
        Self::new(Arc::new(SystemProcessRunner::new()))
    }
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

pub(crate) fn chomp(value: &str) -> &str {
    value.strip_suffix('\n').unwrap_or(value)
}

pub fn trim_ascii(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_ascii_whitespace())
}

/// The branch a full `refs/heads/` ref names, if it names one.
pub fn branch_name_from_head_ref(value: &str) -> Option<&str> {
    trim_ascii(value)
        .strip_prefix("refs/heads/")
        .filter(|name| !name.is_empty())
}

pub fn parse_branch_ab(value: &str) -> (u64, u64) {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    match re(&PATTERN, r"^\+(\d+)\s+-(\d+)$").captures(value) {
        Some(c) => (c[1].parse().unwrap_or(0), c[2].parse().unwrap_or(0)),
        None => (0, 0),
    }
}

/// The path of a `status --porcelain=2 -z` record.
pub fn parse_porcelain_path(record: &str) -> Option<&str> {
    let fields_before_path = match record.as_bytes().first()? {
        b'1' => 8,
        b'2' => 9,
        b'u' => 10,
        b'?' | b'!' => 1,
        _ => return None,
    };
    let mut rest = record;
    for _ in 0..fields_before_path {
        rest = &rest[rest.find(' ')? + 1..];
    }
    (!rest.is_empty()).then_some(rest)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumstatEntry {
    pub path: String,
    pub previous_path: Option<String>,
    pub additions: u64,
    pub deletions: u64,
    pub binary: bool,
}

/// Parses `--numstat -z` output, including the three-record rename form.
pub fn parse_numstat_z(stdout: &str) -> Vec<NumstatEntry> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = re(&PATTERN, r"^(\d+|-)\t(\d+|-)\t");
    let records: Vec<&str> = stdout.split('\0').collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        index += 1;
        let Some(counts) = pattern.captures(record) else {
            continue;
        };
        let mut path = &record[counts[0].len()..];
        let mut previous_path = None;
        if path.is_empty() {
            previous_path = records.get(index).map(|p| p.to_string());
            path = records.get(index + 1).copied().unwrap_or("");
            index += 2;
        }
        if path.is_empty() {
            continue;
        }
        out.push(NumstatEntry {
            path: path.to_string(),
            previous_path,
            additions: counts[1].parse().unwrap_or(0),
            deletions: counts[2].parse().unwrap_or(0),
            binary: &counts[1] == "-",
        });
    }
    out
}

/// Parses `git remote -v` into fetch and push URLs per remote.
pub fn parse_remote_verbose(stdout: &str) -> BTreeMap<String, (Option<String>, Option<String>)> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    // Git uses a tab before the URL and one space before the direction; both can occur in URLs.
    // Partial clones append the promisor filter, e.g. `(fetch) [blob:none]`.
    let pattern = re(
        &PATTERN,
        r"^([^\t]+)\t(.+) \((fetch|push)\)(?:\s+\[[^\]]+\])?$",
    );
    let mut remotes: BTreeMap<String, (Option<String>, Option<String>)> = BTreeMap::new();
    for line in stdout.lines() {
        let Some(c) = pattern.captures(line.trim_end_matches('\r')) else {
            continue;
        };
        let entry = remotes.entry(c[1].to_string()).or_default();
        if &c[3] == "fetch" {
            entry.0 = Some(c[2].to_string());
        } else {
            entry.1 = Some(c[2].to_string());
        }
    }
    remotes
}

pub fn sanitize_remote_name(value: &str) -> String {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let replaced = re(&PATTERN, r"[^A-Za-z0-9._-]+").replace_all(value.trim(), "-");
    let sanitized = replaced.trim_matches('-');
    if sanitized.is_empty() {
        "fork".to_string()
    } else {
        sanitized.to_string()
    }
}

/// Splits `remote/branch` using the longest configured remote name that prefixes it.
pub fn parse_remote_ref<'a>(value: &'a str, remote_names: &[String]) -> Option<(&'a str, &'a str)> {
    let mut names: Vec<&String> = remote_names.iter().collect();
    names.sort_by_key(|name| std::cmp::Reverse(name.len()));
    for name in names {
        if let Some(branch) = value
            .strip_prefix(name.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
        {
            if !branch.is_empty() {
                return Some((&value[..name.len()], branch));
            }
        }
    }
    None
}

pub fn parse_worktree_list(stdout: &str) -> Vec<WorktreeEntry> {
    let mut out = Vec::new();
    let mut current: Option<WorktreeEntry> = None;
    for record in stdout.split('\0') {
        if record.is_empty() {
            out.extend(current.take());
            continue;
        }
        let (key, value) = record.split_once(' ').unwrap_or((record, ""));
        if key == "worktree" {
            out.extend(current.take());
            current = Some(WorktreeEntry {
                path: value.to_string(),
                ..Default::default()
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        match key {
            "HEAD" => entry.head = Some(value.to_string()),
            "branch" => entry.branch = branch_name_from_head_ref(value).map(str::to_string),
            "bare" => entry.bare = true,
            "detached" => entry.detached = true,
            "locked" => entry.locked = true,
            "prunable" => entry.prunable = true,
            _ => {}
        }
    }
    out.extend(current);
    out
}

fn split_nul_paths(output: &ProcessOutput) -> Vec<String> {
    let mut parts: Vec<&str> = output.stdout.split('\0').collect();
    // A truncated stream ends inside a path; the marker and the cut path are not paths.
    if output.stdout_truncated {
        parts.pop();
    }
    parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

fn chunk_for_check_ignore(paths: &[String]) -> Vec<Vec<&String>> {
    let mut chunks = Vec::new();
    let mut chunk = Vec::new();
    let mut bytes = 0;
    for path in paths {
        let size = path.len() + 1;
        if !chunk.is_empty() && bytes + size > CHECK_IGNORE_MAX_STDIN_BYTES {
            chunks.push(std::mem::take(&mut chunk));
            bytes = 0;
        }
        chunk.push(path);
        bytes += size;
    }
    if !chunk.is_empty() {
        chunks.push(chunk);
    }
    chunks
}

fn reject_dash(operation: &str, cwd: &str, name: &str) -> GitResult<()> {
    if name.starts_with('-') {
        return Err(git_error(
            operation,
            cwd,
            "Ref names cannot start with '-'.",
        ));
    }
    Ok(())
}

impl Git {
    pub fn new(runner: Arc<dyn ProcessRunner>) -> Self {
        Self { runner }
    }

    pub fn runner(&self) -> &Arc<dyn ProcessRunner> {
        &self.runner
    }

    /// Runs Git and returns the process-level result or error unchanged.
    pub async fn execute(
        &self,
        operation: &str,
        cwd: &str,
        args: &[&str],
        options: GitOptions,
    ) -> Result<ProcessOutput, VcsError> {
        self.runner
            .run(ProcessInput {
                operation: operation.to_string(),
                command: "git".to_string(),
                args: args.iter().map(|a| a.to_string()).collect(),
                cwd: cwd.to_string(),
                stdin: options.stdin,
                env: options.env,
                allow_non_zero_exit: options.allow_non_zero_exit,
                timeout_ms: options.timeout_ms,
                max_output_bytes: options.max_output_bytes,
                output_mode: options.output_mode,
                append_truncation_marker: options.append_truncation_marker,
                ..Default::default()
            })
            .await
    }

    /// Runs Git, turning a non-zero exit into a classified [`GitCommandError`].
    pub async fn run(
        &self,
        operation: &str,
        cwd: &str,
        args: &[&str],
        options: GitOptions,
    ) -> GitResult<ProcessOutput> {
        let allow = options.allow_non_zero_exit;
        let fallback = options.fallback_error_detail.clone();
        let result = self
            .execute(
                operation,
                cwd,
                args,
                GitOptions {
                    allow_non_zero_exit: true,
                    ..options
                },
            )
            .await
            .map_err(|error| git_error_from_vcs(operation, cwd, args.len(), &error))?;
        if allow || result.exit_code == 0 {
            return Ok(result);
        }
        let reason = classify_git_failure(&result.stderr);
        Err(GitCommandError {
            argument_count: Some(args.len() as f64),
            exit_code: Some(result.exit_code as f64),
            stdout_length: Some(result.stdout.len() as f64),
            stderr_length: Some(result.stderr.len() as f64),
            detail: fallback.unwrap_or_else(|| git_failure_detail(reason.as_ref()).to_string()),
            reason,
            ..git_error(operation, cwd, "")
        })
    }

    pub async fn stdout(&self, operation: &str, cwd: &str, args: &[&str]) -> GitResult<String> {
        Ok(self
            .run(operation, cwd, args, GitOptions::default())
            .await?
            .stdout)
    }

    /// Stdout with one trailing newline removed, or `None` on a non-zero exit.
    pub async fn try_line(
        &self,
        operation: &str,
        cwd: &str,
        args: &[&str],
    ) -> GitResult<Option<String>> {
        let result = self
            .run(operation, cwd, args, GitOptions::allow_fail())
            .await?;
        Ok((result.exit_code == 0).then(|| chomp(&result.stdout).to_string()))
    }

    /// Finds the repository containing `cwd`, or `None` outside a work tree.
    pub async fn detect_repository(&self, cwd: &str) -> GitResult<Option<RepositoryIdentity>> {
        const OP: &str = "GitVcsDriver.detectRepository";
        // One spawn answers all three; outside a work tree it exits non-zero or prints "false".
        let result = self
            .run(
                OP,
                cwd,
                &[
                    "rev-parse",
                    "--is-inside-work-tree",
                    "--show-toplevel",
                    "--git-common-dir",
                ],
                GitOptions::allow_fail()
                    .timeout(5_000)
                    .max_output(16_384)
                    .env(vec![("LC_ALL".into(), Some("C".into()))]),
            )
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) if is_missing_cwd_error(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        if result.exit_code != 0 {
            // Git before 2.38 answers "false" for a bare repo, then fails on --show-toplevel.
            // Match line prefixes only: a path inside a diagnostic may contain the same words.
            let stderr_says_no = result.stderr.lines().any(|line| {
                line.starts_with("fatal: not a git repository")
                    || line.starts_with("fatal: cannot use bare repository")
                    || line.starts_with("fatal: this operation must be run in a work tree")
            });
            if result.stdout.starts_with("false") || stderr_says_no || !Path::new(cwd).exists() {
                return Ok(None);
            }
            let mut error = git_error(OP, cwd, trim_ascii(&result.stderr).to_string());
            if error.detail.is_empty() {
                error.detail = "git rev-parse failed".to_string();
            }
            error.exit_code = Some(result.exit_code as f64);
            return Err(error);
        }
        let stdout = chomp(&result.stdout);
        let lines: Vec<&str> = stdout.split('\n').collect();
        if lines.first().map(|l| l.trim()) != Some("true") {
            return Ok(None);
        }
        // A newline inside a path breaks the line framing; ask for each path on its own.
        if lines.len() != 3 {
            let root = self
                .stdout(OP, cwd, &["rev-parse", "--show-toplevel"])
                .await?;
            let common = self
                .try_line(OP, cwd, &["rev-parse", "--git-common-dir"])
                .await
                .ok()
                .flatten();
            return Ok(Some(RepositoryIdentity {
                root_path: chomp(&root).to_string(),
                metadata_path: common.filter(|c| !c.is_empty()),
            }));
        }
        Ok(Some(RepositoryIdentity {
            root_path: lines[1].to_string(),
            metadata_path: Some(lines[2].to_string()).filter(|c| !c.is_empty()),
        }))
    }

    pub async fn is_inside_work_tree(&self, cwd: &str) -> GitResult<bool> {
        Ok(self.detect_repository(cwd).await?.is_some())
    }

    pub async fn init_repository(&self, cwd: &str) -> GitResult<()> {
        self.run(
            "GitVcsDriver.initRepository",
            cwd,
            &["init"],
            GitOptions::default().timeout(10_000).max_output(64 * 1024),
        )
        .await
        .map(drop)
    }

    /// Tracked and untracked, non-ignored files, relative to `cwd`.
    pub async fn list_workspace_files(&self, cwd: &str) -> GitResult<WorkspaceFiles> {
        const OP: &str = "GitVcsDriver.listWorkspaceFiles";
        let mut args: Vec<&str> = WORKSPACE_GIT_HARDENED_CONFIG_ARGS.to_vec();
        args.extend([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ]);
        let result = self
            .run(
                OP,
                cwd,
                &args,
                GitOptions::allow_fail()
                    .timeout(20_000)
                    .max_output(WORKSPACE_FILES_MAX_OUTPUT_BYTES),
            )
            .await?;
        if result.exit_code != 0 {
            let mut error = git_error(OP, cwd, "git ls-files failed");
            error.exit_code = Some(result.exit_code as f64);
            error.reason = classify_git_failure(&result.stderr);
            return Err(error);
        }
        Ok(WorkspaceFiles {
            paths: split_nul_paths(&result),
            truncated: result.stdout_truncated,
        })
    }

    pub async fn list_remotes(&self, cwd: &str) -> GitResult<Vec<GitRemote>> {
        let result = self
            .run(
                "GitVcsDriver.listRemotes",
                cwd,
                &["remote", "-v"],
                GitOptions::default()
                    .timeout(5_000)
                    .max_output(64 * 1024)
                    .detail("git remote -v failed"),
            )
            .await?;
        Ok(parse_remote_verbose(&result.stdout)
            .into_iter()
            .filter_map(|(name, (url, push_url))| {
                Some(GitRemote {
                    is_primary: name == "origin",
                    name,
                    url: url?,
                    push_url,
                })
            })
            .collect())
    }

    pub async fn list_remote_names(&self, cwd: &str) -> GitResult<Vec<String>> {
        let stdout = self
            .stdout("GitVcsDriver.listRemoteNames", cwd, &["remote"])
            .await?;
        Ok(stdout
            .lines()
            .map(trim_ascii)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Drops the paths Git ignores, keeping the input order.
    pub async fn filter_ignored_paths(
        &self,
        cwd: &str,
        relative_paths: Vec<String>,
    ) -> GitResult<Vec<String>> {
        const OP: &str = "GitVcsDriver.filterIgnoredPaths";
        if relative_paths.is_empty() {
            return Ok(relative_paths);
        }
        // ./ avoids leading : pathspec magic; check-ignore rejects --literal-pathspecs.
        let prefixed: Vec<String> = relative_paths.iter().map(|p| format!("./{p}")).collect();
        let mut ignored: HashSet<String> = HashSet::new();
        let mut args: Vec<&str> = WORKSPACE_GIT_HARDENED_CONFIG_ARGS.to_vec();
        args.extend(["check-ignore", "--no-index", "-z", "--stdin"]);
        for chunk in chunk_for_check_ignore(&prefixed) {
            let mut stdin = String::new();
            for path in chunk {
                stdin.push_str(path);
                stdin.push('\0');
            }
            let result = self
                .run(
                    OP,
                    cwd,
                    &args,
                    GitOptions::allow_fail()
                        .stdin(stdin)
                        .timeout(20_000)
                        .max_output(WORKSPACE_FILES_MAX_OUTPUT_BYTES),
                )
                .await?;
            if result.exit_code != 0 && result.exit_code != 1 {
                let mut error = git_error(OP, cwd, "git check-ignore failed");
                error.exit_code = Some(result.exit_code as f64);
                return Err(error);
            }
            for path in split_nul_paths(&result) {
                ignored.insert(path[2.min(path.len())..].to_string());
            }
        }
        if ignored.is_empty() {
            return Ok(relative_paths);
        }
        Ok(relative_paths
            .into_iter()
            .filter(|p| !ignored.contains(p))
            .collect())
    }

    pub async fn read_config_value(&self, cwd: &str, key: &str) -> GitResult<Option<String>> {
        let line = self
            .try_line(
                "GitVcsDriver.readConfigValue",
                cwd,
                &["config", "--get", key],
            )
            .await?;
        Ok(line
            .map(|l| trim_ascii(&l).to_string())
            .filter(|l| !l.is_empty()))
    }

    /// Writes a config value, retrying while another Git process holds the config lock.
    pub async fn write_config_value(&self, cwd: &str, key: &str, value: &str) -> GitResult<()> {
        let mut attempt = 0;
        loop {
            match self
                .run(
                    "GitVcsDriver.writeConfigValue",
                    cwd,
                    &["config", key, value],
                    GitOptions::default(),
                )
                .await
            {
                Err(error)
                    if error.reason == Some(GitCommandErrorReason::ConfigLocked) && attempt < 5 =>
                {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(50 * attempt)).await;
                }
                other => return other.map(drop),
            }
        }
    }

    pub async fn resolve_git_common_dir(&self, cwd: &str) -> GitResult<String> {
        let stdout = self
            .stdout(
                "GitVcsDriver.resolveGitCommonDir",
                cwd,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .await?;
        let dir = chomp(&stdout).to_string();
        Ok(tokio::fs::canonicalize(&dir)
            .await
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or(dir))
    }

    pub async fn worktree_root(&self, cwd: &str) -> GitResult<String> {
        let stdout = self
            .stdout(
                "GitVcsDriver.readWorktreeRoot",
                cwd,
                &["rev-parse", "--show-toplevel"],
            )
            .await?;
        Ok(chomp(&stdout).to_string())
    }

    /// The checked-out branch, or `None` on a detached HEAD.
    pub async fn current_branch(&self, operation: &str, cwd: &str) -> GitResult<Option<String>> {
        let result = self
            .run(
                operation,
                cwd,
                &["symbolic-ref", "--quiet", "HEAD"],
                GitOptions::allow_fail(),
            )
            .await?;
        if result.exit_code != 0 {
            if is_non_repository_stderr(&result.stderr) {
                let mut error = git_error(operation, cwd, git_failure_detail(None));
                error.reason = Some(GitCommandErrorReason::NotARepository);
                return Err(error);
            }
            return Ok(None);
        }
        Ok(branch_name_from_head_ref(&result.stdout).map(str::to_string))
    }

    pub async fn resolve_commit(&self, cwd: &str, revision: &str) -> GitResult<Option<String>> {
        let spec = format!("{revision}^{{commit}}");
        let line = self
            .try_line(
                "GitVcsDriver.resolveCommit",
                cwd,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &spec,
                ],
            )
            .await?;
        Ok(line.filter(|l| !l.is_empty()))
    }

    pub async fn branch_exists(&self, cwd: &str, branch: &str) -> GitResult<bool> {
        let reference = format!("refs/heads/{branch}");
        let result = self
            .run(
                "GitVcsDriver.branchExists",
                cwd,
                &["show-ref", "--verify", "--quiet", &reference],
                GitOptions::allow_fail().timeout(5_000),
            )
            .await?;
        Ok(result.exit_code == 0)
    }

    pub async fn remote_branch_exists(
        &self,
        cwd: &str,
        remote: &str,
        branch: &str,
    ) -> GitResult<bool> {
        let reference = format!("refs/remotes/{remote}/{branch}");
        let result = self
            .run(
                "GitVcsDriver.remoteBranchExists",
                cwd,
                &["show-ref", "--verify", "--quiet", &reference],
                GitOptions::allow_fail().timeout(5_000),
            )
            .await?;
        Ok(result.exit_code == 0)
    }

    /// `desired`, or `desired-2`, `desired-3`, ... when that branch exists.
    pub async fn resolve_available_branch_name(
        &self,
        cwd: &str,
        desired: &str,
    ) -> GitResult<String> {
        if !self.branch_exists(cwd, desired).await? {
            return Ok(desired.to_string());
        }
        for suffix in 2..=100 {
            let candidate = format!("{desired}-{suffix}");
            if !self.branch_exists(cwd, &candidate).await? {
                return Ok(candidate);
            }
        }
        Err(git_error(
            "GitVcsDriver.renameBranch",
            cwd,
            format!("Could not find an available branch name for '{desired}'."),
        ))
    }

    /// The remote to treat as primary: `origin`, else the only or first remote.
    pub async fn primary_remote_name(&self, cwd: &str) -> GitResult<Option<String>> {
        let names = self.list_remote_names(cwd).await?;
        if names.iter().any(|n| n == "origin") {
            return Ok(Some("origin".to_string()));
        }
        Ok(names.into_iter().next())
    }

    /// The primary remote's default branch, from its `HEAD` symref.
    pub async fn primary_default_branch(&self, cwd: &str) -> GitResult<Option<String>> {
        let Some(remote) = self.primary_remote_name(cwd).await? else {
            return Ok(None);
        };
        let reference = format!("refs/remotes/{remote}/HEAD");
        let Some(head) = self
            .try_line(
                "GitVcsDriver.resolveDefaultBranchName",
                cwd,
                &["symbolic-ref", "--quiet", &reference],
            )
            .await?
        else {
            return Ok(None);
        };
        let prefix = format!("refs/remotes/{remote}/");
        Ok(trim_ascii(&head)
            .strip_prefix(&prefix)
            .filter(|name| !name.is_empty() && *name != "HEAD")
            .map(str::to_string))
    }

    /// The default branch: the remote's, else `init.defaultBranch`, `main` or `master` if present.
    pub async fn default_branch(&self, cwd: &str) -> GitResult<Option<String>> {
        if let Some(branch) = self.primary_default_branch(cwd).await? {
            return Ok(Some(branch));
        }
        let configured = self
            .read_config_value(cwd, "init.defaultBranch")
            .await
            .ok()
            .flatten();
        for candidate in configured
            .iter()
            .map(String::as_str)
            .chain(["main", "master"])
        {
            if self.branch_exists(cwd, candidate).await? {
                return Ok(Some(candidate.to_string()));
            }
        }
        Ok(None)
    }

    /// The ref to compare a branch without an upstream against.
    pub async fn comparison_base_ref(&self, cwd: &str, branch: &str) -> GitResult<Option<String>> {
        let remote = self.primary_remote_name(cwd).await?;
        let default_branch = self.default_branch(cwd).await?;
        let mut candidates: Vec<String> = Vec::new();
        if let (Some(remote), Some(default)) = (&remote, &default_branch) {
            candidates.push(format!("{remote}/{default}"));
        }
        for name in default_branch
            .iter()
            .map(String::as_str)
            .chain(["main", "master"])
        {
            if name != branch && !candidates.iter().any(|c| c == name) {
                candidates.push(name.to_string());
            }
        }
        for candidate in candidates {
            if candidate != branch && self.resolve_commit(cwd, &candidate).await?.is_some() {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }

    pub async fn ahead_count_against_base(&self, cwd: &str, branch: &str) -> GitResult<u64> {
        let Some(base) = self.comparison_base_ref(cwd, branch).await? else {
            return Ok(0);
        };
        let range = format!("{base}..refs/heads/{branch}");
        let line = self
            .try_line(
                "GitVcsDriver.computeAheadCountAgainstBase",
                cwd,
                &["rev-list", "--count", &range],
            )
            .await?;
        Ok(line.and_then(|l| l.trim().parse().ok()).unwrap_or(0))
    }

    async fn empty_tree_hash(&self, cwd: &str) -> GitResult<String> {
        let result = self
            .run(
                "GitVcsDriver.readEmptyTreeHash",
                cwd,
                &["hash-object", "-t", "tree", "--stdin"],
                GitOptions::default().stdin(Vec::new()),
            )
            .await?;
        Ok(chomp(&result.stdout).to_string())
    }

    /// Reads branch, upstream divergence and per-file working tree totals.
    pub async fn status_details(
        &self,
        cwd: &str,
        options: StatusOptions,
    ) -> GitResult<StatusDetails> {
        const OP: &str = "GitVcsDriver.statusDetails.status";
        let hidden = self
            .read_config_value(cwd, "status.showUntrackedFiles")
            .await
            .ok()
            .flatten()
            .is_some_and(|v| {
                !["normal", "all", "true", "yes", "on", "1"].contains(&v.to_lowercase().as_str())
            });
        let paths = match self
            .run(
                "GitVcsDriver.statusDetails.indexPath",
                cwd,
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "index",
                    "--show-toplevel",
                ],
                GitOptions::allow_fail(),
            )
            .await
        {
            Ok(paths) => paths,
            Err(error) if is_missing_cwd_error(&error) => return Ok(StatusDetails::default()),
            Err(error) => return Err(error),
        };
        if paths.exit_code != 0 && is_non_repository_stderr(&paths.stderr) {
            return Ok(StatusDetails::default());
        }
        let fields: Vec<&str> = chomp(&paths.stdout).split('\n').collect();
        let (index_path, root) = if paths.exit_code == 0 && fields.len() == 2 {
            (Some(fields[0].to_string()), Some(fields[1].to_string()))
        } else {
            (None, None)
        };
        if let Some(index_path) = &index_path {
            if Path::new(&format!("{index_path}.lock")).exists() {
                return Err(git_error(
                    "GitVcsDriver.statusDetails.indexPath",
                    cwd,
                    "Git index is locked. Status will resume when the index lock is removed.",
                ));
            }
        }

        let mut status_args: Vec<&str> = WORKSPACE_GIT_HARDENED_CONFIG_ARGS.to_vec();
        status_args.extend(["status", "--porcelain=2", "--branch", "-z"]);
        if hidden {
            status_args.push("--untracked-files=normal");
        }
        if !options.include_divergence {
            status_args.push("--no-ahead-behind");
        }
        let read_status = self.run(
            OP,
            cwd,
            &status_args,
            GitOptions::allow_fail().max_output(REVIEW_METADATA_MAX_OUTPUT_BYTES),
        );
        let read_numstat = async {
            let numstat = |reference: String| async move {
                let mut args: Vec<&str> = WORKSPACE_GIT_HARDENED_CONFIG_ARGS.to_vec();
                args.extend(["diff-index", "-M", "--numstat", "-z", &reference, "--"]);
                self.run(
                    "GitVcsDriver.statusDetails.numstat",
                    cwd,
                    &args,
                    GitOptions::allow_fail().max_output(REVIEW_METADATA_MAX_OUTPUT_BYTES),
                )
                .await
            };
            let mut result = numstat("HEAD".to_string()).await?;
            if result.exit_code != 0 && is_unborn_head_stderr(&result.stderr) {
                result = numstat(self.empty_tree_hash(cwd).await?).await?;
            }
            GitResult::Ok(result)
        };
        let remote_info = async {
            let has_remote = self
                .list_remote_names(cwd)
                .await
                .map(|n| !n.is_empty())
                .unwrap_or(false);
            let default_branch = if has_remote {
                self.primary_default_branch(cwd).await.ok().flatten()
            } else {
                None
            };
            (has_remote, default_branch)
        };
        let (status_result, numstat_result, (has_primary_remote, default_branch)) =
            tokio::join!(read_status, read_numstat, remote_info);
        let status_result = match status_result {
            Ok(result) => result,
            Err(error) if is_missing_cwd_error(&error) => return Ok(StatusDetails::default()),
            Err(error) => return Err(error),
        };
        if status_result.exit_code != 0 {
            if is_non_repository_stderr(&status_result.stderr) {
                return Ok(StatusDetails::default());
            }
            let mut error = git_error(OP, cwd, "Git status failed.");
            error.exit_code = Some(status_result.exit_code as f64);
            return Err(error);
        }
        let numstat_result = numstat_result?;
        if numstat_result.exit_code != 0 {
            let mut error = git_error(
                "GitVcsDriver.statusDetails.numstat",
                cwd,
                "git diff-index HEAD --numstat failed.",
            );
            error.exit_code = Some(numstat_result.exit_code as f64);
            return Err(error);
        }

        let mut details = StatusDetails {
            is_repo: true,
            has_origin_remote: has_primary_remote,
            ..Default::default()
        };
        let mut upstream_ref_exists = false;
        let mut changed_without_numstat: Vec<String> = Vec::new();
        let records: Vec<&str> = status_result.stdout.split('\0').collect();
        let mut index = 0;
        while index < records.len() {
            let line = records[index];
            index += 1;
            if line == "# branch.oid (initial)" {
                details.is_unborn_head = true;
            } else if let Some(oid) = line.strip_prefix("# branch.oid ") {
                details.head_oid = Some(oid.trim().to_string());
            } else if let Some(head) = line.strip_prefix("# branch.head ") {
                let value = trim_ascii(head);
                details.branch =
                    (value != "(detached)" && value != "(unknown)").then(|| value.to_string());
            } else if let Some(upstream) = line.strip_prefix("# branch.upstream ") {
                let value = trim_ascii(upstream);
                details.upstream_ref = (!value.is_empty()).then(|| value.to_string());
            } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
                upstream_ref_exists = true;
                if options.include_divergence {
                    (details.ahead_count, details.behind_count) = parse_branch_ab(ab.trim());
                }
            } else if !line.is_empty() && !line.starts_with('#') {
                details.has_working_tree_changes = true;
                if let Some(path) = parse_porcelain_path(line) {
                    changed_without_numstat.push(path.to_string());
                }
                if line.starts_with("2 ") {
                    if let Some(original) = records.get(index).filter(|p| !p.is_empty()) {
                        changed_without_numstat.push(original.to_string());
                    }
                    index += 1;
                }
            }
        }
        // A configured upstream whose tracking ref is gone has no divergence line.
        if !upstream_ref_exists && !details.is_unborn_head {
            details.upstream_ref = None;
        }
        details.is_default_branch = details.branch.as_ref().is_some_and(|branch| {
            Some(branch) == default_branch.as_ref()
                || (default_branch.is_none() && (branch == "main" || branch == "master"))
        });
        if let Some(branch) = details
            .branch
            .clone()
            .filter(|_| options.include_divergence)
        {
            let needs_fallback = details.upstream_ref.is_none();
            let needs_default = !details.is_default_branch;
            if needs_fallback || needs_default {
                let base_ahead = self
                    .ahead_count_against_base(cwd, &branch)
                    .await
                    .unwrap_or(0);
                if needs_fallback {
                    details.ahead_count = base_ahead;
                    details.behind_count = 0;
                }
                if needs_default {
                    details.ahead_of_default_count = base_ahead;
                }
            }
        }

        let mut stats: BTreeMap<String, (u64, u64)> = BTreeMap::new();
        for entry in parse_numstat_z(&numstat_result.stdout) {
            let stat = stats.entry(entry.path).or_default();
            stat.0 += entry.additions;
            stat.1 += entry.deletions;
        }
        for path in changed_without_numstat {
            stats.entry(path).or_default();
        }
        let mut working_tree = WorkingTree {
            root_path: root,
            ..Default::default()
        };
        for (path, (insertions, deletions)) in stats {
            working_tree.insertions += insertions;
            working_tree.deletions += deletions;
            working_tree.files.push(FileStat {
                path,
                insertions,
                deletions,
            });
        }
        details.working_tree = working_tree;
        details.has_upstream = details.upstream_ref.is_some();
        Ok(details)
    }

    pub async fn list_worktrees(&self, cwd: &str) -> GitResult<Vec<WorktreeEntry>> {
        let result = self
            .run(
                "GitVcsDriver.listWorktreePaths",
                cwd,
                &["worktree", "list", "--porcelain", "-z"],
                GitOptions::default().timeout(15_000),
            )
            .await?;
        Ok(parse_worktree_list(&result.stdout))
    }

    pub async fn list_local_branch_names(&self, cwd: &str) -> GitResult<Vec<String>> {
        let stdout = self
            .stdout(
                "GitVcsDriver.listLocalBranchNames",
                cwd,
                &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"],
            )
            .await?;
        Ok(stdout
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Lists branches for the branch picker: current first, then default, then by recency.
    pub async fn list_refs(&self, input: ListRefsInput) -> GitResult<ListRefsResult> {
        const OP: &str = "GitVcsDriver.listRefs";
        let cwd = input.cwd.as_str();
        if self.detect_repository(cwd).await?.is_none() {
            return Ok(ListRefsResult::default());
        }
        let remote_names = self.list_remote_names(cwd).await.unwrap_or_default();
        let (current, default_branch, worktrees) = tokio::join!(
            self.current_branch(OP, cwd),
            self.default_branch(cwd),
            self.list_worktrees(cwd)
        );
        let current = current.unwrap_or(None);
        let default_branch = default_branch.unwrap_or(None);
        let worktree_by_branch: HashMap<String, String> = worktrees
            .unwrap_or_default()
            .into_iter()
            .filter_map(|w| Some((w.branch?, w.path)))
            .collect();
        let mut namespaces: Vec<&str> = Vec::new();
        if input.remote != Some(true) {
            namespaces.push("refs/heads");
        }
        if input.remote != Some(false) {
            namespaces.push("refs/remotes");
        }
        let mut args = vec![
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)%00%(upstream:short)%00%(symref)",
        ];
        args.extend(namespaces);
        let result = self
            .run(
                OP,
                cwd,
                &args,
                GitOptions::default().max_output(REVIEW_METADATA_MAX_OUTPUT_BYTES),
            )
            .await?;
        let mut refs: Vec<GitRef> = Vec::new();
        for line in result.stdout.lines() {
            let mut fields = line.split('\0');
            let full = fields.next().unwrap_or("");
            let upstream = fields.next().unwrap_or("");
            let symref = fields.next().unwrap_or("");
            // `origin/HEAD` is an alias for the default branch, not a branch.
            if !symref.is_empty() {
                continue;
            }
            if let Some(name) = full.strip_prefix("refs/heads/") {
                refs.push(GitRef {
                    name: name.to_string(),
                    is_remote: false,
                    remote_name: None,
                    upstream_ref: (!upstream.is_empty()).then(|| upstream.to_string()),
                    current: current.as_deref() == Some(name),
                    is_default: default_branch.as_deref() == Some(name),
                    worktree_path: worktree_by_branch.get(name).cloned(),
                });
            } else if let Some(name) = full.strip_prefix("refs/remotes/") {
                let Some((remote, branch)) = parse_remote_ref(name, &remote_names) else {
                    continue;
                };
                refs.push(GitRef {
                    name: name.to_string(),
                    is_remote: true,
                    remote_name: Some(remote.to_string()),
                    upstream_ref: None,
                    current: false,
                    is_default: default_branch.as_deref() == Some(branch),
                    worktree_path: None,
                });
            }
        }
        if let Some(query) = input
            .query
            .as_deref()
            .map(|q| q.trim().to_lowercase())
            .filter(|q| !q.is_empty())
        {
            refs.retain(|r| r.name.to_lowercase().contains(&query));
        }
        // Stable: recency order is kept inside each group.
        refs.sort_by_key(|r| (!r.current, !(r.is_default && !r.is_remote), r.is_remote));
        let total_count = refs.len();
        let cursor = input.cursor.unwrap_or(0).min(total_count);
        let limit = input.limit.unwrap_or(total_count.max(1));
        let end = cursor.saturating_add(limit).min(total_count);
        Ok(ListRefsResult {
            refs: refs[cursor..end].to_vec(),
            is_repo: true,
            has_primary_remote: !remote_names.is_empty(),
            next_cursor: (end < total_count).then_some(end),
            total_count,
        })
    }

    pub async fn create_ref(
        &self,
        cwd: &str,
        ref_name: &str,
        start_point: Option<&str>,
    ) -> GitResult<()> {
        const OP: &str = "GitVcsDriver.createRef";
        reject_dash(OP, cwd, ref_name)?;
        let mut args = vec!["branch", "--", ref_name];
        args.extend(start_point);
        self.run(
            OP,
            cwd,
            &args,
            GitOptions::default()
                .timeout(10_000)
                .detail("git branch create failed"),
        )
        .await
        .map(drop)
    }

    /// Checks out a local branch, or a remote branch through a local tracking branch.
    pub async fn switch_ref(&self, cwd: &str, ref_name: &str) -> GitResult<Option<String>> {
        const OP: &str = "GitVcsDriver.switchRef";
        reject_dash(OP, cwd, ref_name)?;
        let local_exists = self.branch_exists(cwd, ref_name).await?;
        let remote_ref = format!("refs/remotes/{ref_name}");
        let remote_exists = !local_exists
            && self
                .run(
                    OP,
                    cwd,
                    &["show-ref", "--verify", "--quiet", &remote_ref],
                    GitOptions::allow_fail().timeout(5_000),
                )
                .await?
                .exit_code
                == 0;
        let mut checkout: Vec<String> = vec!["checkout".into()];
        if local_exists || !remote_exists {
            checkout.push(ref_name.to_string());
        } else {
            // Reuse a local branch that already tracks this remote ref.
            let tracking = self
                .stdout(
                    OP,
                    cwd,
                    &[
                        "for-each-ref",
                        "--format=%(refname:lstrip=2)\t%(upstream:short)",
                        "refs/heads",
                    ],
                )
                .await?;
            let existing = tracking.lines().find_map(|line| {
                let (branch, upstream) = line.split_once('\t')?;
                (upstream == ref_name && !branch.is_empty()).then(|| branch.to_string())
            });
            let remote_names = self.list_remote_names(cwd).await?;
            let derived =
                parse_remote_ref(ref_name, &remote_names).map(|(_, branch)| branch.to_string());
            match (existing, derived) {
                (Some(branch), _) => checkout.push(branch),
                (None, Some(branch)) if !self.branch_exists(cwd, &branch).await? => {
                    checkout.extend([
                        "--track".to_string(),
                        "-b".to_string(),
                        branch,
                        ref_name.to_string(),
                    ]);
                }
                (None, Some(branch)) => {
                    // The short name is taken by an unrelated branch.
                    let name = self
                        .resolve_available_branch_name(
                            cwd,
                            &format!("{}", ref_name.replace('/', "-")),
                        )
                        .await?;
                    let _ = branch;
                    checkout.extend([
                        "--track".to_string(),
                        "-b".to_string(),
                        name,
                        ref_name.to_string(),
                    ]);
                }
                (None, None) => checkout.extend(["--track".to_string(), ref_name.to_string()]),
            }
        }
        checkout.push("--".into());
        let args: Vec<&str> = checkout.iter().map(String::as_str).collect();
        let result = self
            .run(OP, cwd, &args, GitOptions::allow_fail().timeout(60_000))
            .await?;
        if result.exit_code != 0 {
            let mut error = git_error(OP, cwd, checkout_failure_detail(&result.stderr));
            error.exit_code = Some(result.exit_code as f64);
            error.reason = classify_git_failure(&result.stderr);
            return Err(error);
        }
        let current = self.stdout(OP, cwd, &["branch", "--show-current"]).await?;
        Ok(Some(trim_ascii(&current).to_string()).filter(|b| !b.is_empty()))
    }

    pub async fn rename_branch(
        &self,
        cwd: &str,
        old: &str,
        new: &str,
        exact_name: bool,
    ) -> GitResult<String> {
        const OP: &str = "GitVcsDriver.renameBranch";
        if old == new {
            return Ok(new.to_string());
        }
        reject_dash(OP, cwd, new)?;
        let target = if exact_name {
            new.to_string()
        } else {
            self.resolve_available_branch_name(cwd, new).await?
        };
        let result = self
            .run(
                OP,
                cwd,
                &["branch", "-m", "--", old, &target],
                GitOptions::default()
                    .timeout(10_000)
                    .detail("git branch rename failed"),
            )
            .await;
        if let Err(error) = result {
            let old_exists = self.branch_exists(cwd, old).await.unwrap_or(true);
            let new_exists = self.branch_exists(cwd, &target).await.unwrap_or(false);
            if old_exists || !new_exists {
                return Err(error);
            }
            tracing::warn!("GitVcsDriver.renameBranch: renamed the branch but could not move its config entries");
        }
        Ok(target)
    }

    pub async fn delete_local_branch(
        &self,
        cwd: &str,
        ref_name: &str,
        force: bool,
    ) -> GitResult<()> {
        self.run(
            "GitVcsDriver.deleteLocalBranch",
            cwd,
            &["branch", if force { "-D" } else { "-d" }, "--", ref_name],
            GitOptions::default()
                .timeout(10_000)
                .detail("git branch delete failed"),
        )
        .await
        .map(drop)
    }

    pub async fn set_branch_upstream(
        &self,
        cwd: &str,
        branch: &str,
        remote: &str,
        remote_branch: &str,
    ) -> GitResult<()> {
        let upstream = format!("--set-upstream-to={remote}/{remote_branch}");
        self.run(
            "GitVcsDriver.setBranchUpstream",
            cwd,
            &["branch", &upstream, "--", branch],
            GitOptions::default(),
        )
        .await
        .map(drop)
    }

    /// Adds a linked worktree, creating `new_ref_name` from `ref_name` when given.
    pub async fn create_worktree(&self, input: CreateWorktreeInput) -> GitResult<Worktree> {
        const OP: &str = "GitVcsDriver.createWorktree";
        let cwd = input.cwd.as_str();
        if !Path::new(&input.path).is_absolute() {
            return Err(git_error(OP, cwd, "The worktree path must be absolute."));
        }
        reject_dash(OP, cwd, &input.ref_name)?;
        let mut args: Vec<&str> = vec!["worktree", "add"];
        if let Some(new_ref) = &input.new_ref_name {
            reject_dash(OP, cwd, new_ref)?;
            args.extend(["-b", new_ref.as_str()]);
        }
        args.extend(["--", input.path.as_str(), input.ref_name.as_str()]);
        self.run(
            OP,
            cwd,
            &args,
            GitOptions::default()
                .timeout(300_000)
                .detail("git worktree add failed"),
        )
        .await?;
        Ok(Worktree {
            path: input.path.clone(),
            ref_name: input.new_ref_name.unwrap_or(input.ref_name),
        })
    }

    pub async fn prune_worktrees(&self, cwd: &str) -> GitResult<()> {
        self.run(
            "GitVcsDriver.pruneWorktrees",
            cwd,
            &["worktree", "prune"],
            GitOptions::default()
                .timeout(15_000)
                .detail("git worktree prune failed"),
        )
        .await
        .map(drop)
    }

    /// Removes a linked worktree. A worktree that is already gone is pruned instead.
    pub async fn remove_worktree(&self, cwd: &str, path: &str, force: bool) -> GitResult<()> {
        const OP: &str = "GitVcsDriver.removeWorktree";
        let target: PathBuf = Path::new(cwd).join(path);
        let target_str = target.to_string_lossy().into_owned();
        let mut args = vec!["worktree", "remove"];
        if force {
            args.push("--force");
        }
        args.extend(["--", target_str.as_str()]);
        let result = self
            .run(
                OP,
                cwd,
                &args,
                GitOptions::allow_fail().timeout(WORKTREE_REMOVE_TIMEOUT_MS),
            )
            .await?;
        if result.exit_code == 0 {
            if target.exists() && !remove_leftover_links(&target).await.unwrap_or(true) {
                tracing::warn!(path = %target_str, "GitVcsDriver.removeWorktree: kept files written after git removed the worktree");
            }
            return Ok(());
        }
        if is_missing_worktree_stderr(&result.stderr) && !target.exists() {
            return self.prune_worktrees(cwd).await;
        }
        let mut error = git_error(OP, cwd, "git worktree remove failed");
        error.exit_code = Some(result.exit_code as f64);
        error.stderr_length = Some(result.stderr.len() as f64);
        Err(error)
    }
}

/// Removes symlinks and the empty directories around them. Returns whether `target` is gone.
fn remove_leftover_links(
    target: &Path,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<bool>> + Send + '_>> {
    Box::pin(async move {
        let metadata = tokio::fs::symlink_metadata(target).await?;
        if metadata.file_type().is_symlink() {
            tokio::fs::remove_file(target).await?;
            return Ok(true);
        }
        if !metadata.is_dir() {
            return Ok(false);
        }
        let mut empty = true;
        let mut entries = tokio::fs::read_dir(target).await?;
        while let Some(entry) = entries.next_entry().await? {
            if !remove_leftover_links(&entry.path()).await? {
                empty = false;
            }
        }
        Ok(empty && tokio::fs::remove_dir(target).await.is_ok())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_paths() {
        assert_eq!(
            parse_porcelain_path("1 .M N... 100644 100644 100644 abc def a file.txt"),
            Some("a file.txt")
        );
        assert_eq!(parse_porcelain_path("? new file"), Some("new file"));
        assert_eq!(
            parse_porcelain_path("2 R. N... 100644 100644 100644 abc def R100 new.txt"),
            Some("new.txt")
        );
        assert_eq!(parse_porcelain_path("# branch.oid x"), None);
    }

    #[test]
    fn parses_numstat_with_renames_and_binaries() {
        let parsed = parse_numstat_z("1\t2\ta.txt\0-\t-\tbin\x003\t0\t\0old\0new\0");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].path, "a.txt");
        assert!(parsed[1].binary);
        assert_eq!(parsed[2].previous_path.as_deref(), Some("old"));
        assert_eq!(parsed[2].path, "new");
    }

    #[test]
    fn parses_remotes_and_remote_refs() {
        let remotes = parse_remote_verbose(
            "origin\thttps://x/y (z).git (fetch)\norigin\tgit@x:y.git (push)\nup\thttps://u (fetch) [blob:none]\n",
        );
        assert_eq!(remotes["origin"].0.as_deref(), Some("https://x/y (z).git"));
        assert_eq!(remotes["origin"].1.as_deref(), Some("git@x:y.git"));
        assert_eq!(remotes["up"].0.as_deref(), Some("https://u"));
        let names = vec!["team".to_string(), "team/fork".to_string()];
        assert_eq!(
            parse_remote_ref("team/fork/feature", &names),
            Some(("team/fork", "feature"))
        );
        assert_eq!(parse_remote_ref("other/feature", &names), None);
        assert_eq!(sanitize_remote_name(" a b/c "), "a-b-c");
        assert_eq!(sanitize_remote_name("///"), "fork");
    }

    #[test]
    fn parses_worktree_lists() {
        let entries = parse_worktree_list(
            "worktree /repo\0HEAD abc\0branch refs/heads/main\0\0worktree /wt\0HEAD def\0detached\0locked reason\0\0",
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].branch.as_deref(), Some("main"));
        assert!(entries[1].detached && entries[1].locked);
    }
}
