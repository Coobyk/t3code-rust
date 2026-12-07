//! Child-process plumbing for `codex app-server`: spawning, a bounded stderr
//! tail, and turning an exit into an actionable error.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use super::errors::{AppServerError, TransportOperation};

const STDERR_TAIL_MAX_CHARS: usize = 8_192;
const STDERR_EXCERPT_MAX_CHARS: usize = 512;
const STDERR_DRAIN_GRACE: Duration = Duration::from_millis(250);

/// Appends `chunk`, keeping only the last [`STDERR_TAIL_MAX_CHARS`] characters.
pub fn append_stderr_tail(current: &str, chunk: &str) -> String {
    let mut next = String::with_capacity(current.len() + chunk.len());
    next.push_str(current);
    next.push_str(chunk);
    let count = next.chars().count();
    if count <= STDERR_TAIL_MAX_CHARS {
        return next;
    }
    next.chars().skip(count - STDERR_TAIL_MAX_CHARS).collect()
}

fn strip_vt_control_characters(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' && ch != '\u{9b}' {
            output.push(ch);
            continue;
        }
        let csi = ch == '\u{9b}' || chars.next_if_eq(&'[').is_some();
        if csi {
            // Parameter and intermediate bytes, then one final byte.
            while let Some(next) = chars.next() {
                if ('\u{40}'..='\u{7e}').contains(&next) {
                    break;
                }
            }
        } else if chars.next_if_eq(&']').is_some() {
            // OSC: terminated by BEL or ST.
            while let Some(next) = chars.next() {
                if next == '\u{7}' {
                    break;
                }
                if next == '\u{1b}' {
                    chars.next_if_eq(&'\\');
                    break;
                }
            }
        } else {
            chars.next();
        }
    }
    output
}

// `Error: …`, `TypeError: …`, `Error [ERR_MODULE_NOT_FOUND]: …`, `error: …`, `fatal: …`
fn is_error_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let letters = lower
        .bytes()
        .take_while(|byte| byte.is_ascii_lowercase())
        .count();
    let word = &lower[..letters];
    if !(word.ends_with("error") || word == "fatal") {
        return false;
    }
    let mut rest = &line[letters..];
    let bracket = rest.strip_prefix(" [").or_else(|| rest.strip_prefix('['));
    if let Some(inner) = bracket {
        match inner.find(']') {
            Some(end) if end > 0 => rest = &inner[end + 1..],
            _ => return false,
        }
    }
    match rest.strip_prefix(':') {
        Some(after) => !after.trim_start().is_empty(),
        None => false,
    }
}

fn is_exit_summary(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let trimmed = lower.strip_suffix('.').unwrap_or(&lower);
    let digits = trimmed
        .bytes()
        .rev()
        .take_while(u8::is_ascii_digit)
        .count();
    if digits == 0 {
        return false;
    }
    let before = &trimmed[..trimmed.len() - digits];
    let phrase = before.trim_end();
    if phrase.len() == before.len() {
        return false;
    }
    ["exit status", "exit code", "exited with code"]
        .iter()
        .any(|suffix| {
            phrase.strip_suffix(suffix).is_some_and(|head| {
                head.chars()
                    .next_back()
                    .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'))
            })
        })
}

