//! Git remote spellings: which host and repository a remote names, and the key both are stored
//! under.

use std::sync::LazyLock;

use regex::Regex;
use url::Url;

use crate::text::{decode_uri_component, encode_uri_component, host, hostname};

macro_rules! regex {
    ($pattern:expr) => {
        LazyLock::new(|| Regex::new($pattern).expect("valid pattern"))
    };
}
pub(crate) use regex;

/// Git's `<helper>::<address>` remote form, which names a transport helper rather than a host.
static GIT_REMOTE_HELPER: LazyLock<Regex> = regex!(r"(?is)^\s*([a-z][a-z0-9+.-]*)::(.*)$");
static URL_REMOTE: LazyLock<Regex> = regex!(r"(?i)^(?:ssh|https?|git)://");
static WINDOWS_DRIVE: LazyLock<Regex> = regex!(r"(?i)^[a-z]:");
static SCP_HOST_AND_PATH: LazyLock<Regex> = regex!(
    r"(?i)^(?:[^-@/\\:\s][^/\\:\s]*@)?(\[[0-9a-f:.]+\]|[^@:/\\\s\[\]]+):/?((?:[^/\s]| )+(?:/+(?:[^/\s]| )+)+)$"
);
static UNPARSED_URL: LazyLock<Regex> = regex!(r"^([a-z][a-z0-9+.-]*)://(?:([^/?#]*)@)?([^?#]*)");
static SCP_SSH_REMOTE: LazyLock<Regex> = regex!(r"^[^-@/\\:\s][^/\\:\s]*@[^@:/]+:");
// The `(?!:)` after the colon is checked by hand: `::` names a remote helper.
static USERLESS_SCP_SSH_REMOTE: LazyLock<Regex> =
    regex!(r"^([^@:/\\\s-][^@:/\\\s]+):/?(?:[^/\s]| )+(?:/+(?:[^/\s]| )+)*/*$");
static MULTIPLE_SLASHES: LazyLock<Regex> = regex!(r"/+");
static TRAILING_PORT: LazyLock<Regex> = regex!(r":\d+$");

fn strip_git_suffix(path: &str) -> &str {
    let length = path.len();
    if length >= 4
        && path.is_char_boundary(length - 4)
        && path[length - 4..].eq_ignore_ascii_case(".git")
    {
        &path[..length - 4]
    } else {
        path
    }
}

fn canonical_path_segment(segment: &str) -> String {
    match decode_uri_component(segment) {
        // Lowercase before encoding: lowercasing the escape `%C3%84` never reaches the `Ä` it names.
        Some(decoded) => encode_uri_component(&decoded.to_lowercase()).to_lowercase(),
        None => segment.to_lowercase(),
    }
}

