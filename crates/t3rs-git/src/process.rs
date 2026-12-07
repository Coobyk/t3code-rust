//! Subprocess runner for Git and forge CLIs.
//!
//! Ports upstream `apps/server/src/vcs/VcsProcess.ts`: bounded concurrency,
//! output limits, timeouts, the server's Git config environment and the
//! classification of non-zero exits.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde_json::json;
use t3rs_contracts::{
    VcsError, VcsProcessExitError, VcsProcessExitErrorFailureKind, VcsProcessMissingExitCodeError,
    VcsProcessOutputLimitError, VcsProcessOutputLimitErrorStream, VcsProcessOutputReadError,
    VcsProcessOutputReadErrorStream, VcsProcessSpawnError, VcsProcessStdinWriteError,
    VcsProcessTimeoutError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 1_000_000;
pub const OUTPUT_TRUNCATED_MARKER: &str = "\n\n[truncated]";
pub const VCS_PROCESS_CONCURRENCY: usize = 8;
/// Forge CLIs can take seconds per call; cap them together so git keeps slots.
pub const NON_GIT_PROCESS_CONCURRENCY: usize = VCS_PROCESS_CONCURRENCY / 2;

/// Shown to users when a Git command fails because another process holds the index lock.
pub const GIT_INDEX_LOCKED_DETAIL: &str =
    "Git's index is locked. Wait for other Git operations to finish, then try again.";

pub const CHECKPOINT_CAPTURE_OPERATION: &str = "GitVcsDriver.checkpoints.captureCheckpoint";

pub const WORKSPACE_GIT_HARDENED_CONFIG_ARGS: [&str; 4] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.untrackedCache=false",
];

const FULL_FSYNC_ARG: &str = "core.fsyncMethod=fsync";
const BATCH_FSYNC_ARG: &str = "core.fsyncMethod=batch";
const WRITEOUT_ONLY_FSYNC_ARG: &str = "core.fsyncMethod=writeout-only";

const REPOSITORY_SELECTORS: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

// A failing `gc --auto` reruns after every fetch and strands a full-size
// `tmp_pack_*` each time, so frequent background Git calls could fill the disk.
const SERVER_GIT_CONFIG: [(&str, &str); 3] = [
    ("safe.bareRepository", "explicit"),
    ("maintenance.auto", "false"),
    ("gc.auto", "0"),
];

/// Environment overrides for a command. `None` unsets an inherited variable.
pub type EnvOverrides = Vec<(String, Option<String>)>;

