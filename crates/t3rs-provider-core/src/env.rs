//! Provider process environments. Port of upstream `instanceEnvironment.ts`,
//! `pathExpansion.ts` and the shared AppImage and vendor-CLI path helpers.

use std::collections::BTreeMap;

use t3rs_contracts::ProviderInstanceConfigEnvironmentItem;

/// A process environment. Sorted, so on Windows an upper-case spelling comes first.
pub type EnvMap = BTreeMap<String, String>;

/// The host facts environment merging depends on. Injected so tests fix them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPlatform {
    pub windows: bool,
    pub home: String,
}

impl HostPlatform {
    pub fn posix(home: impl Into<String>) -> Self {
        Self {
            windows: false,
            home: home.into(),
        }
    }

    pub fn windows(home: impl Into<String>) -> Self {
        Self {
            windows: true,
            home: home.into(),
        }
    }

    /// The running host. An unknown home is empty, which leaves `~` paths relative to root.
    pub fn current() -> Self {
        let windows = cfg!(windows);
        let home = std::env::var(if windows { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
        Self { windows, home }
    }
}

pub fn process_env() -> EnvMap {
    std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// Spawned processes lack shell expansion and would treat literal `~/` paths as relative.
pub fn expand_home_path(value: &str, home: &str) -> String {
    if value == "~" {
        return home.to_owned();
    }
    match value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        Some(rest) => {
            let separator = if home.contains('\\') && !home.contains('/') {
                '\\'
            } else {
                '/'
            };
            let home = home.trim_end_matches(['/', '\\']);
            let rest = rest.trim_start_matches(['/', '\\']);
            if rest.is_empty() {
                home.to_owned()
            } else {
                format!("{home}{separator}{rest}")
            }
        }
        None => value.to_owned(),
    }
}

const HOME_PATH_VARIABLES: [&str; 3] = ["CODEX_HOME", "CLAUDE_CONFIG_DIR", "GROK_HOME"];

/// Expands `~` only for variables that name a provider home.
pub fn expand_home_variable(name: &str, value: &str, home: &str) -> String {
    if HOME_PATH_VARIABLES.contains(&name) {
        expand_home_path(value, home)
    } else {
        value.to_owned()
    }
}

const APPIMAGE_RUNTIME_ENV_KEYS: [&str; 4] = ["APPIMAGE", "APPDIR", "ARGV0", "OWD"];
// ld.so also splits LD_LIBRARY_PATH on semicolons.
const APPIMAGE_PATH_LIKE_ENV: [(&str, &[char]); 4] = [
    ("PATH", &[':']),
    ("LD_LIBRARY_PATH", &[':', ';']),
    ("XDG_DATA_DIRS", &[':']),
    ("GSETTINGS_SCHEMA_DIR", &[':']),
];

struct NormalizedPosixPath<'a> {
    absolute: bool,
    parts: Vec<&'a str>,
}

fn normalize_posix_path(value: &str) -> NormalizedPosixPath<'_> {
    NormalizedPosixPath {
        absolute: value.starts_with('/'),
        parts: value
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect(),
    }
}

fn is_under_app_dir(segment: &str, app_dir: &NormalizedPosixPath<'_>) -> bool {
    let normalized = normalize_posix_path(segment);
    // Where ".." lands depends on symlinks, so such an entry may point outside the mount; keep it.
    if normalized.absolute != app_dir.absolute
        || normalized.parts.len() < app_dir.parts.len()
        || normalized.parts.contains(&"..")
    {
        return false;
    }
    app_dir
        .parts
        .iter()
        .zip(&normalized.parts)
        .all(|(left, right)| left == right)
}

