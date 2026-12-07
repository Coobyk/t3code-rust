//! Frozen for migrations 050 and 064: the change-request URL parsing and key normalization they
//! shipped with. Migrations are history, so they must not follow the live source-control hosts.

use std::sync::LazyLock;

use regex::Regex;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThreadPullRequestKey {
    pub host: String,
    pub repository: String,
    pub number: i64,
}

struct FrozenLink {
    host: String,
    repository: String,
    number: i64,
    authority: Option<String>,
}

const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("static pattern compiles")
}

static AZURE_SSH: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^(?:ssh\.dev\.azure\.com|vs-ssh\.visualstudio\.com)/v3/([^/]+)/([^/]+)/([^/]+)$")
});
static VISUAL_STUDIO: LazyLock<Regex> = LazyLock::new(|| {
    regex(r"^([^.]+)\.visualstudio\.com/(?:defaultcollection/)?([^/]+)/_git/([^/]+)$")
});
static GIT_CAFE: LazyLock<Regex> = LazyLock::new(|| regex(r"^/([^/]+/[^/]+)/pulls?/(\d+)(?:/|$)"));
static GITHUB: LazyLock<Regex> = LazyLock::new(|| regex(r"^/([^/]+/[^/]+)/pull/(\d+)(?:/|$)"));
static FORGEJO: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^/([^/]+(?:/[^/]+)+)/pulls/(\d+)(?:/|$)"));
static GITLAB: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^/([^/]+(?:/[^/]+)+)/-/merge_requests/(\d+)(?:/|$)"));
static BITBUCKET: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^/([^/]+/[^/]+)/pull-requests/(\d+)(?:/|$)"));
static AZURE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^/((?:[^/]+/)*_git/[^/]+)/pullrequest/(\d+)(?:/|$)"));

fn canonical_repository_key(key: &str) -> String {
    let key = AZURE_SSH.replace(key, "dev.azure.com/$1/$2/_git/$3");
    VISUAL_STUDIO
        .replace(&key, "dev.azure.com/$1/$2/_git/$3")
        .into_owned()
}

fn is_host_of(hostname: &str, apex: &str, label: &str) -> bool {
    hostname == apex
        || hostname.ends_with(&format!(".{apex}"))
        || hostname.split('.').any(|part| part == label)
}

fn claim(host: &str, pattern: &Regex, path: &str) -> Option<Option<FrozenLink>> {
    let captures = pattern.captures(path)?;
    let repository = captures.get(1).map_or("", |m| m.as_str());
    let number = captures.get(2).and_then(|m| m.as_str().parse::<i64>().ok());
    Some(match number {
        Some(number) if !repository.is_empty() && number > 0 && number <= MAX_SAFE_INTEGER => {
            Some(FrozenLink {
                host: host.to_owned(),
                repository: repository.to_lowercase(),
                number,
                authority: None,
            })
        }
        _ => None,
    })
}

/// Host with its explicit port, as `URL.host` reports it.
fn authority(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_lowercase();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

fn parse_change_request_url(target_url: &str) -> Option<FrozenLink> {
    let url = Url::parse(target_url).ok()?;
    if url.scheme() != "https" && url.scheme() != "http" {
        return None;
    }
    let host = url.host_str()?.to_lowercase();
    let path = url.path();

    if host == "git.cafe" || host == "staging.git.cafe" {
        if let Some(link) = claim(&host, &GIT_CAFE, path) {
            return link;
        }
    } else {
        if is_host_of(&host, "github.com", "github") {
            if let Some(link) = claim(&host, &GITHUB, path) {
                return link;
            }
        }
        if let Some(link) = claim(&host, &FORGEJO, path) {
            return link.map(|link| FrozenLink {
                authority: Some(authority(&url)),
                ..link
            });
        }
        if let Some(link) = claim(&host, &GITLAB, path) {
            return link;
        }
        if is_host_of(&host, "bitbucket.org", "bitbucket") {
            if let Some(link) = claim(&host, &BITBUCKET, path) {
                return link;
            }
        }
    }
    let link = claim(&host, &AZURE, path).flatten()?;
    Some(if url.port().is_none() {
        link
    } else {
        FrozenLink {
            authority: Some(authority(&url)),
            ..link
        }
    })
}

fn normalize(link: &FrozenLink) -> ThreadPullRequestKey {
    let canonical = canonical_repository_key(&format!(
        "{}/{}",
        link.authority
            .as_deref()
            .unwrap_or(&link.host)
            .trim()
            .to_lowercase(),
        link.repository.trim().to_lowercase()
    ));
    let (host, repository) = canonical
        .split_once('/')
        .unwrap_or((canonical.as_str(), ""));
    ThreadPullRequestKey {
        host: host.to_owned(),
        repository: repository.to_owned(),
        number: link.number,
    }
}

pub(crate) fn legacy_thread_pull_request_key(
    repository: &str,
    number: i64,
    url: &str,
) -> ThreadPullRequestKey {
    if let Some(parsed) = parse_change_request_url(url).filter(|parsed| parsed.number == number) {
        let canonical = canonical_repository_key(&format!("{}/{}", parsed.host, parsed.repository));
        if parsed.authority.is_some() || canonical.starts_with("dev.azure.com/") {
            return normalize(&parsed);
        }
    }
    let host = Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.trim().to_lowercase()))
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "unknown".to_owned());
    ThreadPullRequestKey {
        host,
        repository: repository.trim().to_lowercase(),
        number,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(host: &str, repository: &str, number: i64) -> ThreadPullRequestKey {
        ThreadPullRequestKey {
            host: host.into(),
            repository: repository.into(),
            number,
        }
    }

    #[test]
    fn github_links_keep_the_stored_repository() {
        assert_eq!(
            legacy_thread_pull_request_key(
                " Owner/Repo ",
                7,
                "https://github.com/Owner/Repo/pull/7"
            ),
            key("github.com", "owner/repo", 7)
        );
    }

    #[test]
    fn forgejo_links_use_the_url_authority_and_path() {
        assert_eq!(
            legacy_thread_pull_request_key(
                "x/y",
                3,
                "https://Code.Example.com:8443/Team/App/pulls/3"
            ),
            key("code.example.com:8443", "team/app", 3)
        );
    }

    #[test]
    fn visual_studio_links_canonicalize_to_azure() {
        assert_eq!(
            legacy_thread_pull_request_key(
                "ignored",
                12,
                "https://org.visualstudio.com/Project/_git/Repo/pullrequest/12"
            ),
            key("dev.azure.com", "org/project/_git/repo", 12)
        );
    }

    #[test]
    fn unparseable_urls_fall_back_to_unknown_host() {
        assert_eq!(
            legacy_thread_pull_request_key("a/b", 1, "not a url"),
            key("unknown", "a/b", 1)
        );
    }

    #[test]
    fn a_mismatched_number_ignores_the_parsed_link() {
        assert_eq!(
            legacy_thread_pull_request_key("a/b", 2, "https://forge.example/a/b/pulls/9"),
            key("forge.example", "a/b", 2)
        );
    }
}