pub fn env<const N: usize>(pairs: [(&str, &str); N]) -> EnvOverrides {
    pairs
        .into_iter()
        .map(|(k, v)| (k.to_string(), Some(v.to_string())))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputMode {
    /// Keep the first `max_output_bytes` and mark the stream truncated.
    #[default]
    Truncate,
    /// Fail with [`VcsProcessOutputLimitError`] when the limit is exceeded.
    Error,
}

pub type FailureClassifier =
    Arc<dyn Fn(&str) -> Option<VcsProcessExitErrorFailureKind> + Send + Sync>;
pub type StdoutChunkCallback = Arc<Mutex<dyn FnMut(&[u8]) + Send>>;
pub type SpawnCallback = Arc<dyn Fn() + Send + Sync>;

/// A keyed concurrency limit shared by every call that names the same key.
#[derive(Debug, Clone)]
pub struct KeyedConcurrency {
    pub key: String,
    pub limit: usize,
}

#[derive(Clone, Default)]
pub struct ProcessInput {
    pub operation: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub spawn_cwd: Option<String>,
    pub stdin: Option<Vec<u8>>,
    pub on_stdout_chunk: Option<StdoutChunkCallback>,
    pub on_spawn: Option<SpawnCallback>,
    pub env: EnvOverrides,
    pub allow_non_zero_exit: bool,
    pub timeout_ms: Option<u64>,
    pub max_output_bytes: Option<usize>,
    pub output_mode: OutputMode,
    pub append_truncation_marker: bool,
    pub classify_failure: Option<FailureClassifier>,
    pub not_found_detail: Option<String>,
    pub concurrency: Option<KeyedConcurrency>,
    /// Background non-git calls get slots of their own and take none from foreground reads.
    pub background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_invalid_utf8: bool,
    pub stderr_invalid_utf8: bool,
}

/// Runs VCS subprocesses. Tests substitute a fake.
#[async_trait::async_trait]
pub trait ProcessRunner: Send + Sync {
    async fn run(&self, input: ProcessInput) -> Result<ProcessOutput, VcsError>;
}

fn is_windows() -> bool {
    cfg!(windows)
}

fn strtoul_prefix_is_whole(value: &str) -> bool {
    // Match Git's strtoul count syntax, including whitespace, signs and non-negative -0.
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let pattern = PATTERN
        .get_or_init(|| Regex::new(r"^[ \t\r\n\x0B\x0C]*(?:\+?\d+|-0+)").expect("valid regex"));
    pattern.find(value).is_some_and(|m| m.as_str() == value)
}

/// Appends one `GIT_CONFIG_*` entry after the inherited ones without changing
/// argv or the user's config. Invalid counts are left for Git to report.
pub fn git_config_env(
    env: &HashMap<String, String>,
    key: &str,
    value: &str,
    windows: bool,
) -> Vec<(String, String)> {
    let mut count_keys: Vec<&String> = env
        .keys()
        .filter(|name| {
            if windows {
                name.to_uppercase() == "GIT_CONFIG_COUNT"
            } else {
                name.as_str() == "GIT_CONFIG_COUNT"
            }
        })
        .collect();
    count_keys.sort();
    let count_key = count_keys
        .last()
        .map(|k| k.to_string())
        .unwrap_or_else(|| "GIT_CONFIG_COUNT".to_string());
    let inherited = env.get(&count_key);
    if let Some(inherited) = inherited {
        if !inherited.is_empty() && !strtoul_prefix_is_whole(inherited) {
            return Vec::new();
        }
    }
    let count: u64 = match inherited {
        None => 0,
        Some(v) if v.is_empty() => 0,
        Some(v) => v
            .trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0B')
            .trim_start_matches(['+', '-'])
            .parse()
            .unwrap_or(0),
    };
    let mut out: Vec<(String, String)> = count_keys
        .iter()
        .map(|k| (k.to_string(), (count + 1).to_string()))
        .collect();
    if !out.iter().any(|(k, _)| *k == count_key) {
        out.push((count_key, (count + 1).to_string()));
    }
    out.push((format!("GIT_CONFIG_KEY_{count}"), key.to_string()));
    out.push((format!("GIT_CONFIG_VALUE_{count}"), value.to_string()));
    out
}

/// The config the server adds to every command, appended after inherited entries.
pub fn server_git_config_env(
    env: &HashMap<String, String>,
    windows: bool,
) -> Vec<(String, String)> {
    let mut merged = env.clone();
    let mut added: Vec<(String, String)> = Vec::new();
    for (key, value) in SERVER_GIT_CONFIG {
        for (k, v) in git_config_env(&merged, key, value, windows) {
            merged.insert(k.clone(), v.clone());
            added.retain(|(existing, _)| *existing != k);
            added.push((k, v));
        }
    }
    added
}

/// Names of repository selectors the server inherited, such as a Git hook's
/// `GIT_DIR`, which are unset so Git finds the repository from cwd.
pub fn inherited_repository_selectors(
    inherited: &HashMap<String, String>,
    windows: bool,
) -> Vec<String> {
    inherited
        .keys()
        .filter(|name| {
            let probe = if windows {
                name.to_uppercase()
            } else {
                name.to_string()
            };
            REPOSITORY_SELECTORS.contains(&probe.as_str())
        })
        .cloned()
        .collect()
}

pub fn classify_non_zero_exit(
    stderr: &str,
    classify_failure: Option<&FailureClassifier>,
) -> VcsProcessExitErrorFailureKind {
    let normalized = stderr.to_lowercase();
    let command_kind = classify_failure.and_then(|f| f(stderr));
    if command_kind == Some(VcsProcessExitErrorFailureKind::Authentication)
        || normalized.contains("authentication failed")
        || normalized.contains("not logged in")
        || normalized.contains("no oauth token")
        || normalized.contains("unauthorized")
    {
        return VcsProcessExitErrorFailureKind::Authentication;
    }
    if command_kind == Some(VcsProcessExitErrorFailureKind::RateLimited)
        || normalized.contains("api rate limit")
        || normalized.contains("rate limit exceeded")
        || normalized.contains("secondary rate limit")
        || normalized.contains("too many requests")
        || normalized.contains("http 429")
    {
        return VcsProcessExitErrorFailureKind::RateLimited;
    }
    command_kind.unwrap_or(VcsProcessExitErrorFailureKind::CommandFailed)
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

/// Lock contention and files vanishing mid-command are worth one more try.
pub fn is_transient_git_exit(stderr: &str) -> bool {
    static LOCK: OnceLock<Regex> = OnceLock::new();
    static MISSING: OnceLock<Regex> = OnceLock::new();
    re(
        &LOCK,
        r#"(?i)unable to create [^\n]*\.lock['"]?: file exists"#,
    )
    .is_match(stderr)
        || re(
            &MISSING,
            r"(?i)(?:unable to stat|lstat\(|error: open\()[^\n]+: no such file or directory",
        )
        .is_match(stderr)
}

fn can_retry_full_fsync(stderr: &str) -> bool {
    static FSYNC: OnceLock<Regex> = OnceLock::new();
    static REF: OnceLock<Regex> = OnceLock::new();
    re(
        &FSYNC,
        r"(?im)fsync error on [^\r\n]+: operation not supported\r?$",
    )
    .is_match(stderr)
        || re(
            &REF,
            r"(?im)cannot update ref [^\r\n]+: couldn't write '[^\r\n]+\.lock'\r?$",
        )
        .is_match(stderr)
}

fn is_index_locked(stderr: &str) -> bool {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    re(
        &PATTERN,
        r#"(?im)^fatal: unable to create ['"][^\r\n]*[/\\]index\.lock['"]: file exists\.?$"#,
    )
    .is_match(stderr)
}

/// Human-readable message for a [`VcsError`], matching the upstream error classes.
pub fn vcs_error_message(error: &VcsError) -> String {
    match error {
        VcsError::VcsCheckpointStorageError(e) => {
            format!("Could not {} checkpoint objects.", e.stage.as_str())
        }
        VcsError::VcsProcessSpawnError(e) => format!(
            "VCS process failed to spawn in {}: {} ({})",
            e.operation, e.command, e.cwd
        ),
        VcsError::VcsProcessExitError(e) => format!(
            "VCS process failed in {}: {} ({}) exited with {} - {}",
            e.operation, e.command, e.cwd, e.exit_code, e.detail
        ),
        VcsError::VcsProcessTimeoutError(e) => format!(
            "VCS process timed out in {}: {} ({}) after {}ms",
            e.operation, e.command, e.cwd, e.timeout_ms
        ),
        VcsError::VcsProcessStdinWriteError(e) => format!(
            "VCS process failed to write {} bytes to stdin in {}: {} ({})",
            e.stdin_bytes, e.operation, e.command, e.cwd
        ),
        VcsError::VcsProcessOutputReadError(e) => format!(
            "VCS process failed to read {} in {}: {} ({})",
            e.stream.as_str(),
            e.operation,
            e.command,
            e.cwd
        ),
        VcsError::VcsProcessOutputLimitError(e) => format!(
            "VCS process {} produced {} bytes in {}: {} ({}), exceeding the {} byte limit",
            e.stream.as_str(),
            e.observed_bytes,
            e.operation,
            e.command,
            e.cwd,
            e.max_bytes
        ),
        VcsError::VcsProcessMissingExitCodeError(e) => format!(
            "VCS process completed without an exit code in {}: {} ({})",
            e.operation, e.command, e.cwd
        ),
        VcsError::VcsRepositoryDetectionError(e) => format!(
            "VCS repository detection failed in {}: {} - {}",
            e.operation, e.cwd, e.detail
        ),
        VcsError::VcsUnsupportedOperationError(e) => format!(
            "VCS operation is unsupported for {} in {}: {}",
            e.kind.as_str(),
            e.operation,
            e.detail
        ),
    }
}

/// True when the error says the executable itself could not be started.
pub fn is_missing_executable(error: &VcsError) -> bool {
    matches!(error, VcsError::VcsProcessSpawnError(e) if e.cause.get("kind").and_then(|k| k.as_str()) == Some("NotFound"))
}

struct Collected {
    bytes: Vec<u8>,
    truncated: bool,
    observed: usize,
}

async fn collect<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max: usize,
    mode: OutputMode,
    on_chunk: Option<StdoutChunkCallback>,
) -> Result<Collected, std::io::Result<usize>> {
    let mut out = Collected {
        bytes: Vec::new(),
        truncated: false,
        observed: 0,
    };
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).await.map_err(Err)?;
        if n == 0 {
            return Ok(out);
        }
        out.observed += n;
        if let Some(callback) = &on_chunk {
            (callback.lock().unwrap_or_else(|p| p.into_inner()))(&buf[..n]);
        }
        let room = max.saturating_sub(out.bytes.len());
        if n > room {
            if mode == OutputMode::Error {
                return Err(Ok(out.observed));
            }
            out.truncated = true;
        }
        out.bytes.extend_from_slice(&buf[..n.min(room)]);
    }
}

