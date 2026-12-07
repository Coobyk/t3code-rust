//! Detects what runs inside a terminal by walking the host process table.

use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;

use super::shell::{windows_powershell_path, Env, Platform};
use super::types::truncate_terminal_label;

pub const DEFAULT_SUBPROCESS_POLL_INTERVAL: Duration = Duration::from_millis(1_000);
pub const MAX_SUBPROCESS_POLL_INTERVAL: Duration = Duration::from_millis(60_000);
/// `ps` and WMI can take seconds on a loaded host and their tables are still valid then; the
/// timeout only ends a query that is truly stuck.
pub const PROCESS_TABLE_QUERY_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubprocessInspectResult {
    pub has_running_subprocess: bool,
    pub child_command: Option<String>,
    /// The terminal's whole process tree, shell included. Empty when the shell is idle.
    pub process_ids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", self.describe())]
pub struct SubprocessCheckError {
    pub command: &'static str,
    pub cause: Option<String>,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout_truncated: bool,
}

impl SubprocessCheckError {
    fn describe(&self) -> String {
        let details: Vec<String> = [
            self.exit_code.map(|code| format!("exit code {code}")),
            self.timed_out.then(|| "timed out".to_string()),
            self.stdout_truncated
                .then(|| "output truncated".to_string()),
        ]
        .into_iter()
        .flatten()
        .collect();
        let suffix = if details.is_empty() {
            String::new()
        } else {
            format!(" ({})", details.join(", "))
        };
        format!(
            "Failed to inspect terminal subprocesses with {}{suffix}",
            self.command
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessTable {
    pub children_by_parent: HashMap<u32, Vec<u32>>,
    pub command_by_id: HashMap<u32, String>,
}

impl ProcessTable {
    pub fn from_processes(processes: impl IntoIterator<Item = ProcessEntry>) -> Self {
        let mut table = Self::default();
        for process in processes {
            table
                .command_by_id
                .insert(process.pid, process.name.trim().to_string());
            table
                .children_by_parent
                .entry(process.ppid)
                .or_default()
                .push(process.pid);
        }
        table
    }

    /// Parses `ps -eo pid=,ppid=,comm=`. The final column can contain spaces; only the first
    /// two tokens are structural.
    pub fn parse_posix(stdout: &str) -> Self {
        Self::from_processes(stdout.lines().filter_map(|line| {
            let line = line.trim_start();
            let (pid, rest) = line.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (ppid, name) = rest.split_once(char::is_whitespace)?;
            let name = name.trim();
            if name.is_empty() {
                return None;
            }
            Some(ProcessEntry {
                pid: pid.parse().ok()?,
                ppid: ppid.parse().ok()?,
                name: name.to_string(),
            })
        }))
    }

    /// Parses `pid|ppid|name` lines from the Windows CIM query.
    pub fn parse_windows(stdout: &str) -> Self {
        Self::from_processes(stdout.lines().filter_map(|line| {
            let mut parts = line.trim().splitn(3, '|');
            let pid: u32 = parts.next()?.parse().ok()?;
            let ppid: u32 = parts.next()?.parse().ok()?;
            (pid > 0).then(|| ProcessEntry {
                pid,
                ppid,
                name: parts.next().unwrap_or("").to_string(),
            })
        }))
    }

    fn children(&self, pid: u32) -> &[u32] {
        self.children_by_parent.get(&pid).map_or(&[], Vec::as_slice)
    }
}

/// Idles at least four times as long as the last query took, so a slow process table never
/// keeps the poll loop busy most of the time.
pub fn subprocess_poll_delay(
    interval: Duration,
    failure_count: u32,
    query_elapsed: Duration,
) -> Duration {
    interval
        .saturating_mul(2u32.saturating_pow(failure_count))
        .max(query_elapsed.saturating_mul(4))
        .min(MAX_SUBPROCESS_POLL_INTERVAL)
}

pub fn normalize_child_command_name(raw: &str, platform: Platform) -> Option<String> {
    let mut trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('(') && trimmed.ends_with(')'))
    {
        trimmed = trimmed[1..trimmed.len() - 1].trim();
    }
    // Process names and macOS `comm` paths can contain spaces ("Google Chrome").
    let separators: &[char] = if platform.is_windows() {
        &['\\', '/']
    } else {
        &['/']
    };
    let base = trimmed.rsplit(separators).next().unwrap_or(trimmed).trim();
    let base = if platform.is_windows() && base.to_lowercase().ends_with(".exe") {
        &base[..base.len() - 4]
    } else {
        base
    };
    (!base.is_empty()).then(|| base.to_string())
}

/// A root with one of these names is still an interactive shell, e.g. after `.bashrc` runs
/// `exec zsh`.
const INTERACTIVE_SHELL_NAMES: &[&str] = &[
    "bash", "zsh", "fish", "sh", "dash", "ksh", "mksh", "tcsh", "csh", "nu",
];

/// Whether the terminal's shell is running a command, and which.
///
/// `foreground_process_group` is `None` when unknown, `Some(group)` when it was read (a
/// `Some(None)`-style "read but unavailable" answer is passed as `Some(0)`).
pub fn derive_subprocess_inspect_result(
    table: &ProcessTable,
    terminal_pid: u32,
    shell: Option<&str>,
    platform: Platform,
    foreground_process_group: Option<u32>,
) -> SubprocessInspectResult {
    let command_name = |pid: u32| {
        normalize_child_command_name(
            table.command_by_id.get(&pid).map_or("", String::as_str),
            platform,
        )
    };
    let shell_name = command_name(terminal_pid);
    // `exec <command>` replaces the shell, leaving the command itself as the root.
    let root_is_command = !platform.is_windows()
        && shell.is_some_and(|shell| {
            shell_name.as_ref().is_some_and(|name| {
                Some(name) != normalize_child_command_name(shell, platform).as_ref()
                    && !INTERACTIVE_SHELL_NAMES.contains(&name.trim_start_matches('-'))
            })
        });
    // Async prompt themes fork childless shell helpers that are not user commands; a foreground
    // job owns the terminal's process group, and an unknown one counts as foreground.
    let child_pid = if root_is_command {
        Some(terminal_pid)
    } else {
        table.children(terminal_pid).iter().copied().find(|pid| {
            shell_name.is_none()
                || command_name(*pid) != shell_name
                || !table.children(*pid).is_empty()
                || foreground_process_group.is_some_and(|group| group != terminal_pid)
        })
    };
    let Some(child_pid) = child_pid else {
        return SubprocessInspectResult {
            has_running_subprocess: false,
            child_command: None,
            process_ids: Vec::new(),
        };
    };
    let mut seen: HashSet<u32> = HashSet::from([terminal_pid]);
    let mut process_ids = vec![terminal_pid];
    let mut pending = vec![terminal_pid];
    while let Some(parent) = pending.pop() {
        for pid in table.children(parent) {
            if seen.insert(*pid) {
                process_ids.push(*pid);
                pending.push(*pid);
            }
        }
    }
    SubprocessInspectResult {
        has_running_subprocess: true,
        child_command: command_name(child_pid).map(|name| truncate_terminal_label(&name)),
        process_ids,
    }
}

/// Field 8 of `/proc/<pid>/stat` is the tty's foreground process group; comm (field 2) may hold
/// spaces or parentheses.
pub fn parse_proc_stat_foreground_process_group(stat: &str) -> Option<i64> {
    let rest = stat.get(stat.rfind(')')? + 2..)?;
    rest.split(' ').nth(5)?.trim().parse().ok()
}

#[derive(Debug)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub timed_out: bool,
    pub stdout_truncated: bool,
}

/// Runs a short diagnostic command with a deadline and an output cap. The child is killed when
/// either is exceeded.
pub async fn run_bounded(
    command: &str,
    args: &[&str],
    timeout: Duration,
    max_output_bytes: usize,
) -> std::io::Result<CommandOutput> {
    let mut child = tokio::process::Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let mut buffer = Vec::new();
    let mut truncated = false;
    let read = async {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            let read = stdout.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            if buffer.len() + read > max_output_bytes {
                truncated = true;
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        if truncated {
            let _ = child.start_kill();
        }
        child.wait().await
    };
    match tokio::time::timeout(timeout, read).await {
        Ok(status) => Ok(CommandOutput {
            code: status?.code(),
            stdout: String::from_utf8_lossy(&buffer).into_owned(),
            timed_out: false,
            stdout_truncated: truncated,
        }),
        Err(_) => Ok(CommandOutput {
            code: None,
            stdout: String::from_utf8_lossy(&buffer).into_owned(),
            timed_out: true,
            stdout_truncated: truncated,
        }),
    }
}

/// Resolve `ps` once; bare-name spawns repeatedly probe long PATHs during one-second polling.
pub fn resolve_posix_ps_command() -> &'static str {
    ["/bin/ps", "/usr/bin/ps"]
        .into_iter()
        .find(|path| std::path::Path::new(path).exists())
        .unwrap_or("ps")
}

fn check_error(command: &'static str, output: &CommandOutput) -> SubprocessCheckError {
    SubprocessCheckError {
        command,
        cause: None,
        exit_code: output.code,
        timed_out: output.timed_out,
        stdout_truncated: output.stdout_truncated,
    }
}

fn spawn_error(command: &'static str, error: std::io::Error) -> SubprocessCheckError {
    SubprocessCheckError {
        command,
        cause: Some(error.to_string()),
        exit_code: None,
        timed_out: false,
        stdout_truncated: false,
    }
}

pub async fn posix_process_table(
    ps_command: &str,
    timeout: Duration,
) -> Result<ProcessTable, SubprocessCheckError> {
    let output = run_bounded(ps_command, &["-eo", "pid=,ppid=,comm="], timeout, 524_288)
        .await
        .map_err(|error| spawn_error("ps", error))?;
    // Reject partial tables; treating them as authoritative would clear process ids and mark
    // terminals idle.
    if output.code != Some(0) || output.timed_out || output.stdout_truncated {
        return Err(check_error("ps", &output));
    }
    Ok(ProcessTable::parse_posix(&output.stdout))
}

const WINDOWS_PROCESS_QUERY: &str = "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); Get-CimInstance Win32_Process -Property ProcessId,ParentProcessId,Name -ErrorAction Stop | ForEach-Object { Write-Output \"$($_.ProcessId)|$($_.ParentProcessId)|$($_.Name)\" }";

pub async fn windows_process_table(
    env: &Env,
    timeout: Duration,
) -> Result<ProcessTable, SubprocessCheckError> {
    let output = run_bounded(
        &windows_powershell_path(env),
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            WINDOWS_PROCESS_QUERY,
        ],
        timeout,
        262_144,
    )
    .await
    .map_err(|error| spawn_error("powershell", error))?;
    if output.code != Some(0) || output.timed_out || output.stdout_truncated {
        return Err(check_error("powershell", &output));
    }
    Ok(ProcessTable::parse_windows(&output.stdout))
}

/// A timed process-table query.
pub struct TimedProcessTable {
    pub table: Result<ProcessTable, SubprocessCheckError>,
    pub elapsed: Duration,
}

pub async fn query_process_table(
    platform: Platform,
    env: &Env,
    timeout: Duration,
) -> TimedProcessTable {
    let started = Instant::now();
    let table = if platform.is_windows() {
        windows_process_table(env, timeout).await
    } else {
        posix_process_table(resolve_posix_ps_command(), timeout).await
    };
    TimedProcessTable {
        table,
        elapsed: started.elapsed(),
    }
}

/// The terminal's foreground process group, when the platform can report it.
pub async fn foreground_process_group(platform: Platform, terminal_pid: u32) -> Option<u32> {
    let group = match platform {
        Platform::Linux => tokio::fs::read_to_string(format!("/proc/{terminal_pid}/stat"))
            .await
            .ok()
            .and_then(|stat| parse_proc_stat_foreground_process_group(&stat)),
        Platform::Darwin => {
            let pid = terminal_pid.to_string();
            run_bounded(
                resolve_posix_ps_command(),
                &["-o", "tpgid=", "-p", &pid],
                Duration::from_secs(1),
                4_096,
            )
            .await
            .ok()
            .filter(|output| output.code == Some(0) && !output.timed_out)
            .and_then(|output| output.stdout.trim().parse::<i64>().ok())
            .filter(|group| *group > 0)
        }
        Platform::Windows => None,
    };
    // An unreadable group still counts as "read": only a foreground group equal to the shell
    // marks a shell-named child as a prompt helper.
    Some(
        group
            .and_then(|group| u32::try_from(group).ok())
            .unwrap_or(0),
    )
}

/// Whether the kernel still line-buffers the terminal's input (`icanon`), which no PTY API
/// reports. `None` when it cannot be determined.
pub async fn canonical_input(platform: Platform, device: Option<&str>) -> Option<bool> {
    let device = device?;
    let flag = match platform {
        Platform::Linux => "-F",
        Platform::Darwin => "-f",
        Platform::Windows => return None,
    };
    let output = run_bounded(
        "stty",
        &[flag, device, "-a"],
        Duration::from_secs(1),
        16_384,
    )
    .await
    .ok()
    .filter(|output| output.code == Some(0) && !output.timed_out)?;
    let mut flags = output.stdout.split(|c: char| c.is_whitespace() || c == ';');
    let mut canonical = None;
    for flag in &mut flags {
        match flag {
            "-icanon" => return Some(false),
            "icanon" => canonical = Some(true),
            _ => {}
        }
    }
    canonical
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(u32, u32, &str)]) -> ProcessTable {
        ProcessTable::from_processes(rows.iter().map(|(pid, ppid, name)| ProcessEntry {
            pid: *pid,
            ppid: *ppid,
            name: name.to_string(),
        }))
    }

    #[test]
    fn parses_ps_output_with_spaces_in_names() {
        let parsed = ProcessTable::parse_posix(
            "    1     0 /sbin/init\n  100     1 zsh\n  101   100 /Applications/Google Chrome\nbad line\n",
        );
        assert_eq!(parsed.command_by_id[&101], "/Applications/Google Chrome");
        assert_eq!(parsed.children_by_parent[&100], vec![101]);
        assert_eq!(parsed.command_by_id.len(), 3);
        let windows =
            ProcessTable::parse_windows("4|0|System\r\n200|4|pwsh.exe\r\n0|0|Idle\r\nx\r\n");
        assert_eq!(windows.command_by_id.len(), 2);
    }

    #[test]
    fn idle_shell_has_no_subprocess() {
        let result = derive_subprocess_inspect_result(
            &table(&[(100, 1, "zsh")]),
            100,
            Some("/bin/zsh"),
            Platform::Linux,
            None,
        );
        assert_eq!(
            result,
            SubprocessInspectResult {
                has_running_subprocess: false,
                child_command: None,
                process_ids: vec![]
            }
        );
    }

    #[test]
    fn reports_child_command_and_whole_tree() {
        let t = table(&[
            (100, 1, "zsh"),
            (101, 100, "/usr/bin/node"),
            (102, 101, "esbuild"),
            (9, 1, "x"),
        ]);
        let result =
            derive_subprocess_inspect_result(&t, 100, Some("/bin/zsh"), Platform::Linux, None);
        assert!(result.has_running_subprocess);
        assert_eq!(result.child_command.as_deref(), Some("node"));
        let mut ids = result.process_ids;
        ids.sort();
        assert_eq!(ids, vec![100, 101, 102]);
    }

    #[test]
    fn shell_named_childless_children_are_prompt_helpers() {
        let t = table(&[(100, 1, "zsh"), (101, 100, "zsh")]);
        let shell = Some("/bin/zsh");
        // Unknown foreground group: not a command.
        assert!(
            !derive_subprocess_inspect_result(&t, 100, shell, Platform::Linux, None)
                .has_running_subprocess
        );
        // The shell owns the foreground: still a helper.
        assert!(
            !derive_subprocess_inspect_result(&t, 100, shell, Platform::Linux, Some(100))
                .has_running_subprocess
        );
        // Another group owns the foreground: a nested interactive shell.
        assert!(
            derive_subprocess_inspect_result(&t, 100, shell, Platform::Linux, Some(101))
                .has_running_subprocess
        );
        // A shell-named child with its own children is a command.
        let nested = table(&[(100, 1, "zsh"), (101, 100, "zsh"), (102, 101, "sleep")]);
        assert!(
            derive_subprocess_inspect_result(&nested, 100, shell, Platform::Linux, None)
                .has_running_subprocess
        );
    }

    #[test]
    fn exec_replaces_the_shell_with_the_command() {
        let t = table(&[(100, 1, "vim")]);
        let result =
            derive_subprocess_inspect_result(&t, 100, Some("/bin/zsh"), Platform::Linux, None);
        assert_eq!(result.child_command.as_deref(), Some("vim"));
        assert_eq!(result.process_ids, vec![100]);
        // `exec zsh` from bash, or a login shell named "-zsh", is still a shell.
        for name in ["zsh", "-fish"] {
            let t = table(&[(100, 1, name)]);
            assert!(
                !derive_subprocess_inspect_result(
                    &t,
                    100,
                    Some("/bin/bash"),
                    Platform::Linux,
                    None
                )
                .has_running_subprocess
            );
        }
        // Windows never treats the root as the command.
        let t = table(&[(100, 1, "node.exe")]);
        assert!(
            !derive_subprocess_inspect_result(&t, 100, Some("pwsh.exe"), Platform::Windows, None)
                .has_running_subprocess
        );
    }

    #[test]
    fn normalizes_command_names() {
        assert_eq!(
            normalize_child_command_name(" [kworker/0:1] ", Platform::Linux).as_deref(),
            Some("0:1")
        );
        assert_eq!(
            normalize_child_command_name("(sd-pam)", Platform::Linux).as_deref(),
            Some("sd-pam")
        );
        assert_eq!(
            normalize_child_command_name("C:\\Tools\\Node.EXE", Platform::Windows).as_deref(),
            Some("Node")
        );
        assert_eq!(normalize_child_command_name("  ", Platform::Linux), None);
    }

    #[test]
    fn parses_foreground_group_and_poll_delay() {
        let stat = "1234 (my (odd) name) S 1 1234 1234 34816 5678 4194304 0 0";
        assert_eq!(parse_proc_stat_foreground_process_group(stat), Some(5678));
        assert_eq!(parse_proc_stat_foreground_process_group("garbage"), None);
        let second = Duration::from_secs(1);
        assert_eq!(subprocess_poll_delay(second, 0, Duration::ZERO), second);
        assert_eq!(
            subprocess_poll_delay(second, 3, Duration::ZERO),
            Duration::from_secs(8)
        );
        assert_eq!(
            subprocess_poll_delay(second, 0, Duration::from_secs(5)),
            Duration::from_secs(20)
        );
        assert_eq!(
            subprocess_poll_delay(second, 30, Duration::ZERO),
            MAX_SUBPROCESS_POLL_INTERVAL
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn queries_the_real_process_table() {
        let timed = query_process_table(
            Platform::current(),
            &Env::new(),
            PROCESS_TABLE_QUERY_TIMEOUT,
        )
        .await;
        let table = timed.table.unwrap();
        assert!(table.command_by_id.contains_key(&std::process::id()));
        let slow = run_bounded(
            "/bin/sh",
            &["-c", "sleep 5"],
            Duration::from_millis(50),
            1024,
        )
        .await
        .unwrap();
        assert!(slow.timed_out);
        let big = run_bounded(
            "/bin/sh",
            &["-c", "yes | head -c 100000"],
            Duration::from_secs(5),
            1024,
        )
        .await
        .unwrap();
        assert!(big.stdout_truncated);
    }
}
