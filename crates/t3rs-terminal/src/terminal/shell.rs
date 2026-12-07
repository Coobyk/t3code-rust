//! Shell selection and the environment a terminal shell starts with.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

pub type Env = BTreeMap<String, String>;

/// Tells agents and port discovery which thread a process tree belongs to.
pub const AGENT_THREAD_ENV: &str = "T3CODE_THREAD_ID";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Darwin,
    Windows,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::Darwin
        } else {
            Self::Linux
        }
    }

    pub fn is_windows(self) -> bool {
        self == Self::Windows
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCandidate {
    pub shell: String,
    pub args: Vec<String>,
}

impl ShellCandidate {
    /// The command line shown in logs and spawn errors.
    pub fn format(&self) -> String {
        if self.args.is_empty() {
            self.shell.clone()
        } else {
            format!("{} {}", self.shell, self.args.join(" "))
        }
    }
}

pub fn default_shell(platform: Platform, env: &Env) -> String {
    if platform.is_windows() {
        "pwsh.exe".to_string()
    } else {
        env.get("SHELL")
            .cloned()
            .unwrap_or_else(|| "bash".to_string())
    }
}

/// Reduces a `$SHELL`-style value to an executable path. Quoted paths are unwrapped, an
/// unquoted absolute path with spaces resolves to the longest prefix that is a file, and
/// trailing flags are dropped.
pub fn normalize_shell_command(
    value: Option<&str>,
    platform: Platform,
    is_file: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if platform.is_windows() {
        return Some(trimmed.to_string());
    }
    if let Some(quote) = trimmed.chars().next().filter(|c| matches!(c, '\'' | '"')) {
        if let Some(end) = trimmed[1..].find(quote) {
            let after = &trimmed[end + 2..];
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                let inner = &trimmed[1..=end];
                return (!inner.is_empty()).then(|| inner.to_string());
            }
        }
    }
    if trimmed.starts_with('/') && trimmed.contains(char::is_whitespace) {
        // Unquoted paths are ambiguous; prefer the longest existing file over flag syntax.
        let mut ends: Vec<usize> = Vec::new();
        let mut in_space = false;
        for (index, ch) in trimmed.char_indices() {
            if ch.is_whitespace() {
                if !in_space {
                    ends.push(index);
                }
                in_space = true;
            } else {
                in_space = false;
            }
        }
        for end in std::iter::once(trimmed.len()).chain(ends.into_iter().rev()) {
            if is_file(&trimmed[..end]) {
                return Some(trimmed[..end].to_string());
            }
        }
    }
    // Split before the first whitespace run that precedes a flag.
    let mut head = trimmed;
    let bytes = trimmed.as_bytes();
    for (index, ch) in trimmed.char_indices() {
        if ch.is_whitespace() {
            let rest = trimmed[index..].trim_start();
            if rest.starts_with('-') {
                head = &trimmed[..index];
                break;
            }
        }
    }
    let _ = bytes;
    let head = head.strip_prefix(['\'', '"']).unwrap_or(head);
    let head = head.strip_suffix(['\'', '"']).unwrap_or(head);
    (!head.is_empty()).then(|| head.to_string())
}

fn basename(command: &str, platform: Platform) -> &str {
    let separators: &[char] = if platform.is_windows() {
        &['\\', '/']
    } else {
        &['/']
    };
    command
        .split(separators)
        .rfind(|part| !part.is_empty())
        .unwrap_or(command)
}