fn decode(bytes: Vec<u8>, truncated: bool, marker: &str) -> (String, bool) {
    let (mut text, invalid) = match String::from_utf8(bytes) {
        Ok(text) => (text, false),
        Err(error) => {
            let bytes = error.into_bytes();
            let lossy = String::from_utf8_lossy(&bytes).into_owned();
            // A cut inside a multi-byte sequence is truncation, not bad encoding.
            let valid_up_to = std::str::from_utf8(&bytes)
                .err()
                .map(|e| (e.valid_up_to(), e.error_len()));
            let only_cut_tail = truncated && matches!(valid_up_to, Some((_, None)));
            (lossy, !only_cut_tail)
        }
    };
    if truncated {
        text.push_str(marker);
    }
    (text, invalid)
}

/// The real subprocess runner.
pub struct SystemProcessRunner {
    vcs: Arc<Semaphore>,
    non_git: Arc<Semaphore>,
    background: Arc<Semaphore>,
    keyed: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl Default for SystemProcessRunner {
    fn default() -> Self {
        Self::new()
    }
}

struct RawResult {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    stderr_truncated: bool,
    stdout_invalid_utf8: bool,
    stderr_invalid_utf8: bool,
}

impl SystemProcessRunner {
    pub fn new() -> Self {
        Self {
            vcs: Arc::new(Semaphore::new(VCS_PROCESS_CONCURRENCY)),
            non_git: Arc::new(Semaphore::new(NON_GIT_PROCESS_CONCURRENCY)),
            background: Arc::new(Semaphore::new(NON_GIT_PROCESS_CONCURRENCY - 1)),
            keyed: Mutex::new(HashMap::new()),
        }
    }