/// AppImage mount paths would make child commands resolve against the mount instead of
/// the user's system.
pub fn strip_appimage_runtime_env(env: &EnvMap) -> EnvMap {
    if !env.contains_key("APPIMAGE") && !env.contains_key("APPDIR") {
        return env.clone();
    }
    let mut scrubbed = env.clone();
    for key in APPIMAGE_RUNTIME_ENV_KEYS {
        scrubbed.remove(key);
    }
    let Some(app_dir) = env.get("APPDIR").filter(|value| !value.is_empty()) else {
        return scrubbed;
    };
    let app_dir = normalize_posix_path(app_dir);
    if app_dir.parts.is_empty() {
        return scrubbed;
    }
    for (key, separators) in APPIMAGE_PATH_LIKE_ENV {
        let Some(value) = scrubbed.get(key) else {
            continue;
        };
        let segments: Vec<&str> = value.split(separators).collect();
        let kept: Vec<&str> = segments
            .iter()
            .copied()
            .filter(|segment| !is_under_app_dir(segment, &app_dir))
            .collect();
        if kept.len() == segments.len() {
            continue;
        }
        if kept.is_empty() {
            scrubbed.remove(key);
        } else {
            // Empty entries mean the current directory; a lone one must stay ":" since "" means none.
            let next = if kept == [""] {
                ":".to_owned()
            } else {
                kept.join(":")
            };
            scrubbed.insert(key.to_owned(), next);
        }
    }
    scrubbed
}

/// Overlays an instance's configured variables on the host environment.
pub fn merge_provider_instance_environment(
    environment: Option<&[ProviderInstanceConfigEnvironmentItem]>,
    base_env: &EnvMap,
    platform: &HostPlatform,
) -> EnvMap {
    // Commands the agent runs inherit this env; the AppImage mount's libraries would shadow the system's.
    let mut next = strip_appimage_runtime_env(base_env);
    for variable in environment.unwrap_or_default() {
        // Windows reads names without regard to case, and a child gets the first spelling in sort
        // order. Upper case sorts first, so the configured value wins even where a spawn merges
        // the parent environment back in.
        let name = if platform.windows {
            let name = variable.name.to_uppercase();
            next.retain(|inherited, _| inherited.to_uppercase() != name);
            name
        } else {
            variable.name.clone()
        };
        // An unresolved secret reference carries no value (the registry resolves it for the
        // provider), and an inherited value of the same name must not stand in for it.
        match &variable.value {
            Some(value) => {
                let value = expand_home_variable(&name, value, &platform.home);
                next.insert(name, value);
            }
            None => {
                next.remove(&name);
            }
        }
    }
    next
}

/// The drivers whose CLI T3 Code can install with the vendor's own script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorCliInstallDriver {
    ClaudeAgent,
    Codex,
    Antigravity,
}

impl VendorCliInstallDriver {
    pub const ALL: [Self; 3] = [Self::ClaudeAgent, Self::Codex, Self::Antigravity];

    pub fn from_driver(driver: &str) -> Option<Self> {
        match driver {
            "claudeAgent" => Some(Self::ClaudeAgent),
            "codex" => Some(Self::Codex),
            "antigravity" => Some(Self::Antigravity),
            _ => None,
        }
    }

    pub fn binary(self) -> &'static str {
        match self {
            Self::ClaudeAgent => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
        }
    }

    /// The vendor's install script. None needs Node or sudo.
    pub fn install_command(self, windows: bool) -> &'static str {
        match (self, windows) {
            (Self::ClaudeAgent, false) => "curl -fsSL https://claude.ai/install.sh | bash",
            (Self::ClaudeAgent, true) => "irm https://claude.ai/install.ps1 | iex",
            // CODEX_NON_INTERACTIVE skips the script's "Start Codex now?" prompt.
            (Self::Codex, false) => {
                "curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh"
            }
            (Self::Codex, true) => {
                "$env:CODEX_NON_INTERACTIVE='1'; irm https://chatgpt.com/codex/install.ps1 | iex"
            }
            (Self::Antigravity, false) => {
                "curl -fsSL https://antigravity.google/cli/install.sh | bash"
            }
            (Self::Antigravity, true) => "irm https://antigravity.google/cli/install.ps1 | iex",
        }
    }

    fn install_directory(self, platform: &HostPlatform, env: &EnvMap) -> String {
        let read = |name: &str| {
            let value = if platform.windows {
                env.iter()
                    .rev()
                    .find(|(key, _)| key.to_uppercase() == name)
                    .map(|(_, value)| value)
            } else {
                env.get(name)
            };
            value
                .map(|value| value.trim())
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        if !platform.windows {
            return format!(
                "{}/.local/bin",
                read("HOME").unwrap_or_else(|| platform.home.clone())
            );
        }
        let profile = read("USERPROFILE").unwrap_or_else(|| platform.home.clone());
        let local_app_data =
            read("LOCALAPPDATA").unwrap_or_else(|| format!("{profile}\\AppData\\Local"));
        match self {
            Self::ClaudeAgent => format!("{profile}\\.local\\bin"),
            Self::Codex => format!("{local_app_data}\\Programs\\OpenAI\\Codex\\bin"),
            Self::Antigravity => format!("{local_app_data}\\agy\\bin"),
        }
    }
}

