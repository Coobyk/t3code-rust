//! GitHub and GitHub Enterprise.

use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{PullRequestAction, SourceControlProviderInfo, SourceControlProviderKind};
use url::Url;

use crate::definition::*;
use crate::git_remote::{regex, GitRemoteHost};
use crate::text::{decode_url_path_segment, encode_uri_component, hostname};

pub const KIND: &str = "github";

static CHECKOUT_COMMAND: LazyLock<Regex> = regex!(r"(?i)^gh\s+pr\s+checkout\s+(.+)$");
static CHANGE_REQUEST_REFERENCE: LazyLock<Regex> =
    regex!(r"(?is)^https?://[^/?#\s]+/[^/\s]+/[^/\s]+/pull/(\d+)(?:[/?#].*)?$");
// GitHub Enterprise Server runs on any hostname, so the `<owner>/<repo>/pull/<n>` route alone
// identifies a GitHub pull request.
static CHANGE_REQUEST_PATH: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/pull/([0-9]+)(?:/|$)");
static COMMIT_PATH: LazyLock<Regex> =
    regex!(r"(?i)^/([^/]+/[^/]+)/(?:commit|pull/[0-9]+/commits)/([0-9a-f]+)/?$");
static ISSUE_PATH: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/issues/([0-9]+)(?:/|$)");
static REPOSITORY_PAGE_PATH: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/(?:tree|blob)/[^/]");
static NAME_SEGMENT: LazyLock<Regex> = regex!(r"^[A-Za-z0-9_.-]+$");
static CLOSE_COMMAND: LazyLock<Regex> =
    regex!(r"(?-u:\b)gh\s+(?:pr\s+(?:merge|close)|stack\s+merge)(?-u:\b)");
// `new` is gh's alias for `create`.
static CREATE_COMMAND: LazyLock<Regex> = regex!(r"(?-u:\b)gh\s+pr\s+(?:create|new)(?-u:\b)");

pub fn is_github_host(host_name: &str) -> bool {
    let host = host_name.to_lowercase();
    host == "github.com"
        || host.ends_with(".ghe.com")
        || host.split('.').any(|label| label == "github")
}

fn is_repository_path(repository: &str) -> bool {
    let segments: Vec<&str> = repository.split('/').collect();
    // GitHub owner and repository names are only these characters, so nothing here can be an
    // encoded dot segment, query or fragment that URL parsing would reinterpret.
    segments.len() == 2
        && segments
            .iter()
            .all(|segment| NAME_SEGMENT.is_match(segment) && *segment != "." && *segment != "..")
}

/// Signing in through the forge app lifts the per-user API rate limit to the app's.
pub const APP_SIGN_IN: SourceControlAppSignIn = SourceControlAppSignIn {
    app_name: "T3 Code for GitHub",
    hosts: &["github.com"],
    install_url: "https://github.com/apps/t3-code-for-github/installations/new",
    revoke_url: "https://github.com/settings/apps/authorizations",
};

// Only hosts where a credential is what decides the answer belong here: signed
// `objects.githubusercontent.com` links load on their own.
const WEB_HOSTS: [&str; 2] = ["github.com", "www.github.com"];
const RAW_HOST: &str = "raw.githubusercontent.com";
const LFS_HOST: &str = "media.githubusercontent.com";
pub const CREDENTIALED_MEDIA_HOSTS: [&str; 4] =
    ["github.com", "www.github.com", RAW_HOST, LFS_HOST];

static ATTACHMENT_PATH: LazyLock<Regex> = regex!(r"^/user-attachments/assets/[A-Za-z0-9_-]+$");
static LEGACY_ATTACHMENT_PATH: LazyLock<Regex> =
    regex!(r"^/[^/]+/[^/]+/assets/[0-9]+/[A-Za-z0-9_-]+$");
/// `blob` and `raw` both address file bytes; `raw` is the one the token is honoured on.
static REPOSITORY_FILE: LazyLock<Regex> = regex!(r"(?s)^/([^/]+)/([^/]+)/(?:raw|blob)/(.*[^/])$");
/// GitHub rejects 40-hex branch and tag names, and serves no SHA-256 repositories.
static COMMIT_SHA: LazyLock<Regex> = regex!(r"^[0-9a-f]{40}$");

pub(crate) fn media_file_name(path: &str, fallback: &str) -> String {
    let segment = path.rsplit('/').next().unwrap_or("");
    let name: String = decode_url_path_segment(segment)
        .chars()
        .filter(|character| !character.is_control() && *character != '\\' && *character != '/')
        .collect();
    if name.is_empty() {
        fallback.to_owned()
    } else {
        name
    }
}

fn media(fetch_url: String, kind: Option<MediaKind>, immutable: bool) -> SourceControlMediaUrl {
    let path = Url::parse(&fetch_url)
        .map(|url| url.path().to_owned())
        .unwrap_or_default();
    SourceControlMediaUrl {
        file_name: media_file_name(&path, "github-media"),
        fetch_url,
        kind,
        immutable,
    }
}

