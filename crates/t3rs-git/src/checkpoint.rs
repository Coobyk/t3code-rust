//! Hidden-ref workspace checkpoints.
//!
//! A checkpoint is a commit of the whole working tree (tracked, staged and
//! untracked files) stored under [`CHECKPOINT_REFS_PREFIX`]. It adds no commit
//! to any branch and leaves the user's index alone: files are staged into a
//! scratch index and written to a private object directory, which is published
//! to the shared store before the ref that points at it.

use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;

use base64::Engine;
use sha2::{Digest, Sha256};
use t3rs_contracts::GitCommandError;

use crate::error::{git_error, GitResult};
use crate::git::{chomp, Git, GitOptions};
use crate::process::{EnvOverrides, OutputMode, CHECKPOINT_CAPTURE_OPERATION};

pub const CHECKPOINT_REFS_PREFIX: &str = "refs/t3/orchestration-v2/checkpoints";
pub const CHECKPOINT_DIFF_MAX_OUTPUT_BYTES: usize = 10_000_000;
const WORKSPACE_FILES_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const CHECKPOINT_RECOVERY_MAX_CANDIDATES: usize = 256;
const HEAD_MOVES_SCAN_LIMIT: usize = 512;
const HEAD_MARK_TRAILER: &str = "T3-Head-Moved-At";
const IDENTITY_NAME: &str = "T3 Code";
const IDENTITY_EMAIL: &str = "t3code@users.noreply.github.com";
/// Client patch parsers require a/ and b/ prefixes; override user diff prefix settings.
pub const PATCH_RENDER_PREFIX_ARGS: [&str; 2] = ["--src-prefix=a/", "--dst-prefix=b/"];

const INDEX_CONFIG: [&str; 10] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "sparse.expectFilesOutsideOfPatterns=false",
    "-c",
    "core.splitIndex=false",
    "-c",
    "splitIndex.sharedIndexExpire=never",
    "-c",
    "core.ignorestat=false",
];

// Git's defaults can leave empty refs after a crash; flush objects and refs before publication.
fn durable_write() -> Vec<&'static str> {
    let mut args = vec![
        "-c",
        "core.fsync=objects,reference",
        "-c",
        "core.fsyncMethod=fsync",
    ];
    if cfg!(any(target_os = "macos", windows)) {
        args.extend(["-c", "core.fsyncMethod=batch"]);
    }
    args
}

fn long_paths() -> &'static [&'static str] {
    if cfg!(windows) {
        &["-c", "core.longpaths=true"]
    } else {
        &[]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Copy)]