// Rust panics and aborts end with `note: run with `RUST_BACKTRACE=1` …` after the cause.
fn is_trailing_note(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower
        .strip_prefix("note:")
        .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// Picks the actionable line(s) out of a process's stderr tail.
pub fn stderr_excerpt(tail: &str) -> Option<String> {
    let stripped = strip_vt_control_characters(tail);
    let lines: Vec<String> = stripped
        .split('\n')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect();
    let error_index = lines.iter().rposition(|line| is_error_line(line));
    let cause_index = lines.iter().rposition(|line| !is_trailing_note(line));
    let ends_with_note = cause_index.is_some_and(|index| index < lines.len() - 1);
    let last_is_summary = lines.last().is_some_and(|line| is_exit_summary(line));
    let line_index = match error_index {
        Some(index) if !last_is_summary => index,
        _ if ends_with_note => cause_index?,
        _ => lines.len().checked_sub(1)?,
    };
    let line = &lines[line_index];
    // Wrappers can print the actual failure before their generic exit-status summary,
    // and a Rust panic prints its location on the line before its message.
    let context_lines = if is_exit_summary(line) {
        2
    } else if Some(line_index) == cause_index && ends_with_note {
        1
    } else {
        0
    };
    let excerpt = lines[line_index.saturating_sub(context_lines)..=line_index].join(" | ");
    let count = excerpt.chars().count();
    if count <= STDERR_EXCERPT_MAX_CHARS {
        return Some(excerpt);
    }
    Some(if excerpt != *line {
        let kept: String = excerpt
            .chars()
            .skip(count - (STDERR_EXCERPT_MAX_CHARS - 1))
            .collect();
        format!("…{kept}")
    } else {
        let kept: String = excerpt.chars().take(STDERR_EXCERPT_MAX_CHARS - 1).collect();
        format!("{kept}…")
    })
}

/// Collects the last part of a child's stderr while it runs.
pub struct StderrTail {
    tail: Arc<Mutex<String>>,
    drain: Mutex<Option<JoinHandle<()>>>,
}

impl StderrTail {
    pub fn spawn(mut stderr: ChildStderr) -> Self {
        let tail = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&tail);
        let drain = tokio::spawn(async move {
            let mut buffer = vec![0u8; 4096];
            let mut carry: Vec<u8> = Vec::new();
            loop {
                match stderr.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        carry.extend_from_slice(&buffer[..read]);
                        // Hold back a split UTF-8 sequence for the next chunk.
                        let valid = match std::str::from_utf8(&carry) {
                            Ok(_) => carry.len(),
                            Err(error) if error.error_len().is_none() => error.valid_up_to(),
                            Err(_) => carry.len(),
                        };
                        let text = String::from_utf8_lossy(&carry[..valid]).into_owned();
                        carry.drain(..valid);
                        let mut tail = sink.lock().unwrap();
                        *tail = append_stderr_tail(&tail, &text);
                    }
                }
            }
        });
        Self {
            tail,
            drain: Mutex::new(Some(drain)),
        }
    }

    pub fn read(&self) -> String {
        self.tail.lock().unwrap().clone()
    }

    /// Waits briefly for stderr to reach end-of-file.
    pub async fn await_drained(&self) {
        let drain = self.drain.lock().unwrap().take();
        if let Some(drain) = drain {
            let _ = tokio::time::timeout(STDERR_DRAIN_GRACE, drain).await;
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SpawnOptions {
    pub command: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Option<HashMap<String, String>>,
    /// When false, the child sees only `env`. Defaults to inheriting.
    pub extend_env: Option<bool>,
}

pub struct SpawnedAppServer {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: StderrTail,
    pub pid: Option<u32>,
}

pub fn spawn_app_server(options: &SpawnOptions) -> Result<SpawnedAppServer, AppServerError> {
    let spawn_error = |cause: String| AppServerError::Spawn {
        command: Some(
            std::iter::once(options.command.as_str())
                .chain(options.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" "),
        ),
        cause,
    };
    let mut command = Command::new(&options.command);
    command
        .args(&options.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &options.cwd {
        command.current_dir(cwd);
    }
    if options.extend_env == Some(false) {
        command.env_clear();
    }
    if let Some(env) = &options.env {
        command.envs(env);
    }
    let mut child = command.spawn().map_err(|cause| spawn_error(cause.to_string()))?;
    let pid = child.id();
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(spawn_error("child stdio was not piped".to_owned()));
    };
    Ok(SpawnedAppServer {
        child,
        stdin,
        stdout,
        stderr: StderrTail::spawn(stderr),
        pid,
    })
}

/// Classifies a finished wait on the child into the error pending requests see.
pub fn termination_error(
    status: std::io::Result<std::process::ExitStatus>,
    pid: Option<u32>,
    stderr_tail: &str,
) -> AppServerError {
    match status {
        Err(cause) => AppServerError::Transport {
            operation: TransportOperation::ReadProcessExitStatus,
            pid,
            cause: cause.to_string(),
        },
        Ok(status) => AppServerError::ProcessExited {
            code: status.code(),
            pid,
            stderr: stderr_excerpt(stderr_tail),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_is_bounded() {
        let tail = append_stderr_tail(&"a".repeat(8_000), &"b".repeat(500));
        assert_eq!(tail.chars().count(), 8_192);
        assert!(tail.ends_with(&"b".repeat(500)));
    }

    #[test]
    fn excerpt_prefers_last_error_line() {
        let tail = "file:///x.js:3\n  throw e\n\nError [ERR_MODULE_NOT_FOUND]: Cannot find package 'x'\n    at foo (a.js:1)\n    at bar (b.js:2)\n";
        assert_eq!(
            stderr_excerpt(tail).as_deref(),
            Some("Error [ERR_MODULE_NOT_FOUND]: Cannot find package 'x'")
        );
    }

    #[test]
    fn excerpt_keeps_context_before_exit_summary() {
        let tail = "error: first\nreal failure here\nmore detail\nwrapper: exited with code 3.\n";
        assert_eq!(
            stderr_excerpt(tail).as_deref(),
            Some("real failure here | more detail | wrapper: exited with code 3.")
        );
    }

    #[test]
    fn excerpt_keeps_panic_location_before_note() {
        let tail = "thread 'main' panicked at src/main.rs:4:5:\nboom happened\nnote: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n";
        assert_eq!(
            stderr_excerpt(tail).as_deref(),
            Some("thread 'main' panicked at src/main.rs:4:5: | boom happened")
        );
    }

    #[test]
    fn excerpt_strips_ansi_and_truncates() {
        assert_eq!(
            stderr_excerpt("\u{1b}[31merror:\u{1b}[0m   bad   thing\r\n").as_deref(),
            Some("error: bad thing")
        );
        assert_eq!(stderr_excerpt("  \n"), None);
        let long = format!("error: {}", "x".repeat(600));
        let excerpt = stderr_excerpt(&long).unwrap();
        assert_eq!(excerpt.chars().count(), 512);
        assert!(excerpt.ends_with('…'));
    }
}