    fn keyed_semaphore(&self, concurrency: &KeyedConcurrency) -> Arc<Semaphore> {
        let mut keyed = self.keyed.lock().unwrap_or_else(|p| p.into_inner());
        keyed
            .entry(concurrency.key.clone())
            .or_insert_with(|| Arc::new(Semaphore::new(concurrency.limit.max(1))))
            .clone()
    }

    async fn spawn(&self, input: &ProcessInput) -> Result<RawResult, VcsError> {
        let argument_count = Some(input.args.len() as u64);
        let is_git = input.command == "git";
        let inherited: HashMap<String, String> = std::env::vars().collect();
        let mut command = tokio::process::Command::new(&input.command);
        command.args(&input.args);
        command.current_dir(PathBuf::from(
            input.spawn_cwd.as_deref().unwrap_or(&input.cwd),
        ));
        if is_git {
            for name in inherited_repository_selectors(&inherited, is_windows()) {
                command.env_remove(name);
            }
            // Failures are read by English patterns. LANGUAGE leaves LC_CTYPE, which hooks inherit, alone.
            command.env("LANGUAGE", "C");
        }
        let mut merged = inherited;
        for (key, value) in &input.env {
            match value {
                Some(value) => {
                    command.env(key, value);
                    merged.insert(key.clone(), value.clone());
                }
                None => {
                    command.env_remove(key);
                    merged.remove(key);
                }
            }
        }
        for (key, value) in server_git_config_env(&merged, is_windows()) {
            command.env(key, value);
        }
        command
            .stdin(if input.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|error| {
            VcsError::VcsProcessSpawnError(VcsProcessSpawnError {
                tag: Default::default(),
                operation: input.operation.clone(),
                command: input.command.clone(),
                cwd: input.cwd.clone(),
                argument_count,
                cause: json!({ "kind": format!("{:?}", error.kind()), "message": error.to_string() }),
            })
        })?;
        if let Some(on_spawn) = &input.on_spawn {
            on_spawn();
        }

        let max = input.max_output_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES);
        let timeout_ms = input.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let stdin = child.stdin.take();
        let stdin_bytes = input.stdin.clone();