fn join_windows_path(parts: &[&str]) -> String {
    parts
        .iter()
        .enumerate()
        .map(|(index, part)| {
            let part = part.trim_end_matches(['\\', '/']);
            if index == 0 {
                part
            } else {
                part.trim_start_matches(['\\', '/'])
            }
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\\")
}

/// PowerShell decodes native output with the console code page (often OEM 437), mangling UTF-8.
const POWERSHELL_UTF8_SETUP: &str =
    "[Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new()";

pub fn shell_candidate(command: Option<&str>, platform: Platform) -> Option<ShellCandidate> {
    let command = command.filter(|c| !c.is_empty())?;
    let name = basename(command, platform).to_lowercase();
    let args: &[&str] = match (platform, name.as_str()) {
        (Platform::Windows, "pwsh.exe" | "powershell.exe") => {
            &["-NoLogo", "-NoExit", "-Command", POWERSHELL_UTF8_SETUP]
        }
        (Platform::Windows, "bash.exe" | "bash") => &["--login", "-i"],
        (Platform::Linux | Platform::Darwin, "zsh") => &["-o", "nopromptsp"],
        // Login shells load ~/.bash_profile, matching macOS terminal startup.
        (Platform::Darwin, "bash") => &["-l"],
        _ => &[],
    };
    Some(ShellCandidate {
        shell: command.to_string(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
    })
}

fn windows_system_root(env: &Env) -> String {
    ["SystemRoot", "windir"]
        .iter()
        .filter_map(|key| env.get(*key))
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .unwrap_or("C:\\Windows")
        .to_string()
}

pub fn windows_powershell_path(env: &Env) -> String {
    join_windows_path(&[
        &windows_system_root(env),
        "System32",
        "WindowsPowerShell",
        "v1.0",
        "powershell.exe",
    ])
}

fn windows_cmd_path(env: &Env) -> String {
    join_windows_path(&[&windows_system_root(env), "System32", "cmd.exe"])
}

/// The shells to try, in order, without duplicates.
///
/// `terminal_shell` is the configured executable path (`T3CODE_TERMINAL_SHELL`): spaces belong
/// to the path, it is not a command line. `requested` is the resolver's answer (usually
/// `$SHELL`).
pub fn resolve_shell_candidates(
    requested: &str,
    platform: Platform,
    env: &Env,
    terminal_shell: Option<&str>,
    is_file: &dyn Fn(&str) -> bool,
) -> Vec<ShellCandidate> {
    let candidate = |command: Option<&str>| shell_candidate(command, platform);
    let normalized = |value: Option<&str>| normalize_shell_command(value, platform, is_file);
    let configured = candidate(terminal_shell.map(str::trim).filter(|s| !s.is_empty()));
    let requested = candidate(normalized(Some(requested)).as_deref());
    let candidates = if platform.is_windows() {
        vec![
            configured,
            requested,
            candidate(Some("pwsh.exe")),
            candidate(Some(&windows_powershell_path(env))),
            candidate(Some("powershell.exe")),
            candidate(env.get("ComSpec").map(String::as_str)),
            candidate(Some(&windows_cmd_path(env))),
            candidate(Some("cmd.exe")),
        ]
    } else {
        vec![
            configured,
            requested,
            candidate(normalized(env.get("SHELL").map(String::as_str)).as_deref()),
            candidate(Some("/bin/zsh")),
            candidate(Some("/bin/bash")),
            candidate(Some("/bin/sh")),
            candidate(Some("zsh")),
            candidate(Some("bash")),
            candidate(Some("sh")),
        ]
    };
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .flatten()
        .filter(|candidate| seen.insert(candidate.format()))
        .collect()
}

/// The tmux/screen/Zellij keys name the multiplexer pane that launched the server, so
/// inheriting them points multiplexer-aware tools at that unrelated pane.
const TERMINAL_ENV_BLOCKLIST: &[&str] = &[
    "PORT",
    "ELECTRON_RENDERER_PORT",
    "ELECTRON_RUN_AS_NODE",
    "TMUX",
    "TMUX_PANE",
    "STY",
    "WINDOW",
    "ZELLIJ",
    "ZELLIJ_SESSION_NAME",
    "ZELLIJ_PANE_ID",
];

fn should_exclude_env_key(key: &str) -> bool {
    let key = key.to_uppercase();
    key.starts_with("T3CODE_")
        || key.starts_with("VITE_")
        || TERMINAL_ENV_BLOCKLIST.contains(&key.as_str())
}

/// Unset names apply as a set (case-insensitively on Windows), so order and duplicates must not
/// count as a change to the shell environment.
pub fn normalized_unset_env(unset: &[String], platform: Platform) -> Vec<String> {
    unset
        .iter()
        .map(|name| {
            if platform.is_windows() {
                name.to_uppercase()
            } else {
                name.clone()
            }
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub fn expand_home_path(value: &str, home: &str) -> String {
    if value == "~" {
        return home.to_string();
    }
    match value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        Some(rest) => Path::new(home).join(rest).to_string_lossy().into_owned(),
        None => value.to_string(),
    }
}

fn expand_home_variable(name: &str, value: &str, home: &str) -> String {
    if matches!(name, "CODEX_HOME" | "CLAUDE_CONFIG_DIR" | "GROK_HOME") {
        expand_home_path(value, home)
    } else {
        value.to_string()
    }
}

fn posix_parts(value: &str) -> (bool, Vec<&str>) {
    (
        value.starts_with('/'),
        value
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect(),
    )
}

/// An AppImage launcher points library and data paths into its mount; a shell that inherits
/// them breaks every system tool it starts.
pub fn strip_appimage_runtime_env(mut env: Env) -> Env {
    if !env.contains_key("APPIMAGE") && !env.contains_key("APPDIR") {
        return env;
    }
    let app_dir = env.get("APPDIR").filter(|dir| !dir.is_empty()).cloned();
    for key in ["APPIMAGE", "APPDIR", "ARGV0", "OWD"] {
        env.remove(key);
    }
    let Some(app_dir) = app_dir else {
        return env;
    };
    let (app_absolute, app_parts) = posix_parts(&app_dir);
    if app_parts.is_empty() {
        return env;
    }
    let under_app_dir = |segment: &str| {
        let (absolute, parts) = posix_parts(segment);
        absolute == app_absolute
            && parts.len() >= app_parts.len()
            && !parts.contains(&"..")
            && app_parts.iter().zip(&parts).all(|(a, b)| a == b)
    };
    for (key, separators) in [
        ("PATH", &[':'][..]),
        ("LD_LIBRARY_PATH", &[':', ';'][..]),
        ("XDG_DATA_DIRS", &[':'][..]),
        ("GSETTINGS_SCHEMA_DIR", &[':'][..]),
    ] {
        let Some(value) = env.get(key) else {
            continue;
        };
        let segments: Vec<&str> = value.split(separators).collect();
        let kept: Vec<&str> = segments
            .iter()
            .copied()
            .filter(|s| !under_app_dir(s))
            .collect();
        if kept.len() == segments.len() {
            continue;
        }
        if kept.is_empty() {
            env.remove(key);
        } else {
            let joined = if kept == [""] {
                ":".to_string()
            } else {
                kept.join(":")
            };
            env.insert(key.to_string(), joined);
        }
    }
    env
}

fn find_key<'a>(env: &'a Env, key: &str, platform: Platform) -> Option<&'a String> {
    if platform.is_windows() {
        env.keys()
            .find(|candidate| candidate.eq_ignore_ascii_case(key))
    } else {
        env.get_key_value(key).map(|(key, _)| key)
    }
}

/// Appends `inherited` entries to `preferred`, dropping empty entries and duplicates.
pub fn merge_path_entries(
    preferred: Option<&str>,
    inherited: Option<&str>,
    platform: Platform,
) -> Option<String> {
    let delimiter = if platform.is_windows() { ';' } else { ':' };
    let mut seen = HashSet::new();
    let merged: Vec<&str> = [preferred, inherited]
        .into_iter()
        .flatten()
        .flat_map(|value| value.split(delimiter))
        .map(|entry| {
            let entry = entry.trim();
            if platform.is_windows() {
                entry.trim_matches('"')
            } else {
                entry
            }
        })
        .filter(|entry| !entry.is_empty() && seen.insert(*entry))
        .collect();
    (!merged.is_empty()).then(|| merged.join(&delimiter.to_string()))
}

pub struct SpawnEnvInput<'a> {
    pub base_env: &'a Env,
    pub runtime_env: Option<&'a Env>,
    pub runtime_unset_env: &'a [String],
    pub platform: Platform,
    pub home: &'a str,
    pub thread_id: &'a str,
    pub app_version: &'a str,
}

/// The environment of a terminal shell: the server's own, minus variables that describe the
/// server rather than the user's machine, plus the session's runtime overrides.
pub fn create_terminal_spawn_env(input: SpawnEnvInput<'_>) -> Env {
    let SpawnEnvInput {
        base_env,
        runtime_env,
        runtime_unset_env,
        platform,
        home,
        thread_id,
        app_version,
    } = input;
    let env_name = |key: &str| {
        if platform.is_windows() {
            key.to_uppercase()
        } else {
            key.to_string()
        }
    };
    let unset: HashSet<String> = runtime_unset_env.iter().map(|key| env_name(key)).collect();
    let mut env = Env::new();
    for (key, value) in base_env {
        if should_exclude_env_key(key) || unset.contains(&env_name(key)) {
            continue;
        }
        if platform.is_windows() {
            let upper = key.to_uppercase();
            if upper == "TERM_PROGRAM" || upper == "TERM_PROGRAM_VERSION" {
                continue;
            }
        }
        env.insert(key.clone(), value.clone());
    }
    // The server inherits its launcher's identity (e.g. Apple_Terminal); shells and tools
    // inside the integrated terminal should see T3 Code instead.
    env.insert("TERM_PROGRAM".into(), "t3code".into());
    env.insert("TERM_PROGRAM_VERSION".into(), app_version.to_string());
    if let Some(runtime_env) = runtime_env {
        for (key, value) in runtime_env {
            let target = find_key(&env, key, platform)
                .cloned()
                .unwrap_or_else(|| key.clone());
            env.insert(target, expand_home_variable(&env_name(key), value, home));
        }
    }
    env.insert(AGENT_THREAD_ENV.into(), thread_id.to_string());
    let has_colorterm = env.get("COLORTERM").is_some_and(|value| !value.is_empty());
    if !has_colorterm && !runtime_env.is_some_and(|env| env.contains_key("COLORTERM")) {
        env.insert("COLORTERM".into(), "truecolor".into());
    }
    // fish 4.1+ can wait 10s at startup for a DA1 reply before a renderer can answer. Skip the
    // query unless the user or provider already chose `query-term` or `no-query-term`.
    let fish_key = find_key(&env, "fish_features", platform)
        .cloned()
        .unwrap_or_else(|| "fish_features".to_string());
    let fish_features = env.get(&fish_key).cloned().unwrap_or_default();
    if !fish_features.contains("query-term") {
        let value = if fish_features.is_empty() {
            "no-query-term".to_string()
        } else {
            format!("{fish_features},no-query-term")
        };
        env.insert(fish_key, value);
    }
    strip_appimage_runtime_env(env)
}

/// Where `execvp` would look for `shell` started in `cwd` with `env`.
pub fn shell_lookup_paths(shell: &str, cwd: &str, env: &Env) -> Vec<PathBuf> {
    let cwd = Path::new(cwd);
    if shell.contains('/') {
        return vec![cwd.join(shell)];
    }
    // With no PATH, execvp searches the system default, never the working directory. A set but
    // empty PATH keeps shell semantics and searches the working directory.
    let path = ["PATH", "Path", "path"]
        .iter()
        .find_map(|key| env.get(*key))
        .map_or("/bin:/usr/bin", String::as_str);
    path.split(':')
        // An empty entry means the working directory.
        .map(|entry| cwd.join(entry.trim_matches('"')).join(shell))
        .collect()
}

/// The first of `paths` that is an executable file.
#[cfg(unix)]
pub fn probe_shell_executable(paths: &[PathBuf]) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    paths
        .iter()
        .find(|path| {
            std::fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .cloned()
}

#[cfg(not(unix))]
pub fn probe_shell_executable(paths: &[PathBuf]) -> Option<PathBuf> {
    paths.iter().find(|path| path.is_file()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn no_files(_: &str) -> bool {
        false
    }

    #[test]
    fn normalizes_shell_commands() {
        let n = |value: &str| normalize_shell_command(Some(value), Platform::Linux, &no_files);
        assert_eq!(n("  /bin/zsh  ").as_deref(), Some("/bin/zsh"));
        assert_eq!(n("/bin/bash --login -i").as_deref(), Some("/bin/bash"));
        assert_eq!(
            n("'/opt/my shell/zsh' -l").as_deref(),
            Some("/opt/my shell/zsh")
        );
        assert_eq!(n("\"\"").as_deref(), None);
        assert_eq!(n("   "), None);
        let exists = |path: &str| path == "/opt/my shell/zsh";
        assert_eq!(
            normalize_shell_command(Some("/opt/my shell/zsh -l"), Platform::Linux, &exists)
                .as_deref(),
            Some("/opt/my shell/zsh")
        );
        assert_eq!(
            normalize_shell_command(
                Some("C:\\Program Files\\pwsh.exe -x"),
                Platform::Windows,
                &no_files
            )
            .as_deref(),
            Some("C:\\Program Files\\pwsh.exe -x")
        );
    }

    #[test]
    fn posix_candidates_are_ordered_and_unique() {
        let candidates = resolve_shell_candidates(
            "/bin/zsh",
            Platform::Linux,
            &env(&[("SHELL", "/usr/bin/fish")]),
            Some(" /opt/my shell/nu "),
            &no_files,
        );
        let formatted: Vec<String> = candidates.iter().map(ShellCandidate::format).collect();
        assert_eq!(
            formatted,
            [
                "/opt/my shell/nu",
                "/bin/zsh -o nopromptsp",
                "/usr/bin/fish",
                "/bin/bash",
                "/bin/sh",
                "zsh -o nopromptsp",
                "bash",
                "sh"
            ]
        );
        let mac = resolve_shell_candidates("bash", Platform::Darwin, &Env::new(), None, &no_files);
        assert_eq!(mac[0].format(), "bash -l");
    }

    #[test]
    fn windows_candidates() {
        let candidates = resolve_shell_candidates(
            "pwsh.exe",
            Platform::Windows,
            &env(&[
                ("SystemRoot", "D:\\Win\\"),
                ("ComSpec", "D:\\Win\\System32\\cmd.exe"),
            ]),
            None,
            &no_files,
        );
        let shells: Vec<&str> = candidates.iter().map(|c| c.shell.as_str()).collect();
        assert_eq!(
            shells,
            [
                "pwsh.exe",
                "D:\\Win\\System32\\WindowsPowerShell\\v1.0\\powershell.exe",
                "powershell.exe",
                "D:\\Win\\System32\\cmd.exe",
                "cmd.exe"
            ]
        );
        assert_eq!(candidates[0].args[..3], ["-NoLogo", "-NoExit", "-Command"]);
        assert_eq!(
            shell_candidate(Some("C:\\Git\\bin\\bash.exe"), Platform::Windows)
                .unwrap()
                .args,
            ["--login", "-i"]
        );
    }

    #[test]
    fn spawn_env_filters_and_overrides() {
        let base = env(&[
            ("PATH", "/usr/bin"),
            ("PORT", "3000"),
            ("TMUX", "x"),
            ("T3CODE_HOME", "/x"),
            ("VITE_DEV", "1"),
            ("TERM_PROGRAM", "Apple_Terminal"),
            ("SECRET", "host"),
            ("EDITOR", "vim"),
        ]);
        let runtime = env(&[("CODEX_HOME", "~/codex"), ("EDITOR", "nano")]);
        let spawn = create_terminal_spawn_env(SpawnEnvInput {
            base_env: &base,
            runtime_env: Some(&runtime),
            runtime_unset_env: &["SECRET".to_string()],
            platform: Platform::Linux,
            home: "/home/u",
            thread_id: "thread-1",
            app_version: "1.2.3",
        });
        assert_eq!(
            spawn,
            env(&[
                ("PATH", "/usr/bin"),
                ("TERM_PROGRAM", "t3code"),
                ("TERM_PROGRAM_VERSION", "1.2.3"),
                ("CODEX_HOME", "/home/u/codex"),
                ("EDITOR", "nano"),
                ("T3CODE_THREAD_ID", "thread-1"),
                ("COLORTERM", "truecolor"),
                ("fish_features", "no-query-term"),
            ])
        );
        let chosen = env(&[
            ("fish_features", "qmark-noglob,query-term"),
            ("COLORTERM", "24bit"),
        ]);
        let spawn = create_terminal_spawn_env(SpawnEnvInput {
            base_env: &chosen,
            runtime_env: None,
            runtime_unset_env: &[],
            platform: Platform::Linux,
            home: "/home/u",
            thread_id: "t",
            app_version: "1",
        });
        assert_eq!(spawn["fish_features"], "qmark-noglob,query-term");
        assert_eq!(spawn["COLORTERM"], "24bit");
    }

    #[test]
    fn windows_env_is_case_insensitive() {
        let base = env(&[
            ("Path", "C:\\bin"),
            ("Secret", "x"),
            ("Term_Program", "vscode"),
        ]);
        let runtime = env(&[("PATH", "C:\\tools")]);
        let spawn = create_terminal_spawn_env(SpawnEnvInput {
            base_env: &base,
            runtime_env: Some(&runtime),
            runtime_unset_env: &["SECRET".to_string()],
            platform: Platform::Windows,
            home: "C:\\Users\\u",
            thread_id: "t",
            app_version: "1",
        });
        assert_eq!(spawn["Path"], "C:\\tools");
        assert!(!spawn.contains_key("PATH") && !spawn.contains_key("Secret"));
        assert!(!spawn.contains_key("Term_Program"));
        assert_eq!(
            normalized_unset_env(&["b".into(), "A".into(), "b".into()], Platform::Windows),
            ["A", "B"]
        );
    }

    #[test]
    fn strips_appimage_paths() {
        let scrubbed = strip_appimage_runtime_env(env(&[
            ("APPIMAGE", "/x/app.AppImage"),
            ("APPDIR", "/tmp/.mount_app"),
            ("ARGV0", "app"),
            (
                "PATH",
                "/tmp/.mount_app/usr/bin:/usr/bin:/tmp/.mount_app/../bin",
            ),
            (
                "LD_LIBRARY_PATH",
                "/tmp/.mount_app/usr/lib;/tmp/.mount_app/lib",
            ),
            ("XDG_DATA_DIRS", "/tmp/.mount_app/share:"),
        ]));
        assert_eq!(
            scrubbed,
            env(&[
                ("PATH", "/usr/bin:/tmp/.mount_app/../bin"),
                ("XDG_DATA_DIRS", ":")
            ])
        );
    }

    #[test]
    fn lookup_paths_follow_execvp() {
        let paths = shell_lookup_paths("zsh", "/work", &env(&[("PATH", "/a::rel")]));
        assert_eq!(
            paths,
            [
                PathBuf::from("/a/zsh"),
                PathBuf::from("/work/zsh"),
                PathBuf::from("/work/rel/zsh")
            ]
        );
        assert_eq!(
            shell_lookup_paths("zsh", "/work", &Env::new()),
            [PathBuf::from("/bin/zsh"), PathBuf::from("/usr/bin/zsh")]
        );
        assert_eq!(
            shell_lookup_paths("./sh", "/work", &Env::new()),
            [PathBuf::from("/work/./sh")]
        );
        assert_eq!(
            merge_path_entries(Some("/a:/b"), Some("/b::/c"), Platform::Linux).as_deref(),
            Some("/a:/b:/c")
        );
    }
}
