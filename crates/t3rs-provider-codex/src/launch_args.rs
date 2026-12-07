//! How user launch arguments reach each `codex` subcommand.

use std::cmp::Ordering;

use crate::util::{compare_semver_versions, parse_semver, tokenize_cli_args};

pub const T3CODE_CODEX_LAUNCH_ARGS_ENV: &str = "T3CODE_CODEX_LAUNCH_ARGS";

/// The environment override wins over the configured launch arguments.
pub fn resolve_codex_launch_args(launch_args: Option<&str>, env_override: Option<&str>) -> String {
    fn non_blank(value: Option<&str>) -> Option<&str> {
        value.filter(|value| !value.trim().is_empty())
    }
    non_blank(env_override)
        .or(non_blank(launch_args))
        .unwrap_or("")
        .to_owned()
}

/// [`resolve_codex_launch_args`] reading the override from the process environment.
pub fn resolve_codex_launch_args_from_env(launch_args: Option<&str>) -> String {
    let env_override = std::env::var(T3CODE_CODEX_LAUNCH_ARGS_ENV).ok();
    resolve_codex_launch_args(launch_args, env_override.as_deref())
}

pub fn codex_uses_strict_config(launch_args: Option<&str>) -> bool {
    tokenize_cli_args(launch_args)
        .iter()
        .any(|arg| arg == "--strict-config")
}

/// Arguments for `codex app-server`. `strict_config_version` is the installed
/// CLI version when known.
pub fn codex_app_server_args(
    launch_args: Option<&str>,
    strict_config_version: Option<&str>,
) -> Vec<String> {
    let args = tokenize_cli_args(launch_args);
    // Strict config rejects this key before Codex 0.154. Leave unknown versions untouched.
    let set_unload_delay = !args.iter().any(|arg| arg == "--strict-config")
        || strict_config_version.is_some_and(|version| {
            parse_semver(version).is_some()
                && compare_semver_versions(version, "0.154.0") != Ordering::Less
        });
    let mut result = vec!["app-server".to_owned()];
    if set_unload_delay {
        result.push("-c".to_owned());
        result.push("thread_unload_delay_secs=0".to_owned());
    }
    result.extend(args);
    result
}

struct LaunchArgFilter {
    switches: &'static [&'static str],
    value_flags: &'static [&'static str],
    inline_prefixes: &'static [&'static str],
}

const MCP_LIST_FILTER: LaunchArgFilter = LaunchArgFilter {
    switches: &[],
    value_flags: &["--config", "-c", "--enable", "--disable", "--profile", "-p"],
    inline_prefixes: &[
        "--config=",
        "-c=",
        "--enable=",
        "--disable=",
        "--profile=",
        "-p=",
    ],
};

const EXEC_FILTER: LaunchArgFilter = LaunchArgFilter {
    switches: &["--strict-config", "--oss"],
    value_flags: &[
        "--config",
        "-c",
        "--enable",
        "--disable",
        "--local-provider",
        "--profile",
        "-p",
    ],
    inline_prefixes: &[
        "--config=",
        "-c=",
        "--enable=",
        "--disable=",
        "--local-provider=",
        "--profile=",
        "-p=",
    ],
};

fn filter_launch_args(launch_args: Option<&str>, allowed: &LaunchArgFilter) -> Vec<String> {
    let args = tokenize_cli_args(launch_args);
    let mut kept = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let raw = &args[index];
        // `-cfoo=bar` and `-pname` are the attached short forms.
        let arg = match raw.get(..2) {
            Some(flag @ ("-c" | "-p")) if raw.len() > 2 && !raw[2..].starts_with('=') => {
                format!("{flag}={}", &raw[2..])
            }
            _ => raw.clone(),
        };
        if allowed.switches.contains(&arg.as_str()) {
            kept.push(arg);
        } else if allowed.value_flags.contains(&arg.as_str()) {
            if let Some(value) = args.get(index + 1).filter(|value| !value.starts_with('-')) {
                kept.push(arg);
                kept.push(value.clone());
                index += 1;
            }
        } else if allowed
            .inline_prefixes
            .iter()
            .any(|prefix| arg.starts_with(prefix))
        {
            kept.push(arg);
        }
        index += 1;
    }
    kept
}