        let write_stdin = async {
            if let (Some(mut stdin), Some(bytes)) = (stdin, stdin_bytes) {
                let result = stdin.write_all(&bytes).await;
                let _ = stdin.shutdown().await;
                drop(stdin);
                // A child that exits without reading its input closes the pipe; that is not a failure.
                match result {
                    Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => {
                        Err((bytes.len(), error))
                    }
                    _ => Ok(()),
                }
            } else {
                Ok(())
            }
        };
        let work = async {
            let (stdin_result, out, err) = tokio::join!(
                write_stdin,
                collect(
                    stdout,
                    max,
                    input.output_mode,
                    input.on_stdout_chunk.clone()
                ),
                collect(stderr, max, input.output_mode, None),
            );
            (stdin_result, out, err)
        };

        let read_error = |stream, error: std::io::Error| {
            VcsError::VcsProcessOutputReadError(VcsProcessOutputReadError {
                tag: Default::default(),
                operation: input.operation.clone(),
                command: input.command.clone(),
                cwd: input.cwd.clone(),
                argument_count,
                stream,
                cause: json!({ "message": error.to_string() }),
            })
        };
        let limit_error = |stream, observed: usize| {
            VcsError::VcsProcessOutputLimitError(VcsProcessOutputLimitError {
                tag: Default::default(),
                operation: input.operation.clone(),
                command: input.command.clone(),
                cwd: input.cwd.clone(),
                argument_count,
                stream,
                max_bytes: max as u64,
                observed_bytes: observed as u64,
            })
        };