/// A repository path in one lower-case spelling. Remotes, browsers and agents escape a name
/// differently (`a%20(b)`, `a%20%28b%29`, `a (b)`), and keys built from them are compared as text.
pub fn canonical_repository_path(path: &str) -> String {
    path.split('/')
        .map(canonical_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

fn lower_case_remote(value: &str, drop_suffix: bool) -> String {
    let trimmed = value.trim().trim_end_matches('/');
    let kept = if drop_suffix {
        strip_git_suffix(trimmed)
    } else {
        trimmed
    };
    kept.to_lowercase()
}

/// A remote's host and repository path, lower case and without a port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRemoteRepository {
    pub host: String,
    pub path: String,
}

/// The host and repository path a remote names, or `None` for a remote that names no host, such
/// as a local path or a helper's `<helper>::<address>`. Most hosts serve `name.git` as `name`, so
/// the path drops that suffix unless `keep_git_suffix` asks for the name as written.
pub fn parse_git_remote_repository(
    value: &str,
    keep_git_suffix: bool,
) -> Option<GitRemoteRepository> {
    if GIT_REMOTE_HELPER.is_match(value) {
        return None;
    }
    let drop_suffix = |path: &str| -> String {
        if keep_git_suffix {
            path.to_owned()
        } else {
            strip_git_suffix(path).to_owned()
        }
    };
    let normalized = lower_case_remote(value, false);

    if URL_REMOTE.is_match(&normalized) {
        // Apply suffix policy to the path: `.git` may sit before a query or fragment.
        let url = Url::parse(&value.trim().to_lowercase()).ok()?;
        let path = canonical_repository_path(url.path().trim_end_matches('/'));
        let segments: Vec<&str> = path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();
        let host_name = hostname(&url);
        if !host_name.is_empty() && segments.len() > 1 {
            return Some(GitRemoteRepository {
                host: host_name,
                path: drop_suffix(&segments.join("/"))
                    .trim_end_matches('/')
                    .to_owned(),
            });
        }
    }

    // A userless one-letter prefix is a Windows drive, not an SCP host.
    if WINDOWS_DRIVE.is_match(&normalized) {
        return None;
    }
    let captures = SCP_HOST_AND_PATH.captures(&normalized)?;
    let scp_host = captures.get(1)?.as_str();
    let scp_path = captures.get(2)?.as_str();
    if scp_host.is_empty() || scp_path.is_empty() {
        return None;
    }
    let path = drop_suffix(&canonical_repository_path(
        &MULTIPLE_SLASHES.replace_all(scp_path, "/"),
    ))
    .trim_end_matches('/')
    .to_owned();
    if !scp_host.starts_with('[') {
        return Some(GitRemoteRepository {
            host: scp_host.to_owned(),
            path,
        });
    }
    // Spell an IPv6 host as the URL branch does, so `[::1]:a/b` and `ssh://[::1]/a/b` share a key.
    let url = Url::parse(&format!("ssh://{scp_host}")).ok()?;
    Some(GitRemoteRepository {
        host: hostname(&url),
        path,
    })
}

/// `host/path` for a remote that names a host, otherwise the remote itself, lower case. A host
/// that spells repositories differently over SSH or treats `.git` literally has its registry's
/// `repository_key_from_remote` rewrite this, so persisted keys come from that, not from here.
pub fn normalize_git_remote_url(value: &str) -> String {
    // Key a helper's address, which may carry a login, under the helper.
    if let Some(helper) = GIT_REMOTE_HELPER.captures(value) {
        return format!(
            "{}::{}",
            helper[1].to_lowercase(),
            normalize_git_remote_url(&helper[2])
        );
    }
    if let Some(repository) = parse_git_remote_repository(value, false) {
        return format!("{}/{}", repository.host, repository.path);
    }
    // The key is shown to clients and persisted, so a URL it cannot parse keeps only what names
    // the repository: no password, query or fragment, and a user only over SSH.
    let remote = lower_case_remote(value, true);
    let Some(url) = UNPARSED_URL.captures(&remote) else {
        return remote;
    };
    let scheme = url.get(1).map_or("", |m| m.as_str());
    let userinfo = url.get(2).map_or("", |m| m.as_str());
    let rest = url.get(3).map_or("", |m| m.as_str());
    let user = userinfo.split(':').next().unwrap_or("");
    let login = if scheme == "ssh" && !user.is_empty() {
        format!("{user}@")
    } else {
        String::new()
    };
    lower_case_remote(&format!("{scheme}://{login}{rest}"), true)
}

/// `None` unless the remote is `host:path`, with no user. Git reads that as SSH too, leaving the
/// user to ssh config. A single letter is a Windows drive and `::` names a remote helper.
pub fn userless_scp_remote_host(remote_url: &str) -> Option<String> {
    let trimmed = remote_url.trim();
    let captures = USERLESS_SCP_SSH_REMOTE.captures(trimmed)?;
    let host = captures.get(1)?;
    if trimmed[host.end() + 1..].starts_with(':') {
        return None;
    }
    Some(host.as_str().to_owned())
}

pub fn is_ssh_remote_url(remote_url: &str) -> bool {
    let trimmed = remote_url.trim();
    SCP_SSH_REMOTE.is_match(trimmed)
        || trimmed.to_lowercase().starts_with("ssh://")
        || userless_scp_remote_host(trimmed).is_some()
}

/// A git remote's host, as `recognize_remote` reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRemoteHost {
    /// Trimmed.
    pub remote_url: String,
    /// Lower case. Keeps the port of an HTTP remote, never an SSH one.
    pub host: String,
    /// `host` without its port.
    pub hostname: String,
}