/// A branch or tag can move; a raw file is fixed only when read at a full commit SHA.
fn raw_file(fetch_url: String) -> SourceControlMediaUrl {
    let path = Url::parse(&fetch_url)
        .map(|url| url.path().to_owned())
        .unwrap_or_default();
    let immutable = COMMIT_SHA.is_match(path.split('/').nth(3).unwrap_or(""));
    media(fetch_url, None, immutable)
}

fn search(url: &Url) -> String {
    url.query()
        .filter(|query| !query.is_empty())
        .map(|query| format!("?{query}"))
        .unwrap_or_default()
}

/// Where GitHub serves a Git LFS object; a raw read of an LFS-tracked file returns its pointer.
pub fn lfs_media_url(raw_url: &str) -> Option<String> {
    let url = Url::parse(raw_url).ok()?;
    (url.scheme() == "https" && hostname(&url).to_lowercase() == RAW_HOST)
        .then(|| format!("https://{LFS_HOST}/media{}{}", url.path(), search(&url)))
}

pub fn media_url(url: &Url) -> Option<SourceControlMediaUrl> {
    if url.scheme() != "https" {
        return None;
    }
    let host = hostname(url).to_lowercase();
    if host == RAW_HOST {
        return Some(raw_file(format!(
            "https://{host}{}{}",
            url.path(),
            search(url)
        )));
    }
    if host == LFS_HOST {
        return Some(media(
            format!("https://{host}{}{}", url.path(), search(url)),
            None,
            false,
        ));
    }
    if !WEB_HOSTS.contains(&host.as_str()) {
        return None;
    }
    if ATTACHMENT_PATH.is_match(url.path()) {
        return Some(media(
            format!("https://github.com{}", url.path()),
            Some(MediaKind::Unknown),
            true,
        ));
    }
    if LEGACY_ATTACHMENT_PATH.is_match(url.path()) {
        return Some(media(
            format!("https://github.com{}", url.path()),
            None,
            true,
        ));
    }
    let file = REPOSITORY_FILE.captures(url.path())?;
    Some(raw_file(format!(
        "https://{RAW_HOST}/{}/{}/{}",
        &file[1], &file[2], &file[3]
    )))
}