pub enum StorageStage {
    Isolate,
    Publish,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CheckpointError {
    #[error("{}", .0.detail)]
    Git(GitCommandError),
    #[error("checkpoint object storage failed during {stage:?}: {cause}")]
    Storage {
        operation: String,
        cwd: String,
        stage: StorageStage,
        cause: String,
    },
    #[error("{detail}")]
    Unsupported { operation: String, detail: String },
}

impl From<GitCommandError> for CheckpointError {
    fn from(error: GitCommandError) -> Self {
        Self::Git(error)
    }
}

pub type CheckpointResult<T> = Result<T, CheckpointError>;

/// `refs/t3/orchestration-v2/checkpoints/<scope key>/<name>`. The key is the
/// base64url of the first 32 hex characters of the scope id's SHA-256.
pub fn scope_ref(scope_id: &str, name: &str) -> String {
    let hex: String = Sha256::digest(scope_id.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&hex.as_bytes()[..32]);
    format!("{CHECKPOINT_REFS_PREFIX}/{key}/{name}")
}

pub fn checkpoint_ref_for_scope_ordinal(scope_id: &str, ordinal_within_scope: u64) -> String {
    scope_ref(scope_id, &format!("ordinal/{ordinal_within_scope}"))
}

#[derive(Debug, Clone, Default)]
pub struct CaptureCheckpointInput {
    pub cwd: String,
    pub checkpoint_ref: String,
    /// The checkpoint this one follows; enables the returned range and branch-switch detection.
    pub previous_checkpoint_ref: Option<String>,
    /// Workspace-relative folders that have checkpoints of their own.
    pub exclude_paths: Vec<String>,
}

/// What changed between a checkpoint and the one before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointRange {
    pub from: String,
    pub to: String,
    pub from_captured_at: String,
    pub start_head: String,
    pub end_head: String,
    pub unchanged: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RestoreCheckpointInput {
    pub cwd: String,
    pub checkpoint_ref: String,
    pub fallback_to_head: bool,
    pub exclude_paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffFormat {
    #[default]
    Patch,
    Numstat,
}

#[derive(Debug, Clone, Default)]
pub struct DiffCheckpointsInput {
    pub cwd: String,
    pub from_checkpoint_ref: String,
    pub to_checkpoint_ref: String,
    pub fallback_from_to_head: bool,
    pub ignore_whitespace: bool,
    pub format: DiffFormat,
    /// Repository-relative paths. `Some(vec![])` yields an empty diff.
    pub file_paths: Option<Vec<String>>,
    pub exclude_paths: Vec<String>,
    /// Commits to diff instead of the refs, as returned by a capture.
    pub range: Option<(String, String)>,
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HeadMove {
    to: String,
    at: String,
    reason: String,
}

fn parse_head_moves(stdout: &str) -> Vec<HeadMove> {
    stdout
        .lines()
        .filter_map(|line| {
            let (to, rest) = line.split_once(' ')?;
            let rest = rest.strip_prefix("HEAD@{")?;
            let (at, reason) = rest.split_once("} ")?;
            let valid = !to.is_empty()
                && to.bytes().all(|b| b.is_ascii_hexdigit())
                && !at.is_empty()
                && at.bytes().all(|b| b.is_ascii_digit());
            valid.then(|| HeadMove {
                to: to.into(),
                at: at.into(),
                reason: reason.into(),
            })
        })
        .collect()
}

// Moves share a second, so the mark also counts how many of that second it has seen.
fn head_mark(moves: &[HeadMove], head: Option<&str>) -> Option<String> {
    let last = moves.first()?;
    (Some(last.to.as_str()) == head).then(|| {
        format!(
            "{} {}",
            last.at,
            moves.iter().filter(|m| m.at == last.at).count()
        )
    })
}

fn parse_head_mark_trailer(message: &str) -> Option<(String, usize)> {
    message.lines().find_map(|line| {
        let rest = line.strip_prefix(HEAD_MARK_TRAILER)?.strip_prefix(": ")?;
        let (at, count) = rest.split_once(' ')?;
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        (digits(at) && digits(count)).then(|| Some((at.to_string(), count.parse().ok()?)))?
    })
}

/// The branch switches since the previous checkpoint, oldest first, as `(from, to)` commits.
fn branch_switches(
    moves: &[HeadMove],
    previous_message: &str,
    previous_head: &str,
) -> Vec<(String, String)> {
    let Some((marked_at, marked_count)) = parse_head_mark_trailer(previous_message) else {
        return Vec::new();
    };
    let Some(oldest_marked) = moves.iter().rposition(|m| m.at == marked_at) else {
        return Vec::new();
    };
    // The scan ended inside the marked second, so the count cannot be placed.
    if oldest_marked == HEAD_MOVES_SCAN_LIMIT - 1 || oldest_marked + 1 < marked_count {
        return Vec::new();
    }
    let since = oldest_marked + 1 - marked_count;
    if moves.get(since).map(|m| m.to.as_str()) != Some(previous_head) {
        return Vec::new();
    }
    let mut switches: Vec<(String, String)> = moves[..since]
        .iter()
        .enumerate()
        .filter_map(|(index, m)| {
            let from = &moves[index + 1].to;
            (m.reason.starts_with("checkout: moving from ") && from != &m.to)
                .then(|| (from.clone(), m.to.clone()))
        })
        .collect();
    switches.reverse();
    switches
}

/// Rewrites `diff-tree`/`diff --raw` lines into `update-index --index-info` records
/// that take the destination's version. Mode 000000 drops the path.
fn raw_diff_to_index_info(line: &str) -> Option<String> {
    let rest = line.strip_prefix(':')?;
    let (meta, path) = rest.split_once('\t')?;
    let fields: Vec<&str> = meta.split(' ').collect();
    let [old_mode, new_mode, _old, new, _status] = fields[..] else {
        return None;
    };
    // A switch leaves a submodule's own checkout where it was.
    if old_mode == "160000" || new_mode == "160000" {
        return None;
    }
    Some(format!("{new_mode} {new}\t{path}"))
}

fn excluded_pathspecs(paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|p| format!(":(exclude,literal){p}"))
        .collect()
}

fn c_quote(path: &str) -> String {
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for ch in path.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

fn is_hex_name(name: &str, lengths: &[usize]) -> bool {
    lengths.contains(&name.len()) && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn link_object(from: &Path, to: &Path) -> std::io::Result<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(_) if to.exists() => Ok(()),
        // Git also falls back to rename without hardlinks; identical object names are interchangeable.
        Err(_) => std::fs::rename(from, to),
    }
}

/// Moves a capture's private objects into the shared store. Never rolls back:
/// a concurrent writer may already depend on a published object.
fn publish_objects(private: &Path, shared: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(private)? {
        let directory = entry?.file_name().to_string_lossy().into_owned();
        if directory != "pack" && !is_hex_name(&directory, &[2]) {
            continue;
        }
        let source = private.join(&directory);
        let destination = shared.join(&directory);
        if !destination.exists() {
            match std::fs::create_dir(&destination) {
                Ok(()) => {
                    // Git has already applied core.sharedRepository to the source.
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = std::fs::metadata(&source)?.permissions().mode() & 0o7777;
                        std::fs::set_permissions(
                            &destination,
                            std::fs::Permissions::from_mode(mode),
                        )?;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        let names: HashSet<String> = std::fs::read_dir(&source)?
            .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect();
        if directory != "pack" {
            for name in names.iter().filter(|n| is_hex_name(n, &[38, 62])) {
                link_object(&source.join(name), &destination.join(name))?;
            }
            continue;
        }
        for name in &names {
            let Some(base) = name.strip_suffix(".pack") else {
                continue;
            };
            let valid = base
                .strip_prefix("pack-")
                .is_some_and(|hash| is_hex_name(hash, &[40, 64]));
            if !valid || !names.contains(&format!("{base}.idx")) {
                continue;
            }
            // Metadata before the pack, so an I/O error cannot strand a large unindexed pack.
            for extension in [".keep", ".promisor", ".rev", ".idx", ".pack"] {
                let file = format!("{base}{extension}");
                if names.contains(&file) {
                    link_object(&source.join(&file), &destination.join(&file))?;
                }
            }
        }
    }
    Ok(())
}

struct RemoveOnDrop(Vec<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(path);
            } else {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

struct CaptureRepository {
    git_common_dir: String,
    prefix: String,
    head: Option<String>,
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl Git {
    async fn capture_run(
        &self,
        cwd: &str,
        args: &[&str],
        options: GitOptions,
    ) -> GitResult<crate::process::ProcessOutput> {
        self.run(CHECKPOINT_CAPTURE_OPERATION, cwd, args, options)
            .await
    }

    async fn resolve_capture_repository(&self, cwd: &str) -> GitResult<CaptureRepository> {
        let git_common_dir = self.resolve_git_common_dir(cwd).await?;
        let prefix = self
            .capture_run(cwd, &["rev-parse", "--show-prefix"], GitOptions::default())
            .await?;
        let head = self
            .capture_run(
                cwd,
                &["rev-parse", "--verify", "--quiet", "HEAD"],
                GitOptions::allow_fail(),
            )
            .await?;
        Ok(CaptureRepository {
            git_common_dir,
            prefix: chomp(&prefix.stdout).to_string(),
            head: (head.exit_code == 0)
                .then(|| chomp(&head.stdout).to_string())
                .filter(|h| !h.is_empty()),
        })
    }

    // Newest first: the commit each HEAD move landed on, when, and Git's reason for it.
    async fn read_head_moves(&self, cwd: &str) -> Vec<HeadMove> {
        let limit = HEAD_MOVES_SCAN_LIMIT.to_string();
        let args = [
            "-c",
            "log.showSignature=false",
            "log",
            "--walk-reflogs",
            "-n",
            &limit,
            "--date=unix",
            "--format=%H %gd %gs",
            "HEAD",
            "--",
        ];
        match self.capture_run(cwd, &args, GitOptions::allow_fail()).await {
            Ok(result) if result.exit_code == 0 => parse_head_moves(&result.stdout),
            _ => Vec::new(),
        }
    }

    /// Submodules populated under `cwd`, as absolute paths, nested ones included.
    pub async fn list_submodules(&self, cwd: &str) -> GitResult<Vec<String>> {
        let result = self
            .run(
                "GitVcsDriver.checkpoints.listSubmodules",
                cwd,
                &[
                    "submodule",
                    "foreach",
                    "--quiet",
                    "--recursive",
                    r#"printf "%s\0" "$displaypath""#,
                ],
                GitOptions::default(),
            )
            .await?;
        // $displaypath is relative to cwd, so "../" marks submodules outside a nested workspace.
        Ok(result
            .stdout
            .split('\0')
            .filter(|entry| !entry.is_empty() && !entry.starts_with("../"))
            .map(|entry| Path::new(cwd).join(entry).to_string_lossy().into_owned())
            .collect())
    }

    // The working-tree root is never ignored. Probe a subdirectory without the trailing slash
    // Git adds to ".", which a blank ignore line matches as an empty pattern.
    async fn is_workspace_ignored(&self, cwd: &str, prefix: &str) -> GitResult<bool> {
        let Some(name) = prefix
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|n| !n.is_empty())
        else {
            return Ok(false);
        };
        Ok(self
            .filter_ignored_paths(cwd, vec![format!("../{name}")])
            .await?
            .is_empty())
    }

    /// The commit a checkpoint ref points at, or `None` when the ref is absent.
    pub async fn resolve_checkpoint_commit(
        &self,
        cwd: &str,
        checkpoint_ref: &str,
    ) -> GitResult<Option<String>> {
        const OP: &str = "GitVcsDriver.checkpoints.resolveCheckpointCommit";
        let spec = format!("{checkpoint_ref}^{{commit}}");
        let result = self
            .run(
                OP,
                cwd,
                &["rev-parse", "--verify", "--quiet", &spec],
                GitOptions::allow_fail().env(vec![("LC_ALL".into(), Some("C".into()))]),
            )
            .await?;
        // --quiet reports an absent ref as exit 1 with no error; an unreadable object also
        // exits 1 but reports an error line.
        let reported = result
            .stderr
            .lines()
            .any(|l| l.starts_with("error:") || l.starts_with("fatal:"));
        if result.exit_code == 1 && !reported {
            return Ok(None);
        }
        if result.exit_code != 0 {
            let mut error = git_error(OP, cwd, "git rev-parse failed");
            error.exit_code = Some(result.exit_code as f64);
            return Err(error);
        }
        let commit = result.stdout.trim().to_string();
        Ok((!commit.is_empty()).then_some(commit))
    }

    pub async fn has_checkpoint_ref(&self, cwd: &str, checkpoint_ref: &str) -> GitResult<bool> {
        Ok(self
            .resolve_checkpoint_commit(cwd, checkpoint_ref)
            .await?
            .is_some())
    }

    /// Snapshots the working tree under `checkpoint_ref`, with each submodule under the same
    /// ref in its own repository. Returns the range since `previous_checkpoint_ref` if given.
    pub fn capture_checkpoint(
        &self,
        input: CaptureCheckpointInput,
    ) -> BoxFuture<'_, CheckpointResult<Option<CheckpointRange>>> {
        Box::pin(async move {
            let range = self.capture_checkpoint_root(&input).await?;
            let top_level = self
                .try_line(
                    CHECKPOINT_CAPTURE_OPERATION,
                    &input.cwd,
                    &["rev-parse", "--show-toplevel"],
                )
                .await
                .ok()
                .flatten();
            // The tree records only each submodule's HEAD, so submodules keep their own ref.
            let has_submodules =
                top_level.is_none_or(|top| Path::new(&top).join(".gitmodules").exists());
            if !has_submodules {
                return Ok(range);
            }
            match self.list_direct_submodules(&input.cwd).await {
                Ok(submodules) => {
                    for cwd in submodules {
                        let nested = CaptureCheckpointInput {
                            cwd: cwd.clone(),
                            checkpoint_ref: input.checkpoint_ref.clone(),
                            ..Default::default()
                        };
                        // A submodule that cannot be captured drops its ref, so restore leaves it alone.
                        if let Err(error) = self.capture_checkpoint(nested).await {
                            tracing::warn!(%cwd, %error, "submodule checkpoint capture failed");
                            let _ = self
                                .delete_checkpoint_refs(
                                    &cwd,
                                    std::slice::from_ref(&input.checkpoint_ref),
                                )
                                .await;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(cwd = %input.cwd, detail = %error.detail, "submodule checkpoint capture failed")
                }
            }
            Ok(range)
        })
    }

    async fn list_direct_submodules(&self, cwd: &str) -> GitResult<Vec<String>> {
        let result = self
            .run(
                "GitVcsDriver.checkpoints.listSubmodules",
                cwd,
                &[
                    "submodule",
                    "foreach",
                    "--quiet",
                    r#"printf "%s\0" "$displaypath""#,
                ],
                GitOptions::default(),
            )
            .await?;
        Ok(result
            .stdout
            .split('\0')
            .filter(|entry| !entry.is_empty() && !entry.starts_with("../"))
            .map(|entry| Path::new(cwd).join(entry).to_string_lossy().into_owned())
            .collect())
    }

    async fn capture_checkpoint_root(
        &self,
        input: &CaptureCheckpointInput,
    ) -> CheckpointResult<Option<CheckpointRange>> {
        const OP: &str = CHECKPOINT_CAPTURE_OPERATION;
        let cwd = input.cwd.as_str();
        // git add rejects a pathspec naming an ignored folder, and skips that folder anyway.
        let exclusions = excluded_pathspecs(
            &self
                .filter_ignored_paths(cwd, input.exclude_paths.clone())
                .await?,
        );
        let repository = self.resolve_capture_repository(cwd).await?;
        let head = repository.head.clone();
        // Read before the snapshot and pinned to the same HEAD: a switch that lands while files
        // are being staged then belongs to the next checkpoint instead of this one.
        let head_moves = if head.is_some() {
            self.read_head_moves(cwd).await
        } else {
            Vec::new()
        };
        let workspace_ignored = self.is_workspace_ignored(cwd, &repository.prefix).await?;
        let mark = head_mark(&head_moves, head.as_deref());

        let common = PathBuf::from(&repository.git_common_dir);
        let shared_objects = common.join("objects");
        let id = uuid::Uuid::new_v4().simple().to_string();
        let index_path = common.join(format!("t3-checkpoint-index-{id}"));
        // Isolate new objects so cleanup cannot remove another Git writer's objects.
        let private_objects = shared_objects.join(format!("tmp_objdir-t3-checkpoint-{id}"));
        let storage = |stage: StorageStage, cause: std::io::Error| CheckpointError::Storage {
            operation: OP.to_string(),
            cwd: cwd.to_string(),
            stage,
            cause: cause.kind().to_string(),
        };
        std::fs::create_dir(&private_objects).map_err(|e| storage(StorageStage::Isolate, e))?;
        let _cleanup = RemoveOnDrop(vec![
            private_objects.clone(),
            index_path.clone(),
            PathBuf::from(format!("{}.lock", index_path.display())),
        ]);
        let set = |key: &str, value: String| (key.to_string(), Some(value));
        let private = private_objects.to_string_lossy().into_owned();
        let mut env: EnvOverrides = vec![
            set("GIT_INDEX_FILE", index_path.to_string_lossy().into_owned()),
            set("GIT_OBJECT_DIRECTORY", private.clone()),
            // A filter must not publish refs that depend on our disposable store.
            set("GIT_QUARANTINE_PATH", private.clone()),
            // Git accepts C-quoted alternate paths, including path-list separators.
            set(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                c_quote(&shared_objects.to_string_lossy()),
            ),
            set("GIT_AUTHOR_NAME", IDENTITY_NAME.into()),
            set("GIT_AUTHOR_EMAIL", IDENTITY_EMAIL.into()),
            set("GIT_COMMITTER_NAME", IDENTITY_NAME.into()),
            set("GIT_COMMITTER_EMAIL", IDENTITY_EMAIL.into()),
        ];
        // git-lfs's clean filter strands temp copies when killed; keep them in the disposable store.
        let host: std::collections::HashMap<String, String> = std::env::vars().collect();
        env.extend(
            crate::process::git_config_env(
                &host,
                "lfs.storage",
                &format!("{private}/lfs"),
                cfg!(windows),
            )
            .into_iter()
            .map(|(key, value)| (key, Some(value))),
        );
        let with_env = || GitOptions::default().env(env.clone());
        fn config<'a>(extra: &[&'a str]) -> Vec<&'a str> {
            let mut args: Vec<&'a str> = INDEX_CONFIG.to_vec();
            args.extend_from_slice(extra);
            args
        }

        let sparse = self
            .capture_run(
                cwd,
                &["config", "--bool", "core.sparseCheckout"],
                GitOptions::allow_fail(),
            )
            .await?;
        let sparse_checkout = sparse.stdout.trim() == "true";
        if head.is_some() {
            if sparse_checkout {
                let cone = self
                    .capture_run(
                        cwd,
                        &["config", "--bool", "core.sparseCheckoutCone"],
                        GitOptions::allow_fail(),
                    )
                    .await?;
                // Rebuilding a non-cone index loses exclusions; do not publish false deletions.
                if cone.stdout.trim() != "true" {
                    return Err(git_error(
                        OP,
                        cwd,
                        "Cannot rebuild a checkpoint index for non-cone sparse checkout.",
                    )
                    .into());
                }
                let args = config(&["-c", "index.sparse=true", "read-tree", "--reset", "HEAD"]);
                self.capture_run(cwd, &args, with_env()).await?;
            } else {
                self.capture_run(cwd, &config(&["read-tree", "HEAD"]), with_env())
                    .await?;
            }
        }

        if workspace_ignored {
            // HEAD omits staged-only paths. Seed just this workspace's additions.
            let additions = self
                .capture_run(
                    cwd,
                    &[
                        "-c",
                        "core.quotePath=true",
                        "diff",
                        "--cached",
                        "--raw",
                        "--no-abbrev",
                        "--no-renames",
                        "--no-relative",
                        "--ignore-submodules=none",
                        "--no-color",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--ita-visible-in-index",
                        "--diff-filter=A",
                        "--",
                        ".",
                    ],
                    GitOptions {
                        output_mode: OutputMode::Error,
                        ..GitOptions::default().max_output(WORKSPACE_FILES_MAX_OUTPUT_BYTES)
                    },
                )
                .await?;
            let records: Vec<String> = additions
                .stdout
                .lines()
                .filter_map(raw_diff_to_index_info)
                .collect();
            if !records.is_empty() {
                self.capture_run(
                    cwd,
                    &config(&["-c", "index.sparse=false", "update-index", "--index-info"]),
                    with_env().stdin(format!("{}\n", records.join("\n"))),
                )
                .await?;
            }
            let tracked = self
                .capture_run(
                    cwd,
                    &config(&["ls-files", "--cached", "-z", "--", "."]),
                    with_env().max_output(1),
                )
                .await?;
            if tracked.stdout.is_empty() {
                return Err(CheckpointError::Unsupported {
                    operation: OP.to_string(),
                    detail: "The workspace directory is ignored by its Git repository.".to_string(),
                });
            }
        }

        let stage = |nested: Vec<String>, ignore_errors: bool| {
            let mut args: Vec<String> = INDEX_CONFIG.iter().map(|s| s.to_string()).collect();
            args.extend(durable_write().iter().map(|s| s.to_string()));
            args.extend(long_paths().iter().map(|s| s.to_string()));
            // safecrlf=true refuses LF files under CRLF conversion; capture them as Git's default does.
            args.extend(["-c", "core.safecrlf=false", "add"].map(String::from));
            if ignore_errors {
                // Unreadable files keep their indexed version and unreadable new files are left out.
                args.push("--ignore-errors".into());
            }
            if sparse_checkout {
                args.push("--sparse".into());
            }
            // add -A rejects ignored directories even when they contain tracked files.
            args.push(if workspace_ignored { "-u" } else { "-A" }.into());
            args.extend(["--", "."].map(String::from));
            args.extend(exclusions.iter().cloned());
            args.extend(nested);
            let options = with_env();
            async move {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let result = self
                    .capture_run(
                        cwd,
                        &refs,
                        GitOptions {
                            allow_non_zero_exit: ignore_errors,
                            ..options
                        },
                    )
                    .await?;
                // With --ignore-errors, exit 1 only reports the files it skipped.
                if result.exit_code > 1 {
                    return Err(git_error(OP, cwd, "git add failed"));
                }
                Ok(())
            }
        };
        if let Err(error) = stage(Vec::new(), false).await {
            // Git cannot stage uncommitted embedded repos; scan for them only after staging fails.
            let mut args = long_paths().to_vec();
            args.extend([
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                ".",
            ]);
            let untracked = self
                .capture_run(
                    cwd,
                    &args,
                    with_env().max_output(WORKSPACE_FILES_MAX_OUTPUT_BYTES),
                )
                .await?;
            if untracked.stdout_truncated {
                return Err(error.into());
            }
            let candidates: Vec<&str> = untracked
                .stdout
                .split('\0')
                .filter(|e| e.ends_with('/'))
                .collect();
            if candidates.len() > CHECKPOINT_RECOVERY_MAX_CANDIDATES {
                return Err(error.into());
            }
            let mut nested = Vec::new();
            for entry in candidates {
                let nested_cwd = Path::new(cwd).join(entry);
                if !nested_cwd.join(".git").exists() {
                    continue;
                }
                let has_head = self
                    .run(
                        "GitVcsDriver.checkpoints.hasHeadCommit",
                        &nested_cwd.to_string_lossy(),
                        &["rev-parse", "--verify", "HEAD"],
                        GitOptions::allow_fail(),
                    )
                    .await
                    .is_ok_and(|r| r.exit_code == 0);
                if !has_head {
                    nested.push(format!(":(exclude,literal){entry}"));
                }
            }
            stage(nested, true).await?;
        }

        let mut write_tree = config(&[]);
        write_tree.extend(durable_write());
        write_tree.push("write-tree");
        let tree = self
            .capture_run(cwd, &write_tree, with_env())
            .await?
            .stdout
            .trim()
            .to_string();
        if tree.is_empty() {
            return Err(git_error(OP, cwd, "git write-tree returned an empty tree oid.").into());
        }

        // Read once: it is both where a branch switch is replayed from and the turn's range.
        struct Previous {
            commit: String,
            tree: String,
            captured_at: String,
            head: String,
            message: String,
        }
        let previous = match &input.previous_checkpoint_ref {
            None => None,
            Some(previous_ref) => {
                let spec = format!("{previous_ref}^{{commit}}");
                let result = self
                    .capture_run(
                        cwd,
                        &[
                            "-c",
                            "log.showSignature=false",
                            "log",
                            "--no-walk",
                            "--format=%H %T %ct %P%n%B",
                            &spec,
                        ],
                        GitOptions::allow_fail(),
                    )
                    .await;
                match result {
                    Ok(result) if result.exit_code == 0 => {
                        let first = result.stdout.lines().next().unwrap_or("");
                        let mut fields = first.split(' ');
                        let commit = fields.next().unwrap_or("").to_string();
                        let tree = fields.next().unwrap_or("").to_string();
                        let captured_at = fields.next().unwrap_or("").to_string();
                        let head = fields.next().unwrap_or("").to_string();
                        (!commit.is_empty() && !tree.is_empty()).then_some(Previous {
                            commit,
                            tree,
                            captured_at,
                            head,
                            message: result.stdout,
                        })
                    }
                    _ => None,
                }
            }
        };

        // Switching branches rewrites files the turn never wrote, and only HEAD's reflog tells a
        // switch from a reset. The trailer marks where that reflog stood for the next checkpoint.
        let mut turn_start: Option<(String, String, String)> = None;
        if let (Some(_), Some(previous)) = (&mark, &previous) {
            let switches = branch_switches(&head_moves, &previous.message, &previous.head);
            if let Some((_, landed_on)) = switches.last().cloned() {
                let attempt: GitResult<Option<(String, String, String)>> = async {
                    let update =
                        config(&["-c", "index.sparse=false", "update-index", "--index-info"]);
                    self.capture_run(
                        cwd,
                        &config(&["-c", "index.sparse=false", "read-tree", &previous.tree]),
                        with_env(),
                    )
                    .await?;
                    for (from, to) in &switches {
                        let changes = self
                            .capture_run(
                                cwd,
                                &[
                                    "-c",
                                    "core.quotePath=true",
                                    "diff-tree",
                                    "-r",
                                    "--no-renames",
                                    from,
                                    to,
                                ],
                                GitOptions {
                                    output_mode: OutputMode::Error,
                                    ..GitOptions::default()
                                        .max_output(CHECKPOINT_DIFF_MAX_OUTPUT_BYTES)
                                },
                            )
                            .await?;
                        // A switch succeeds only where the files it replaces were unmodified, so
                        // each changed path takes the destination's version.
                        let entries: Vec<String> = changes
                            .stdout
                            .lines()
                            .filter_map(raw_diff_to_index_info)
                            .collect();
                        if !entries.is_empty() {
                            self.capture_run(
                                cwd,
                                &update,
                                with_env().stdin(format!("{}\n", entries.join("\n"))),
                            )
                            .await?;
                        }
                    }
                    let start_tree = self
                        .capture_run(cwd, &write_tree, with_env())
                        .await?
                        .stdout
                        .trim()
                        .to_string();
                    if start_tree.is_empty() || start_tree == previous.tree {
                        return Ok(None);
                    }
                    let message = format!("t3 checkpoint turn start ref={}", input.checkpoint_ref);
                    let mut args = durable_write();
                    args.extend([
                        "commit-tree",
                        &start_tree,
                        "-p",
                        &landed_on,
                        "-p",
                        &previous.commit,
                        "-m",
                        &message,
                    ]);
                    // Authored-path detection reads commits newer than the start as the turn's own.
                    let mut dated = env.clone();
                    dated.push(set(
                        "GIT_COMMITTER_DATE",
                        format!("{} +0000", previous.captured_at),
                    ));
                    let start = self
                        .capture_run(cwd, &args, GitOptions::default().env(dated))
                        .await?;
                    let start = start.stdout.trim().to_string();
                    Ok((!start.is_empty()).then_some((start, start_tree, landed_on.clone())))
                }
                .await;
                match attempt {
                    Ok(start) => turn_start = start,
                    Err(error) => {
                        tracing::warn!(%cwd, detail = %error.detail, "checkpoint branch switch turn start failed")
                    }
                }
            }
        }

        let message = match &mark {
            Some(mark) => format!(
                "t3 checkpoint ref={}\n\n{HEAD_MARK_TRAILER}: {mark}",
                input.checkpoint_ref
            ),
            None => format!("t3 checkpoint ref={}", input.checkpoint_ref),
        };
        let parent_head = head.clone().unwrap_or_default();
        // HEAD is the first parent so authored-path detection can see how HEAD moved between checkpoints.
        let mut commit_args = durable_write();
        commit_args.extend(["commit-tree", &tree]);
        if head.is_some() {
            commit_args.extend(["-p", &parent_head]);
        }
        if let Some((start, _, _)) = &turn_start {
            commit_args.extend(["-p", start]);
        }
        commit_args.extend(["-m", &message]);
        let commit = self
            .capture_run(cwd, &commit_args, with_env())
            .await?
            .stdout
            .trim()
            .to_string();
        if commit.is_empty() {
            return Err(git_error(OP, cwd, "git commit-tree returned an empty commit oid.").into());
        }

        // Git writers have exited. Objects are published before the ref that needs them.
        let (source, destination) = (private_objects.clone(), shared_objects.clone());
        tokio::task::spawn_blocking(move || {
            let lfs = source.join("lfs/objects");
            if lfs.is_dir() {
                tracing::warn!(
                    "checkpoint captured Git LFS objects that were not published to the LFS store"
                );
            }
            publish_objects(&source, &destination)
        })
        .await
        .map_err(|e| storage(StorageStage::Publish, std::io::Error::other(e)))?
        .map_err(|e| storage(StorageStage::Publish, e))?;

        let mut update_ref = durable_write();
        update_ref.extend(["update-ref", &input.checkpoint_ref, &commit]);
        self.capture_run(cwd, &update_ref, GitOptions::default())
            .await?;

        let Some(previous) = previous else {
            return Ok(None);
        };
        let (from, start_tree, start_head) = match turn_start {
            Some((commit, tree, landed_on)) => (commit, tree, landed_on),
            None => (previous.commit, previous.tree, previous.head),
        };
        Ok(Some(CheckpointRange {
            from,
            to: commit,
            from_captured_at: previous.captured_at,
            start_head,
            end_head: parent_head,
            unchanged: tree == start_tree,
        }))
    }

    /// HEAD's commit when the working tree matches it exactly, so a checkpoint of HEAD's tree
    /// can stand in for a full capture.
    pub async fn resolve_clean_head(&self, cwd: &str) -> GitResult<Option<String>> {
        const OP: &str = "GitVcsDriver.checkpoints.resolveCleanHead";
        // One status reads both, so a moving HEAD cannot pair one commit with another's cleanliness.
        let status = self
            .run(
                OP,
                cwd,
                &[
                    "-c",
                    "core.fsmonitor=false",
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "--untracked-files=normal",
                    "--ignore-submodules=none",
                ],
                // A status that refreshes the index would take the lock a user's Git command needs.
                GitOptions::default()
                    .env(vec![("GIT_OPTIONAL_LOCKS".into(), Some("0".into()))])
                    .max_output(4_096),
            )
            .await?;
        if status.stdout_truncated {
            return Ok(None);
        }
        let lines: Vec<&str> = status.stdout.lines().filter(|l| !l.is_empty()).collect();
        if lines.iter().any(|l| !l.starts_with("# ")) {
            return Ok(None);
        }
        let Some(head) = lines.iter().find_map(|l| l.strip_prefix("# branch.oid ")) else {
            return Ok(None);
        };
        if !is_hex_name(head, &[40, 64]) {
            return Ok(None);
        }
        // Assume-unchanged and skip-worktree entries hide edits from status.
        let flagged = self
            .run(
                OP,
                cwd,
                &["ls-files", "-v", "-z"],
                GitOptions::default().max_output(WORKSPACE_FILES_MAX_OUTPUT_BYTES),
            )
            .await?;
        let hidden = flagged.stdout_truncated
            || flagged.stdout.split('\0').any(|record| {
                record
                    .bytes()
                    .next()
                    .is_some_and(|tag| tag.is_ascii_lowercase() || tag == b'S')
            });
        Ok((!hidden).then(|| head.to_string()))
    }

    /// Records HEAD's own tree as a checkpoint, for a workspace known to be clean at `head`.
    pub async fn capture_head_checkpoint(
        &self,
        cwd: &str,
        checkpoint_ref: &str,
        head: &str,
        seen_at: Option<u64>,
    ) -> GitResult<()> {
        // Where HEAD's reflog stood when the folder was seen: the next capture needs the mark
        // to tell a branch switch.
        let moves: Vec<HeadMove> = self
            .read_head_moves(cwd)
            .await
            .into_iter()
            .filter(|m| seen_at.is_none_or(|seen| m.at.parse::<u64>().is_ok_and(|at| at <= seen)))
            .collect();
        let message = match head_mark(&moves, Some(head)) {
            Some(mark) => {
                format!("t3 checkpoint ref={checkpoint_ref}\n\n{HEAD_MARK_TRAILER}: {mark}")
            }
            None => format!("t3 checkpoint ref={checkpoint_ref}"),
        };
        let mut env: EnvOverrides = [
            ("GIT_AUTHOR_NAME", IDENTITY_NAME),
            ("GIT_AUTHOR_EMAIL", IDENTITY_EMAIL),
            ("GIT_COMMITTER_NAME", IDENTITY_NAME),
            ("GIT_COMMITTER_EMAIL", IDENTITY_EMAIL),
        ]
        .map(|(k, v)| (k.to_string(), Some(v.to_string())))
        .to_vec();
        if let Some(seen) = seen_at {
            env.push(("GIT_COMMITTER_DATE".into(), Some(format!("@{seen} +0000"))));
        }
        let tree = format!("{head}^{{tree}}");
        let mut args = durable_write();
        args.extend(["commit-tree", &tree, "-p", head, "-m", &message]);
        let commit = self
            .capture_run(cwd, &args, GitOptions::default().env(env))
            .await?;
        let mut update = durable_write();
        update.extend(["update-ref", checkpoint_ref, commit.stdout.trim()]);
        self.capture_run(cwd, &update, GitOptions::default())
            .await
            .map(drop)
    }

    /// Points `to` at the commit of `from` unless `to` already exists. Returns false when
    /// `from` is absent or the repository has submodules, whose refs would be left behind.
    pub async fn copy_checkpoint_ref(&self, cwd: &str, from: &str, to: &str) -> GitResult<bool> {
        let Some(commit) = self.resolve_checkpoint_commit(cwd, from).await? else {
            return Ok(false);
        };
        if !self.list_direct_submodules(cwd).await?.is_empty() {
            return Ok(false);
        }
        let mut args = durable_write();
        // An empty old value creates the ref only if it is absent.
        args.extend(["update-ref", to, &commit, ""]);
        match self.capture_run(cwd, &args, GitOptions::default()).await {
            Ok(_) => Ok(true),
            Err(error) => match self.resolve_checkpoint_commit(cwd, to).await? {
                Some(_) => Ok(true),
                None => Err(error),
            },
        }
    }

    /// Makes the working tree and index match a checkpoint, removing files it does not hold.
    /// Returns false when the checkpoint (and, if allowed, HEAD) cannot be resolved.
    pub fn restore_checkpoint(
        &self,
        input: RestoreCheckpointInput,
    ) -> BoxFuture<'_, GitResult<bool>> {
        Box::pin(async move {
            const OP: &str = "GitVcsDriver.checkpoints.restoreCheckpoint";
            let cwd = input.cwd.as_str();
            let mut commit = self
                .resolve_checkpoint_commit(cwd, &input.checkpoint_ref)
                .await?;
            if commit.is_none() && input.fallback_to_head {
                commit = self.resolve_commit(cwd, "HEAD").await?;
            }
            let Some(commit) = commit else {
                return Ok(false);
            };
            // Folders with checkpoints of their own are another restore's to change.
            let mut scope = vec![".".to_string()];
            scope.extend(excluded_pathspecs(&input.exclude_paths));
            let scoped = |head: &[&str]| -> Vec<String> {
                long_paths()
                    .iter()
                    .chain(head)
                    .map(|s| s.to_string())
                    .chain(["--".to_string()])
                    .chain(scope.iter().cloned())
                    .collect()
            };
            let run = |args: Vec<String>, options: GitOptions| async move {
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                self.run(OP, cwd, &refs, options).await
            };
            let recreate = || {
                std::fs::create_dir_all(cwd).map_err(|e| {
                    git_error(
                        OP,
                        cwd,
                        format!("Could not recreate the checkpoint workspace: {}", e.kind()),
                    )
                })
            };
            let with_tree = format!("--with-tree={commit}");
            let tracked = run(
                scoped(&["ls-files", "--cached", &with_tree, "-z"]),
                GitOptions::default().max_output(1),
            )
            .await?;
            // An empty index and checkpoint have nothing for git restore's pathspec to match.
            if !tracked.stdout.is_empty() {
                let sparse = self
                    .run(
                        OP,
                        cwd,
                        &["config", "--bool", "core.sparseCheckout"],
                        GitOptions::allow_fail(),
                    )
                    .await?;
                let sparse_checkout = sparse.stdout.trim() == "true";
                let mut restore = vec!["restore", "--source", &commit, "--worktree", "--staged"];
                // restore leaves skip-worktree paths alone. Outside a sparse checkout every such
                // bit was set by hand and capture recorded the file, so override them all.
                if !sparse_checkout {
                    restore.push("--ignore-skip-worktree-bits");
                }
                run(scoped(&restore), GitOptions::default()).await?;
            }
            recreate()?;
            let lc = || vec![("LC_ALL".to_string(), Some("C".to_string()))];
            let removing =
                |stdout: &str, prefix: &str| stdout.lines().any(|l| l.starts_with(prefix));
            let clean = || {
                run(
                    scoped(&["clean", "-fd"]),
                    GitOptions::allow_fail().env(lc()),
                )
            };
            let mut cleaned = clean().await?;
            // Removing a new .gitignore exposes the files it hid; clean again until nothing is left.
            let mut pass = 1;
            while pass < 4 && cleaned.exit_code == 0 && removing(&cleaned.stdout, "Removing ") {
                recreate()?;
                cleaned = clean().await?;
                pass += 1;
            }
            let reset = || async {
                // On Windows clean can remove './' and exit 0.
                recreate()?;
                run(scoped(&["reset", "--quiet"]), GitOptions::default())
                    .await
                    .map(drop)
            };
            if cleaned.exit_code == 0 && removing(&cleaned.stdout, "Removing ") {
                recreate()?;
                let remaining =
                    run(scoped(&["clean", "-dn"]), GitOptions::default().env(lc())).await?;
                if removing(&remaining.stdout, "Would remove ") {
                    reset().await?;
                    return Err(git_error(
                        OP,
                        cwd,
                        "Could not clean the checkpoint workspace: untracked files remain.",
                    ));
                }
            }
            if cleaned.exit_code != 0 {
                // Git can remove every child, then fail trying to remove './' itself.
                let stderr = cleaned.stderr.trim();
                let emptied = cleaned.exit_code == 1
                    && !stderr.contains('\n')
                    && stderr.starts_with("warning: failed to remove ./: ")
                    && std::fs::read_dir(cwd).is_ok_and(|mut entries| entries.next().is_none());
                if !emptied {
                    reset().await?;
                    let mut error = git_error(OP, cwd, "Could not clean the checkpoint workspace.");
                    error.exit_code = Some(cleaned.exit_code as f64);
                    return Err(error);
                }
            }
            reset().await?;

            // A submodule without this ref was not captured, and restoring it to HEAD would lose
            // edits. The root is already restored, so a failing submodule must not hide that.
            match self.list_direct_submodules(cwd).await {
                Ok(submodules) => {
                    for nested in submodules {
                        let result = self
                            .restore_checkpoint(RestoreCheckpointInput {
                                cwd: nested.clone(),
                                checkpoint_ref: input.checkpoint_ref.clone(),
                                fallback_to_head: false,
                                exclude_paths: Vec::new(),
                            })
                            .await;
                        if let Err(error) = result {
                            tracing::warn!(cwd = %nested, detail = %error.detail, "submodule checkpoint restore failed");
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%cwd, detail = %error.detail, "submodule checkpoint restore failed")
                }
            }
            Ok(true)
        })
    }

    // A checkpoint taken after a branch switch has a second parent: the checkpoint before it
    // with the switch applied, which is where that turn started.
    pub(crate) async fn resolve_turn_start(
        &self,
        cwd: &str,
        from: &str,
        to: &str,
    ) -> GitResult<String> {
        let from_spec = format!("{from}^{{commit}}");
        let start_spec = format!("{to}^2");
        let result = self
            .run(
                "GitVcsDriver.checkpoints.resolveTurnStart",
                cwd,
                &[
                    "-c",
                    "log.showSignature=false",
                    "log",
                    "--no-walk=unsorted",
                    "--format=%H %P",
                    &from_spec,
                    &start_spec,
                ],
                GitOptions::allow_fail(),
            )
            .await?;
        let mut lines = result.stdout.trim_end().lines();
        let from_commit = lines.next().and_then(|l| l.split(' ').next()).unwrap_or("");
        let mut start_fields = lines.next().unwrap_or("").split(' ');
        let start = start_fields.next().unwrap_or("");
        let started_from = start_fields.nth(1);
        Ok(
            if result.exit_code == 0 && !from_commit.is_empty() && started_from == Some(from_commit)
            {
                start.to_string()
            } else {
                from.to_string()
            },
        )
    }

    /// The patch or `--numstat -z` output between two checkpoints.
    pub async fn diff_checkpoints(&self, input: DiffCheckpointsInput) -> GitResult<String> {
        const OP: &str = "GitVcsDriver.checkpoints.diffCheckpoints";
        const UNAVAILABLE: &str = "Checkpoint ref is unavailable for diff operation.";
        if input.file_paths.as_ref().is_some_and(Vec::is_empty) {
            return Ok(String::new());
        }
        let cwd = input.cwd.as_str();
        let exclusions = excluded_pathspecs(&input.exclude_paths);
        let mut from = match &input.range {
            Some((from, _)) => from.clone(),
            None => {
                self.resolve_turn_start(cwd, &input.from_checkpoint_ref, &input.to_checkpoint_ref)
                    .await?
            }
        };
        if input.fallback_from_to_head
            && input.range.is_none()
            && self
                .resolve_checkpoint_commit(cwd, &input.from_checkpoint_ref)
                .await?
                .is_none()
        {
            from = self
                .resolve_commit(cwd, "HEAD")
                .await?
                .ok_or_else(|| git_error(OP, cwd, UNAVAILABLE))?;
        }
        let from_spec = format!("{from}^{{commit}}");
        let to_spec = format!(
            "{}^{{commit}}",
            input
                .range
                .as_ref()
                .map_or(&input.to_checkpoint_ref, |r| &r.1)
        );
        // Not --no-relative, which Git before 2.28 rejects.
        let mut args: Vec<String> = [
            "-c",
            "diff.relative=false",
            "-c",
            "diff.suppressBlankEmpty=false",
            "diff",
        ]
        .map(String::from)
        .to_vec();
        match input.format {
            DiffFormat::Numstat => args.extend(["--numstat", "-z"].map(String::from)),
            DiffFormat::Patch => args.push("--patch".into()),
        }
        args.extend(
            [
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--submodule=short",
            ]
            .map(String::from),
        );
        args.extend(PATCH_RENDER_PREFIX_ARGS.map(String::from));
        if input.ignore_whitespace {
            args.push("--ignore-all-space".into());
        }
        args.extend([from_spec, to_spec]);
        // Paths are repository-relative, while cwd can be a subdirectory.
        match &input.file_paths {
            Some(paths) => {
                args.push("--".into());
                args.extend(paths.iter().map(|p| format!(":(top,literal){p}")));
                args.extend(exclusions);
            }
            None if !exclusions.is_empty() => {
                args.extend(["--".to_string(), ":(top)".to_string()]);
                args.extend(exclusions);
            }
            None => {}
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let result = self
            .run(
                OP,
                cwd,
                &refs,
                GitOptions {
                    allow_non_zero_exit: true,
                    output_mode: if input.format == DiffFormat::Numstat {
                        OutputMode::Error
                    } else {
                        OutputMode::Truncate
                    },
                    ..GitOptions::default().max_output(
                        input
                            .max_output_bytes
                            .unwrap_or(CHECKPOINT_DIFF_MAX_OUTPUT_BYTES),
                    )
                },
            )
            .await?;
        if result.exit_code != 0 {
            let mut error = git_error(OP, cwd, UNAVAILABLE);
            error.exit_code = Some(result.exit_code as f64);
            return Err(error);
        }
        Ok(result.stdout)
    }

    /// Deletes checkpoint refs here and in every submodule. Missing refs are not an error.
    pub fn delete_checkpoint_refs<'a>(
        &'a self,
        cwd: &'a str,
        checkpoint_refs: &'a [String],
    ) -> BoxFuture<'a, GitResult<()>> {
        Box::pin(async move {
            const OP: &str = "GitVcsDriver.checkpoints.deleteCheckpointRefs";
            for checkpoint_ref in checkpoint_refs {
                self.run(
                    OP,
                    cwd,
                    &["update-ref", "-d", checkpoint_ref],
                    GitOptions::allow_fail(),
                )
                .await?;
            }
            // A populated submodule may still be indexed when .gitmodules is absent from the worktree.
            let has_gitlinks = match self
                .run(
                    "GitVcsDriver.checkpoints.hasGitlinks",
                    cwd,
                    &["ls-files", "--stage", "-z"],
                    GitOptions::default(),
                )
                .await
            {
                Ok(result) => {
                    result.stdout_truncated
                        || result.stdout.split('\0').any(|r| r.starts_with("160000 "))
                }
                Err(_) => true,
            };
            if !has_gitlinks {
                return Ok(());
            }
            for nested in self.list_direct_submodules(cwd).await.unwrap_or_default() {
                self.delete_checkpoint_refs(&nested, checkpoint_refs)
                    .await?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestRepo;

    fn capture(repo: &TestRepo, name: &str, previous: Option<&str>) -> CaptureCheckpointInput {
        CaptureCheckpointInput {
            cwd: repo.cwd(),
            checkpoint_ref: scope_ref("scope", name),
            previous_checkpoint_ref: previous.map(|p| scope_ref("scope", p)),
            exclude_paths: Vec::new(),
        }
    }

    #[test]
    fn refs_are_deterministic_per_scope_and_ordinal() {
        let first = checkpoint_ref_for_scope_ordinal("scope-1", 3);
        assert_eq!(first, checkpoint_ref_for_scope_ordinal("scope-1", 3));
        assert_ne!(first, checkpoint_ref_for_scope_ordinal("scope-2", 3));
        let key = first
            .strip_prefix("refs/t3/orchestration-v2/checkpoints/")
            .unwrap()
            .strip_suffix("/ordinal/3")
            .unwrap();
        assert_eq!(key.len(), 43);
        assert!(!key.contains('/') && !key.contains('='));
    }

    #[test]
    fn head_marks_and_switches_follow_the_reflog() {
        let moves = parse_head_moves(
            "ccc HEAD@{30} checkout: moving from main to feature\nbbb HEAD@{20} commit: second\naaa HEAD@{20} commit (initial): first\nnot a move\n",
        );
        assert_eq!(moves.len(), 3);
        assert_eq!(head_mark(&moves, Some("ccc")).as_deref(), Some("30 1"));
        assert_eq!(head_mark(&moves[1..], Some("bbb")).as_deref(), Some("20 2"));
        assert_eq!(head_mark(&moves, Some("zzz")), None);
        let message = "t3 checkpoint ref=x\n\nT3-Head-Moved-At: 20 2\n";
        assert_eq!(
            branch_switches(&moves, message, "bbb"),
            vec![("bbb".to_string(), "ccc".to_string())]
        );
        // The marked head is not where the reflog stood, so nothing can be placed.
        assert!(branch_switches(&moves, message, "aaa").is_empty());
        assert!(branch_switches(&moves, "t3 checkpoint ref=x", "bbb").is_empty());
        assert_eq!(
            raw_diff_to_index_info(":100644 000000 abc 000 D\ta.txt").as_deref(),
            Some("000000 000\ta.txt")
        );
        assert_eq!(
            raw_diff_to_index_info(":160000 160000 abc def M\tsub"),
            None
        );
    }

    #[tokio::test]
    async fn captures_and_restores_the_whole_working_tree_without_touching_the_index() {
        let git = Git::default();
        let repo = TestRepo::new();
        repo.write(".gitignore", "ignored.txt\n");
        repo.write("staged.txt", "staged\n");
        repo.git(&["add", "staged.txt"]);
        repo.write("untracked dir/new.txt", "new\n");
        repo.write("ignored.txt", "keep\n");
        repo.write("README.md", "edited\n");
        let status_before = repo.git(&["status", "--porcelain"]);
        let head_before = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(
            git.capture_checkpoint(capture(&repo, "ordinal/0", None))
                .await
                .unwrap(),
            None
        );
        assert_eq!(repo.git(&["status", "--porcelain"]), status_before);
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), head_before);
        assert_eq!(repo.git(&["branch", "--list"]), "* main");
        let reference = scope_ref("scope", "ordinal/0");
        assert_eq!(
            repo.git(&["log", "-1", "--format=%an <%ae> %P", &reference]),
            format!("T3 Code <t3code@users.noreply.github.com> {head_before}")
        );
        assert_eq!(
            repo.git(&["ls-tree", "-r", "--name-only", &reference]),
            ".gitignore\nREADME.md\nstaged.txt\nuntracked dir/new.txt"
        );
        // No scratch state is left in the repository.
        let leftovers: Vec<_> = std::fs::read_dir(repo.path().join(".git"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("t3-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert!(std::fs::read_dir(repo.path().join(".git/objects"))
            .unwrap()
            .all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("tmp_objdir")));
        repo.git(&["fsck", "--no-dangling"]);

        repo.write("README.md", "agent edit\n");
        repo.write("agent.txt", "made by the turn\n");
        std::fs::remove_file(repo.path().join("staged.txt")).unwrap();
        let range = git
            .capture_checkpoint(capture(&repo, "ordinal/1", Some("ordinal/0")))
            .await
            .unwrap()
            .unwrap();
        assert!(!range.unchanged);
        assert_eq!(range.start_head, head_before);
        let unchanged = git
            .capture_checkpoint(capture(&repo, "ordinal/2", Some("ordinal/1")))
            .await
            .unwrap()
            .unwrap();
        assert!(unchanged.unchanged);

        let numstat = git
            .diff_checkpoints(DiffCheckpointsInput {
                cwd: repo.cwd(),
                from_checkpoint_ref: scope_ref("scope", "ordinal/0"),
                to_checkpoint_ref: scope_ref("scope", "ordinal/1"),
                format: DiffFormat::Numstat,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            numstat,
            "1\t1\tREADME.md\u{0}1\t0\tagent.txt\u{0}0\t1\tstaged.txt\u{0}"
        );
        let patch = git
            .diff_checkpoints(DiffCheckpointsInput {
                cwd: repo.cwd(),
                from_checkpoint_ref: scope_ref("scope", "ordinal/0"),
                to_checkpoint_ref: scope_ref("scope", "ordinal/1"),
                file_paths: Some(vec!["agent.txt".into()]),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(patch.contains("+++ b/agent.txt") && !patch.contains("README.md"));

        assert!(git
            .restore_checkpoint(RestoreCheckpointInput {
                cwd: repo.cwd(),
                checkpoint_ref: reference.clone(),
                ..Default::default()
            })
            .await
            .unwrap());
        assert_eq!(repo.read("README.md").as_deref(), Some("edited\n"));
        assert_eq!(repo.read("staged.txt").as_deref(), Some("staged\n"));
        assert_eq!(repo.read("untracked dir/new.txt").as_deref(), Some("new\n"));
        assert_eq!(repo.read("agent.txt"), None);
        assert_eq!(repo.read("ignored.txt").as_deref(), Some("keep\n"));
        assert_eq!(repo.git(&["rev-parse", "HEAD"]), head_before);
        assert_eq!(repo.git(&["diff", "--cached", "--name-only"]), "");
    }

    #[tokio::test]
    async fn captures_unborn_repositories_and_reports_missing_refs() {
        let git = Git::default();
        let repo = TestRepo::empty();
        repo.write("a.txt", "a\n");
        git.capture_checkpoint(capture(&repo, "ordinal/0", None))
            .await
            .unwrap();
        let reference = scope_ref("scope", "ordinal/0");
        assert_eq!(
            repo.git(&["log", "-1", "--format=%P|%s", &reference]),
            format!("|t3 checkpoint ref={reference}")
        );
        let missing = scope_ref("scope", "ordinal/9");
        assert!(!git.has_checkpoint_ref(&repo.cwd(), &missing).await.unwrap());
        assert!(!git
            .restore_checkpoint(RestoreCheckpointInput {
                cwd: repo.cwd(),
                checkpoint_ref: missing.clone(),
                fallback_to_head: true,
                ..Default::default()
            })
            .await
            .unwrap());
        let error = git
            .diff_checkpoints(DiffCheckpointsInput {
                cwd: repo.cwd(),
                from_checkpoint_ref: missing.clone(),
                to_checkpoint_ref: reference.clone(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert_eq!(
            error.detail,
            "Checkpoint ref is unavailable for diff operation."
        );
        assert!(git
            .copy_checkpoint_ref(&repo.cwd(), &reference, &missing)
            .await
            .unwrap());
        assert!(git
            .copy_checkpoint_ref(&repo.cwd(), &reference, &missing)
            .await
            .unwrap());
        git.delete_checkpoint_refs(&repo.cwd(), &[reference.clone(), missing.clone()])
            .await
            .unwrap();
        assert!(!git
            .has_checkpoint_ref(&repo.cwd(), &reference)
            .await
            .unwrap());
        git.delete_checkpoint_refs(&repo.cwd(), &[reference])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_branch_switch_is_not_attributed_to_the_turn() {
        let git = Git::default();
        let repo = TestRepo::new();
        repo.git(&["checkout", "-q", "-b", "feature"]);
        repo.write("feature.txt", "feature\n");
        repo.commit_all("feature work");
        repo.git(&["checkout", "-q", "main"]);
        git.capture_checkpoint(capture(&repo, "ordinal/0", None))
            .await
            .unwrap();
        repo.git(&["checkout", "-q", "feature"]);
        repo.write("turn.txt", "turn\n");
        let range = git
            .capture_checkpoint(capture(&repo, "ordinal/1", Some("ordinal/0")))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(range.start_head, repo.git(&["rev-parse", "feature"]));
        assert!(!range.unchanged);
        let numstat = git
            .diff_checkpoints(DiffCheckpointsInput {
                cwd: repo.cwd(),
                from_checkpoint_ref: scope_ref("scope", "ordinal/0"),
                to_checkpoint_ref: scope_ref("scope", "ordinal/1"),
                format: DiffFormat::Numstat,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(numstat, "1\t0\tturn.txt\u{0}");
    }

    #[tokio::test]
    async fn excluded_folders_and_clean_heads() {
        let git = Git::default();
        let repo = TestRepo::new();
        let head = repo.git(&["rev-parse", "HEAD"]);
        assert_eq!(
            git.resolve_clean_head(&repo.cwd())
                .await
                .unwrap()
                .as_deref(),
            Some(head.as_str())
        );
        let reference = scope_ref("scope", "head");
        git.capture_head_checkpoint(&repo.cwd(), &reference, &head, Some(1_700_000_000))
            .await
            .unwrap();
        assert_eq!(
            repo.git(&["log", "-1", "--format=%ct %T", &reference]),
            format!("1700000000 {}", repo.git(&["rev-parse", "HEAD^{tree}"]))
        );
        repo.write("nested/own.txt", "own\n");
        repo.write("kept.txt", "kept\n");
        assert_eq!(git.resolve_clean_head(&repo.cwd()).await.unwrap(), None);
        let mut input = capture(&repo, "ordinal/0", None);
        input.exclude_paths = vec!["nested".into()];
        git.capture_checkpoint(input).await.unwrap();
        let reference = scope_ref("scope", "ordinal/0");
        assert_eq!(
            repo.git(&["ls-tree", "-r", "--name-only", &reference]),
            "README.md\nkept.txt"
        );
        repo.write("nested/later.txt", "later\n");
        repo.write("stray.txt", "stray\n");
        git.restore_checkpoint(RestoreCheckpointInput {
            cwd: repo.cwd(),
            checkpoint_ref: reference,
            exclude_paths: vec!["nested".into()],
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(repo.read("nested/later.txt").as_deref(), Some("later\n"));
        assert_eq!(repo.read("stray.txt"), None);
    }
}