fn has_bracketed_host(text: &str) -> bool {
    let host_start = text.find("@[").map_or(0, |at| at + 1);
    text[host_start..].starts_with('[')
        && text
            .get(host_start + 1..)
            .is_some_and(|rest| rest.contains(']'))
}

// Follows Git's connect.c split (brackets on remote and host part) and ssh's last-"@" split.
fn scp_remote_host(remote: &str) -> Option<&str> {
    let colon = remote.find(':')?;
    if remote.contains("://") {
        return None;
    }
    if remote.find('/').is_some_and(|slash| slash < colon) {
        return None;
    }
    let user_host = &remote[..colon];
    if has_bracketed_host(remote) || has_bracketed_host(user_host) {
        return None;
    }
    if user_host.starts_with('-') || remote[colon + 1..].starts_with('-') {
        return None;
    }
    let at = user_host.rfind('@')?;
    if at == 0 {
        return None;
    }
    let host = &user_host[at + 1..];
    (!host.trim().is_empty()).then_some(host)
}

/// `None` when the remote names no host, such as a local path.
pub fn parse_git_remote_host(remote_url: &str) -> Option<GitRemoteHost> {
    let trimmed = remote_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let scp_host = scp_remote_host(trimmed)
        .map(str::to_owned)
        .or_else(|| userless_scp_remote_host(trimmed));
    let host_name = match scp_host {
        Some(scp) => scp.to_lowercase(),
        None => {
            let url = Url::parse(trimmed).ok()?;
            (if url.scheme() == "ssh" {
                hostname(&url)
            } else {
                host(&url)
            })
            .to_lowercase()
        }
    };
    if host_name.is_empty() {
        return None;
    }
    let bare = match Url::parse(&format!("https://{host_name}")) {
        Ok(url) if url.host_str().is_some() => hostname(&url).to_lowercase(),
        _ => TRAILING_PORT.replace(&host_name, "").to_lowercase(),
    };
    Some(GitRemoteHost {
        remote_url: trimmed.to_owned(),
        host: host_name,
        hostname: bare,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository(value: &str) -> Option<(String, String)> {
        parse_git_remote_repository(value, false).map(|r| (r.host, r.path))
    }

    #[test]
    fn canonicalizes_every_escape_spelling_alike() {
        assert_eq!(canonical_repository_path("Acme/A%20(B)"), "acme/a%20(b)");
        assert_eq!(
            canonical_repository_path("acme/a%20%28b%29"),
            "acme/a%20(b)"
        );
        assert_eq!(canonical_repository_path("acme/a (b)"), "acme/a%20(b)");
        assert_eq!(canonical_repository_path("x/%C3%84"), "x/%c3%a4");
        assert_eq!(canonical_repository_path("x/%ZZ"), "x/%zz");
    }

    #[test]
    fn reads_url_and_scp_remotes() {
        let expected = Some(("github.com".to_owned(), "t3tools/t3code".to_owned()));
        assert_eq!(
            repository("https://github.com/T3Tools/t3code.git"),
            expected
        );
        assert_eq!(repository("git@github.com:T3Tools/t3code.git"), expected);
        assert_eq!(
            repository("ssh://git@github.com:22/T3Tools/t3code.git/"),
            expected
        );
        assert_eq!(repository("github.com:T3Tools/t3code"), expected);
        assert_eq!(
            repository("https://user:pw@github.com/T3Tools/t3code.git?x=1#frag"),
            expected
        );
        assert_eq!(repository("git://github.com/T3Tools/t3code"), expected);
        assert_eq!(
            repository("git@gitlab.com:group/sub/project.git"),
            Some(("gitlab.com".to_owned(), "group/sub/project".to_owned()))
        );
    }

    #[test]
    fn keeps_the_git_suffix_on_request() {
        assert_eq!(
            parse_git_remote_repository("git@ssh.dev.azure.com:v3/Org/Proj/Repo.git", true),
            Some(GitRemoteRepository {
                host: "ssh.dev.azure.com".into(),
                path: "v3/org/proj/repo.git".into()
            })
        );
    }

    #[test]
    fn names_no_host_for_local_paths_and_helpers() {
        assert_eq!(repository("/srv/git/repo.git"), None);
        assert_eq!(repository("C:\\repos\\project"), None);
        assert_eq!(repository("c:/repos/project"), None);
        assert_eq!(repository("codecommit::us-east-1://repo"), None);
        assert_eq!(repository("https://github.com/onlyowner"), None);
    }

    #[test]
    fn spells_ipv6_hosts_one_way() {
        assert_eq!(repository("[::1]:a/b"), repository("ssh://[::1]/a/b"));
        assert!(repository("[::1]:a/b").is_some());
    }

    #[test]
    fn normalizes_remote_urls_to_keys() {
        assert_eq!(
            normalize_git_remote_url("git@GitHub.com:Owner/Repo.git"),
            "github.com/owner/repo"
        );
        assert_eq!(normalize_git_remote_url("/Local/Path.git/"), "/local/path");
        assert_eq!(
            normalize_git_remote_url("codecommit::https://User@Host/Repo.git"),
            "codecommit::https://host/repo"
        );
        assert_eq!(
            normalize_git_remote_url("ssh://Me:pw@Host/repo.git?x#y"),
            "ssh://me@host/repo"
        );
        assert_eq!(
            normalize_git_remote_url("https://tok@Host/repo"),
            "https://host/repo"
        );
    }

    #[test]
    fn tells_ssh_remotes() {
        assert!(is_ssh_remote_url("git@github.com:a/b.git"));
        assert!(is_ssh_remote_url("SSH://github.com/a/b"));
        assert!(is_ssh_remote_url("myhost:a/b"));
        assert!(!is_ssh_remote_url("https://github.com/a/b"));
        assert!(!is_ssh_remote_url("c:/a/b"));
        assert_eq!(userless_scp_remote_host("helper::address"), None);
        assert_eq!(
            userless_scp_remote_host("host:repo").as_deref(),
            Some("host")
        );
    }

    #[test]
    fn reads_remote_hosts() {
        let http = parse_git_remote_host(" https://Git.Example.com:8443/a/b.git ").unwrap();
        assert_eq!(http.remote_url, "https://Git.Example.com:8443/a/b.git");
        assert_eq!(http.host, "git.example.com:8443");
        assert_eq!(http.hostname, "git.example.com");
        let ssh = parse_git_remote_host("ssh://git@Example.com:2222/a/b").unwrap();
        assert_eq!(
            (ssh.host.as_str(), ssh.hostname.as_str()),
            ("example.com", "example.com")
        );
        let scp = parse_git_remote_host("git@GitHub.com:a/b.git").unwrap();
        assert_eq!(scp.host, "github.com");
        let userless = parse_git_remote_host("gh-work:a/b").unwrap();
        assert_eq!(userless.host, "gh-work");
        assert!(parse_git_remote_host("/srv/repo").is_none());
        assert!(parse_git_remote_host("   ").is_none());
        assert!(parse_git_remote_host("-oProxyCommand=x@host:a/b").is_none());
    }
}