        let outcome = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
            let (stdin_result, out, err) = work.await;
            let out = match out {
                Ok(out) => out,
                Err(Ok(observed)) => {
                    return Err(limit_error(
                        VcsProcessOutputLimitErrorStream::Stdout,
                        observed,
                    ))
                }
                Err(Err(error)) => {
                    return Err(read_error(VcsProcessOutputReadErrorStream::Stdout, error))
                }
            };
            let err = match err {
                Ok(err) => err,
                Err(Ok(observed)) => {
                    return Err(limit_error(
                        VcsProcessOutputLimitErrorStream::Stderr,
                        observed,
                    ))
                }
                Err(Err(error)) => {
                    return Err(read_error(VcsProcessOutputReadErrorStream::Stderr, error))
                }
            };
            let status = child
                .wait()
                .await
                .map_err(|error| read_error(VcsProcessOutputReadErrorStream::ExitCode, error))?;
            if let Err((bytes, error)) = stdin_result {
                // A failed command explains itself better than the pipe it closed.
                if status.success() {
                    return Err(VcsError::VcsProcessStdinWriteError(
                        VcsProcessStdinWriteError {
                            tag: Default::default(),
                            operation: input.operation.clone(),
                            command: input.command.clone(),
                            cwd: input.cwd.clone(),
                            argument_count,
                            stdin_bytes: bytes as u64,
                            cause: json!({ "message": error.to_string() }),
                        },
                    ));
                }
            }
            Ok((status, out, err))
        })
        .await;

        let (status, out, err) = match outcome {
            Ok(Ok(parts)) => parts,
            Ok(Err(error)) => {
                let _ = child.start_kill();
                return Err(error);
            }
            Err(_) => {
                let _ = child.start_kill();
                return Err(VcsError::VcsProcessTimeoutError(VcsProcessTimeoutError {
                    tag: Default::default(),
                    operation: input.operation.clone(),
                    command: input.command.clone(),
                    cwd: input.cwd.clone(),
                    argument_count,
                    timeout_ms: timeout_ms as f64,
                }));
            }
        };
        let marker = if input.append_truncation_marker {
            OUTPUT_TRUNCATED_MARKER
        } else {
            ""
        };
        let (stdout, stdout_invalid_utf8) = decode(out.bytes, out.truncated, marker);
        let (stderr, stderr_invalid_utf8) = decode(err.bytes, err.truncated, marker);
        Ok(RawResult {
            code: status.code(),
            stdout,
            stderr,
            stdout_truncated: out.truncated,
            stderr_truncated: err.truncated,
            stdout_invalid_utf8,
            stderr_invalid_utf8,
        })
    }

    async fn run_unbounded(&self, input: &ProcessInput) -> Result<ProcessOutput, VcsError> {
        let mut result = self.spawn(input).await?;
        let is_git = input.command == "git";
        // On macOS, Git's fsync uses F_FULLFSYNC, which network mounts can reject.
        if cfg!(target_os = "macos")
            && input.operation == CHECKPOINT_CAPTURE_OPERATION
            && !input.allow_non_zero_exit
            && matches!(result.code, Some(code) if code != 0)
            && is_git
            && input
                .args
                .iter()
                .any(|a| a == FULL_FSYNC_ARG || a == BATCH_FSYNC_ARG)
            && can_retry_full_fsync(&result.stderr)
        {
            let mut retry = input.clone();
            for arg in &mut retry.args {
                if arg == FULL_FSYNC_ARG || arg == BATCH_FSYNC_ARG {
                    *arg = WRITEOUT_ONLY_FSYNC_ARG.to_string();
                }
            }
            result = self.spawn(&retry).await?;
        }

        let argument_count = Some(input.args.len() as u64);
        let Some(code) = result.code else {
            return Err(VcsError::VcsProcessMissingExitCodeError(
                VcsProcessMissingExitCodeError {
                    tag: Default::default(),
                    operation: input.operation.clone(),
                    command: input.command.clone(),
                    cwd: input.cwd.clone(),
                    argument_count,
                },
            ));
        };
        if !input.allow_non_zero_exit && code != 0 {
            let failure_kind =
                classify_non_zero_exit(&result.stderr, input.classify_failure.as_ref());
            let retryable = is_git
                && failure_kind == VcsProcessExitErrorFailureKind::CommandFailed
                && is_transient_git_exit(&result.stderr);
            let mut detail = match &failure_kind {
                VcsProcessExitErrorFailureKind::Authentication => {
                    "Authentication failed.".to_string()
                }
                VcsProcessExitErrorFailureKind::RateLimited => {
                    "API rate limit exceeded.".to_string()
                }
                VcsProcessExitErrorFailureKind::NotFound => input
                    .not_found_detail
                    .clone()
                    .unwrap_or_else(|| "VCS resource not found.".to_string()),
                _ => "Process exited with a non-zero status.".to_string(),
            };
            if is_git && is_index_locked(&result.stderr) {
                detail = GIT_INDEX_LOCKED_DETAIL.to_string();
            }
            return Err(VcsError::VcsProcessExitError(VcsProcessExitError {
                tag: Default::default(),
                operation: input.operation.clone(),
                command: input.command.clone(),
                cwd: input.cwd.clone(),
                argument_count,
                exit_code: code as f64,
                detail,
                failure_kind: Some(failure_kind),
                retryable: retryable.then_some(true),
                stderr_length: Some(result.stderr.encode_utf16().count() as u64),
                stderr_truncated: Some(result.stderr_truncated),
            }));
        }
        Ok(ProcessOutput {
            exit_code: code,
            stdout: result.stdout,
            stderr: result.stderr,
            stdout_truncated: result.stdout_truncated,
            stderr_truncated: result.stderr_truncated,
            stdout_invalid_utf8: result.stdout_invalid_utf8,
            stderr_invalid_utf8: result.stderr_invalid_utf8,
        })
    }

    async fn run_bounded(&self, input: &ProcessInput) -> Result<ProcessOutput, VcsError> {
        let _permit = self.vcs.acquire().await.expect("semaphore open");
        self.run_unbounded(input).await
    }
}