/// Where each install script puts its CLI, given the env the script runs with.
pub fn vendor_cli_install_directories(platform: &HostPlatform, env: &EnvMap) -> Vec<String> {
    let mut directories = Vec::new();
    for driver in VendorCliInstallDriver::ALL {
        let directory = driver.install_directory(platform, env);
        if !directories.contains(&directory) {
            directories.push(directory);
        }
    }
    directories
}

/// Appends the vendor CLI install folders after PATH's own entries, so a CLI T3 Code just
/// installed resolves by name without a restart and never shadows the user's copy. A
/// PATH-less env stays so. `install_env` locates the folders when `env` is an overlay.
pub fn with_vendor_cli_install_path(
    env: &EnvMap,
    install_env: Option<&EnvMap>,
    platform: &HostPlatform,
) -> EnvMap {
    let key = if platform.windows {
        env.keys().rev().find(|name| name.to_uppercase() == "PATH")
    } else {
        env.keys().find(|name| *name == "PATH")
    };
    let Some(key) = key else {
        return env.clone();
    };
    let current = &env[key];
    let delimiter = if platform.windows { ';' } else { ':' };
    let normalize = |entry: &str| {
        let trimmed = entry.trim_end_matches(['/', '\\']);
        if platform.windows {
            trimmed.to_lowercase()
        } else {
            trimmed.to_owned()
        }
    };
    let present: Vec<String> = current.split(delimiter).map(normalize).collect();
    let missing: Vec<String> = vendor_cli_install_directories(platform, install_env.unwrap_or(env))
        .into_iter()
        .filter(|directory| !present.contains(&normalize(directory)))
        .collect();
    if missing.is_empty() {
        return env.clone();
    }
    let mut next = env.clone();
    let mut path = current.clone();
    for directory in missing {
        path.push(delimiter);
        path.push_str(&directory);
    }
    next.insert(key.clone(), path);
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> EnvMap {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn var(name: &str, value: Option<&str>) -> ProviderInstanceConfigEnvironmentItem {
        ProviderInstanceConfigEnvironmentItem {
            name: name.into(),
            value: value.map(str::to_owned),
            sensitive: Some(false),
            value_redacted: None,
            secret: None,
        }
    }

    #[test]
    fn expands_only_configured_provider_homes() {
        let base = env(&[("CODEX_HOME", "~/.inherited-codex")]);
        let merged = merge_provider_instance_environment(
            Some(&[
                var("CODEX_HOME", Some("~/.account")),
                var("CLAUDE_CONFIG_DIR", Some("~/.account")),
                var("GROK_HOME", Some("~")),
                var("CUSTOM_VALUE", Some("~/.account")),
            ]),
            &base,
            &HostPlatform::posix("/home/ada"),
        );
        assert_eq!(
            merged,
            env(&[
                ("CODEX_HOME", "/home/ada/.account"),
                ("CLAUDE_CONFIG_DIR", "/home/ada/.account"),
                ("GROK_HOME", "/home/ada"),
                ("CUSTOM_VALUE", "~/.account"),
            ])
        );
    }

    #[test]
    fn overrides_keeps_empty_strings_and_drops_unresolved_secrets() {
        let merged = merge_provider_instance_environment(
            Some(&[
                var("OPENROUTER_API_KEY", Some("sk-or-test")),
                var("ANTHROPIC_API_KEY", Some("")),
                var("VAULT_TOKEN", None),
            ]),
            &env(&[
                ("OPENROUTER_API_KEY", "inherited"),
                ("VAULT_TOKEN", "inherited"),
                ("PATH", "/bin"),
            ]),
            &HostPlatform::posix("/home/ada"),
        );
        assert_eq!(
            merged,
            env(&[
                ("OPENROUTER_API_KEY", "sk-or-test"),
                ("ANTHROPIC_API_KEY", ""),
                ("PATH", "/bin"),
            ])
        );
    }

    #[test]
    fn drops_the_appimage_runtime() {
        let app_dir = "/tmp/.mount_T3-CodXXXX";
        let base = env(&[
            ("APPIMAGE", "/home/ada/T3-Code.AppImage"),
            ("APPDIR", app_dir),
            ("ARGV0", "/home/ada/T3-Code.AppImage"),
            ("OWD", "/home/ada"),
            ("PATH", &format!("{app_dir}:{app_dir}/usr/sbin::/usr/bin")),
            (
                "LD_LIBRARY_PATH",
                &format!("{app_dir}/usr/lib;/home/ada/lib:/home/ada/.local/lib"),
            ),
            ("XDG_DATA_DIRS", &format!("{app_dir}/usr/share/:/usr/share")),
            (
                "GSETTINGS_SCHEMA_DIR",
                &format!("{app_dir}/usr/share/glib-2.0/schemas"),
            ),
        ]);
        let merged = merge_provider_instance_environment(
            Some(&[var("CUSTOM_VALUE", Some("set"))]),
            &base,
            &HostPlatform::posix("/home/ada"),
        );
        assert_eq!(
            merged,
            env(&[
                ("PATH", ":/usr/bin"),
                ("LD_LIBRARY_PATH", "/home/ada/lib:/home/ada/.local/lib"),
                ("XDG_DATA_DIRS", "/usr/share"),
                ("CUSTOM_VALUE", "set"),
            ])
        );
    }

    #[test]
    fn replaces_every_spelling_on_windows_only() {
        let configured = [var("Https_Proxy", Some("http://gateway"))];
        let base = env(&[("HTTPS_PROXY", "http://mine"), ("PATH", "/bin")]);
        assert_eq!(
            merge_provider_instance_environment(
                Some(&configured),
                &base,
                &HostPlatform::windows("C:\\Users\\ada")
            ),
            env(&[("HTTPS_PROXY", "http://gateway"), ("PATH", "/bin")])
        );
        assert_eq!(
            merge_provider_instance_environment(
                Some(&configured),
                &base,
                &HostPlatform::posix("/home/ada")
            ),
            env(&[
                ("HTTPS_PROXY", "http://mine"),
                ("Https_Proxy", "http://gateway"),
                ("PATH", "/bin"),
            ])
        );
        assert_eq!(
            merge_provider_instance_environment(
                Some(&[var("Codex_Home", Some("~/corp"))]),
                &EnvMap::new(),
                &HostPlatform::windows("/home/ada")
            ),
            env(&[("CODEX_HOME", "/home/ada/corp")])
        );
    }

    #[test]
    fn appends_vendor_cli_folders_to_path() {
        let platform = HostPlatform::posix("/home/ada");
        let path =
            |env: &EnvMap| with_vendor_cli_install_path(env, None, &platform)["PATH"].clone();
        assert_eq!(
            path(&env(&[("PATH", "/usr/bin")])),
            "/usr/bin:/home/ada/.local/bin"
        );
        assert_eq!(
            path(&env(&[("PATH", "/home/ada/.local/bin/:/usr/bin")])),
            "/home/ada/.local/bin/:/usr/bin"
        );
        // An empty POSIX PATH entry means the working directory, so it stays.
        assert_eq!(path(&env(&[("PATH", "")])), ":/home/ada/.local/bin");
        assert_eq!(
            path(&env(&[("PATH", "/usr/bin"), ("HOME", "/srv/work")])),
            "/usr/bin:/srv/work/.local/bin"
        );
        // No PATH means the platform default; adding one would hide it.
        assert_eq!(
            with_vendor_cli_install_path(&EnvMap::new(), None, &platform),
            EnvMap::new()
        );
    }

    #[test]
    fn appends_windows_vendor_folders_to_the_spelling_found() {
        let merged = with_vendor_cli_install_path(
            &env(&[
                ("Path", "C:\\Windows;c:\\users\\ada\\.local\\bin"),
                ("USERPROFILE", "C:\\Users\\ada"),
                ("LOCALAPPDATA", "D:\\Local"),
            ]),
            None,
            &HostPlatform::windows("C:\\Users\\ada"),
        );
        assert_eq!(
            merged["Path"],
            "C:\\Windows;c:\\users\\ada\\.local\\bin;D:\\Local\\Programs\\OpenAI\\Codex\\bin;D:\\Local\\agy\\bin"
        );
    }
}