pub fn raw_file_url(repository_url: &str, sha: &str, path: &str) -> Option<String> {
    if !COMMIT_SHA.is_match(sha) {
        return None;
    }
    let path = path
        .split('/')
        .map(encode_uri_component)
        .collect::<Vec<_>>()
        .join("/");
    let url = Url::parse(&format!("{repository_url}/raw/{sha}/{path}")).ok()?;
    media_url(&url).map(|_| url.to_string())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GitHub;

impl SourceControlDefinition for GitHub {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind(KIND)
    }
    fn label(&self) -> &'static str {
        "GitHub"
    }
    fn search_keywords(&self) -> &'static [&'static str] {
        &["ghes", "enterprise"]
    }
    fn credentials(&self) -> Option<SourceControlHostCredentials> {
        Some(SourceControlHostCredentials {
            cli_name: "gh",
            cli_label: "GitHub CLI",
            login_command: "gh auth login",
            token_env_var: "GH_TOKEN",
            token_access: "read and write access to pull requests and contents",
            new_token_path: "/settings/personal-access-tokens/new",
            app_sign_in: Some(APP_SIGN_IN),
        })
    }
    fn repository_path_hint(&self) -> &'static str {
        "owner/repo"
    }
    fn public_host(&self) -> Option<&'static str> {
        Some("github.com")
    }
    fn publish_description(&self) -> &'static str {
        "github.com"
    }
    fn publish_host(&self, _signed_in_host: Option<&str>) -> String {
        "github.com".to_owned()
    }
    fn new_repository_owner(&self, account: Option<&str>) -> Option<Option<String>> {
        Some(account.map(str::to_owned))
    }
    fn default_clone_transport(&self) -> CloneTransport {
        CloneTransport::Https
    }
    fn change_request_url(&self, input: &ChangeRequestUrlInput) -> Option<String> {
        if input.number < 1 {
            return None;
        }
        if let Some(web_url) = input.web_url.as_deref().filter(|web| !web.is_empty()) {
            return Some(change_request_url_below(
                web_url,
                &format!("pull/{}", input.number),
            ));
        }
        if !is_repository_path(&input.repository) {
            return None;
        }
        let base = Url::parse(&remote_web_origin(&input.host, input.remote_url.as_deref())).ok()?;
        Some(
            base.join(&format!("/{}/pull/{}", input.repository, input.number))
                .ok()?
                .to_string(),
        )
    }
    fn commit_url(&self, input: &CommitUrlInput) -> Option<String> {
        is_repository_path(&input.repository)
            .then(|| build_commit_url(input, "commit"))
            .flatten()
    }
    // A known project's host can be any GitHub Enterprise Server name.
    fn parse_commit_url(&self, url: &Url, known: bool) -> Option<CommitLink> {
        (known || is_github_host(&hostname(url)))
            .then(|| parse_commit_path(url, &COMMIT_PATH))
            .flatten()
    }
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl> {
        parse_change_request_path(url, &CHANGE_REQUEST_PATH)
    }
    // `/issues/` is too generic a path to believe from a host that is not GitHub's, unless a
    // known project's host vouches for it as a GitHub Enterprise Server.
    fn parse_issue_url(&self, url: &Url, known: bool) -> Option<IssueLink> {
        (known || is_github_host(&hostname(url)))
            .then(|| parse_issue_path(url, &ISSUE_PATH))
            .flatten()
    }
    fn repository_url_from_page(&self, url: &Url, _known: bool) -> Option<String> {
        is_github_host(&hostname(url))
            .then(|| repository_url_from_page_path(url, &REPOSITORY_PAGE_PATH))
            .flatten()
    }
    // GitHub writes every bare reference through `/issues/`, including pull requests.
    fn change_request_url_from_reference_autolink(&self, url: &Url) -> Option<String> {
        if !is_github_host(&hostname(url)) {
            return None;
        }
        let captures = ISSUE_PATH.captures(url.path())?;
        let mut candidate = url.clone();
        candidate.set_path(&format!("/{}/pull/{}", &captures[1], &captures[2]));
        Some(candidate.to_string())
    }
    fn change_request_actions(&self) -> &'static [PullRequestAction] {
        use PullRequestAction::*;
        &[
            Merge,
            Ready,
            Draft,
            Close,
            Reopen,
            DeleteBranch,
            UpdateBranch,
            EnableAutoMerge,
            DisableAutoMerge,
            Revert,
            ApproveWorkflows,
        ]
    }
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        Some(format!("gh pr checkout {}", change_request.number))
    }
    fn change_request_close_command(&self) -> Option<&'static Regex> {
        Some(&CLOSE_COMMAND)
    }
    fn change_request_create_command(&self) -> Option<&'static Regex> {
        Some(&CREATE_COMMAND)
    }
    // Bot accounts have no profile page; GraphQL reports their logins without the `[bot]` suffix.
    fn author_profile_url(
        &self,
        login: &str,
        is_bot: Option<bool>,
        repository_url: &str,
    ) -> Option<String> {
        if is_bot == Some(true) || login.ends_with("[bot]") {
            return None;
        }
        let base = Url::parse(repository_url).ok()?;
        Some(
            base.join(&format!("/{}", encode_uri_component(login)))
                .ok()?
                .to_string(),
        )
    }
    fn hard_line_breaks(&self) -> bool {
        true
    }
    fn change_request_checks_url(&self, change_request_url: &str) -> Option<String> {
        Some(format!(
            "{}/checks",
            change_request_url.trim_end_matches('/')
        ))
    }
    // Before servers reported their actions, GitHub was the only host they acted on from a list.
    fn change_request_actions_when_unreported(&self) -> &'static [PullRequestAction] {
        use PullRequestAction::*;
        &[Close, Merge, Ready, Reopen]
    }
    // One search reads every repository on the host.
    fn change_request_list_scope(&self) -> ChangeRequestListScope {
        ChangeRequestListScope::Host
    }
    fn checkout_command_argument(&self, input: &str) -> Option<String> {
        CHECKOUT_COMMAND
            .captures(input)
            .map(|captures| captures[1].trim().to_owned())
    }
    fn is_change_request_reference(&self, url: &str) -> bool {
        CHANGE_REQUEST_REFERENCE.is_match(url)
    }
    fn is_change_request_in_repository(
        &self,
        identity: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool {
        is_change_request_in_project_repository(
            &project_change_request_host(Some(identity), KIND),
            identity,
            link,
        )
    }
    fn can_read_change_request_on_host(
        &self,
        identity: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool {
        is_change_request_on_project_host(
            &project_change_request_host(Some(identity), KIND),
            identity,
            link,
        )
    }
    fn checkout_change_request_host(&self, identity: &ProjectIdentity) -> Option<String> {
        Some(project_change_request_host(Some(identity), KIND))
    }
    fn change_request_head_ref(&self, number: u64) -> Option<String> {
        Some(format!("refs/pull/{number}/head"))
    }
    // `*.ghe.com` is GitHub Enterprise Cloud with data residency, one subdomain per enterprise.
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        is_github_host(&remote.hostname).then(|| SourceControlProviderInfo {
            kind: provider_kind(KIND),
            name: if remote.hostname == "github.com" {
                "GitHub"
            } else {
                "GitHub Self-Hosted"
            }
            .to_owned(),
            base_url: format!("https://{}", remote.host),
        })
    }
    fn media_url(&self, url: &Url) -> Option<SourceControlMediaUrl> {
        media_url(url)
    }
    fn raw_file_url(&self, repository_url: &str, sha: &str, path: &str) -> Option<String> {
        raw_file_url(repository_url, sha, path)
    }
    fn settings_fields(&self) -> &'static [SettingsField] {
        HOST_CREDENTIAL_SETTINGS_FIELDS
    }
}