const MCP_LIST_DISABLED_FEATURES: &[&str] = &["apps", "connectors", "plugins"];
const EXEC_DISABLED_FEATURES: &[&str] = &["apps", "connectors", "plugins", "hooks", "codex_hooks"];

// Codex can apply explicit --enable flags after trailing -c overrides.
fn omit_feature_enables(args: Vec<String>, features: &[&str]) -> Vec<String> {
    let keep: Vec<bool> = args
        .iter()
        .enumerate()
        .map(|(index, arg)| {
            if let Some(feature) = arg.strip_prefix("--enable=") {
                return !features.contains(&feature);
            }
            if arg == "--enable" {
                let next = args.get(index + 1).map(String::as_str).unwrap_or("");
                return !features.contains(&next);
            }
            !(index > 0 && args[index - 1] == "--enable" && features.contains(&arg.as_str()))
        })
        .collect();
    args.into_iter()
        .zip(keep)
        .filter_map(|(arg, keep)| keep.then_some(arg))
        .collect()
}

/// Launch arguments that also apply to `codex exec`.
pub fn codex_exec_launch_args(launch_args: Option<&str>) -> Vec<String> {
    omit_feature_enables(
        filter_launch_args(launch_args, &EXEC_FILTER),
        EXEC_DISABLED_FEATURES,
    )
}

/// Launch arguments that also apply to `codex mcp list`.
pub fn codex_mcp_list_launch_args(launch_args: Option<&str>) -> Vec<String> {
    omit_feature_enables(
        filter_launch_args(launch_args, &MCP_LIST_FILTER),
        MCP_LIST_DISABLED_FEATURES,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_wins_when_non_blank() {
        assert_eq!(
            resolve_codex_launch_args(Some("-c a=1"), Some("  ")),
            "-c a=1"
        );
        assert_eq!(
            resolve_codex_launch_args(Some("-c a=1"), Some("--oss")),
            "--oss"
        );
        assert_eq!(resolve_codex_launch_args(Some(" "), None), "");
    }

    #[test]
    fn app_server_args_respect_strict_config() {
        assert_eq!(
            codex_app_server_args(Some("-c model=x"), None),
            [
                "app-server",
                "-c",
                "thread_unload_delay_secs=0",
                "-c",
                "model=x"
            ]
        );
        assert_eq!(
            codex_app_server_args(Some("--strict-config"), None),
            ["app-server", "--strict-config"]
        );
        assert_eq!(
            codex_app_server_args(Some("--strict-config"), Some("0.153.0")),
            ["app-server", "--strict-config"]
        );
        assert_eq!(
            codex_app_server_args(Some("--strict-config"), Some("0.154.0")),
            [
                "app-server",
                "-c",
                "thread_unload_delay_secs=0",
                "--strict-config"
            ]
        );
        assert_eq!(
            codex_app_server_args(Some("--strict-config"), Some("nightly")),
            ["app-server", "--strict-config"]
        );
        assert!(codex_uses_strict_config(Some("-c a=b --strict-config")));
    }

    #[test]
    fn subcommand_filters() {
        let args = "--strict-config -cmodel=x -p work --enable hooks --enable=apps --enable other --sandbox danger --profile";
        assert_eq!(
            codex_exec_launch_args(Some(args)),
            [
                "--strict-config",
                "-c=model=x",
                "-p",
                "work",
                "--enable",
                "other"
            ]
        );
        assert_eq!(
            codex_mcp_list_launch_args(Some(args)),
            [
                "-c=model=x",
                "-p",
                "work",
                "--enable",
                "hooks",
                "--enable",
                "other"
            ]
        );
        assert_eq!(
            codex_exec_launch_args(Some("--local-provider=ollama --oss -c -x")),
            ["--local-provider=ollama", "--oss"]
        );
    }
}