#[async_trait::async_trait]
impl ProcessRunner for SystemProcessRunner {
    async fn run(&self, input: ProcessInput) -> Result<ProcessOutput, VcsError> {
        let is_git = input.command == "git";
        if is_git
            && input.operation == CHECKPOINT_CAPTURE_OPERATION
            && input.on_stdout_chunk.is_none()
        {
            let mut attempt = 0;
            loop {
                match self.run_bounded(&input).await {
                    Err(VcsError::VcsProcessExitError(error))
                        if error.retryable == Some(true) && attempt < 2 =>
                    {
                        tracing::debug!(operation = %input.operation, "checkpoint Git command failed; retrying");
                        attempt += 1;
                        tokio::time::sleep(Duration::from_millis(75)).await;
                    }
                    other => return other,
                }
            }
        }
        let background = !is_git && input.background;
        // Taken first, so a background call still waiting holds no keyed permit another call needs.
        let _background = if background {
            Some(
                self.background
                    .clone()
                    .acquire_owned()
                    .await
                    .expect("semaphore open"),
            )
        } else {
            None
        };
        let _keyed = match &input.concurrency {
            Some(concurrency) => Some(
                self.keyed_semaphore(concurrency)
                    .acquire_owned()
                    .await
                    .expect("semaphore open"),
            ),
            None => None,
        };
        if is_git {
            self.run_bounded(&input).await
        } else if background {
            self.run_unbounded(&input).await
        } else {
            let _non_git = self.non_git.acquire().await.expect("semaphore open");
            self.run_bounded(&input).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn git_config_env_appends_after_inherited_entries() {
        let added = git_config_env(&map(&[("GIT_CONFIG_COUNT", "2")]), "gc.auto", "0", false);
        assert_eq!(
            added,
            vec![
                ("GIT_CONFIG_COUNT".to_string(), "3".to_string()),
                ("GIT_CONFIG_KEY_2".to_string(), "gc.auto".to_string()),
                ("GIT_CONFIG_VALUE_2".to_string(), "0".to_string()),
            ]
        );
    }

    #[test]
    fn git_config_env_leaves_invalid_counts_for_git_to_report() {
        assert!(git_config_env(&map(&[("GIT_CONFIG_COUNT", "two")]), "k", "v", false).is_empty());
        assert!(git_config_env(&map(&[("GIT_CONFIG_COUNT", "-1")]), "k", "v", false).is_empty());
        assert_eq!(
            git_config_env(&map(&[("GIT_CONFIG_COUNT", "")]), "k", "v", false)[0].1,
            "1"
        );
    }

    #[test]
    fn server_config_adds_three_entries() {
        let added = server_git_config_env(&HashMap::new(), false);
        let added: HashMap<_, _> = added.into_iter().collect();
        assert_eq!(added["GIT_CONFIG_COUNT"], "3");
        assert_eq!(added["GIT_CONFIG_KEY_0"], "safe.bareRepository");
        assert_eq!(added["GIT_CONFIG_VALUE_2"], "0");
    }

    #[test]
    fn classifies_exits() {
        assert_eq!(
            classify_non_zero_exit("fatal: Authentication failed for 'x'", None),
            VcsProcessExitErrorFailureKind::Authentication
        );
        assert_eq!(
            classify_non_zero_exit("HTTP 429", None),
            VcsProcessExitErrorFailureKind::RateLimited
        );
        assert_eq!(
            classify_non_zero_exit("boom", None),
            VcsProcessExitErrorFailureKind::CommandFailed
        );
        assert!(is_transient_git_exit(
            "fatal: Unable to create '/r/.git/index.lock': File exists."
        ));
        assert!(!is_transient_git_exit("fatal: bad object"));
    }

    #[tokio::test]
    async fn truncates_or_errors_on_output_limit() {
        let runner = SystemProcessRunner::new();
        let base = ProcessInput {
            operation: "test".into(),
            command: "sh".into(),
            args: vec!["-c".into(), "printf 'abcdefghij'".into()],
            cwd: ".".into(),
            max_output_bytes: Some(4),
            ..Default::default()
        };
        let out = runner.run(base.clone()).await.unwrap();
        assert_eq!(out.stdout, "abcd");
        assert!(out.stdout_truncated);
        let err = runner
            .run(ProcessInput {
                output_mode: OutputMode::Error,
                ..base
            })
            .await
            .unwrap_err();
        assert!(matches!(err, VcsError::VcsProcessOutputLimitError(_)));
    }

    #[tokio::test]
    async fn times_out_and_reports_missing_executables() {
        let runner = SystemProcessRunner::new();
        let err = runner
            .run(ProcessInput {
                operation: "test".into(),
                command: "sleep".into(),
                args: vec!["5".into()],
                cwd: ".".into(),
                timeout_ms: Some(50),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, VcsError::VcsProcessTimeoutError(_)));
        let err = runner
            .run(ProcessInput {
                operation: "test".into(),
                command: "t3rs-no-such-binary".into(),
                cwd: ".".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(is_missing_executable(&err));
    }

    #[tokio::test]
    async fn index_lock_failures_get_a_user_facing_detail() {
        let runner = SystemProcessRunner::new();
        let err = runner
            .run(ProcessInput {
                operation: "test".into(),
                command: "git".into(),
                args: vec![
                    "-c".into(),
                    "alias.x=!echo \"fatal: Unable to create '/r/.git/index.lock': File exists.\" >&2; exit 128".into(),
                    "x".into(),
                ],
                cwd: ".".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        let VcsError::VcsProcessExitError(err) = err else {
            panic!("exit error")
        };
        assert_eq!(err.detail, GIT_INDEX_LOCKED_DETAIL);
        assert_eq!(err.retryable, Some(true));
    }
}
