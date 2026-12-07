//! GitCafe.

use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{PullRequestAction, SourceControlProviderInfo, SourceControlProviderKind};
use url::Url;

use crate::definition::*;
use crate::git_remote::{regex, GitRemoteHost};
use crate::text::{decode_uri_component, hostname, is_js_space};

pub const KIND: &str = "gitcafe";

/// GitCafe has no self-hosted installs: production and staging are its only hosts.
const HOSTS: [&str; 2] = ["git.cafe", "staging.git.cafe"];

/// GitCafe serves pull requests at `/pull/<n>` and redirects the older `/pulls/<n>` there.
static CHANGE_REQUEST_PATH: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/pulls?/([0-9]+)(?:/|$)");
static COMMIT_PATH: LazyLock<Regex> = regex!(r"(?i)^/([^/]+/[^/]+)/commit/([0-9a-f]+)/?$");
static ISSUE_PATH: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/issues/([0-9]+)(?:/|$)");
static REPOSITORY_PAGE_PATH: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/(?:tree|blob)/[^/]");
static CHECKOUT_COMMAND: LazyLock<Regex> = regex!(r"(?i)^cafe\s+pr\s+checkout\s+(\S.*)$");
static CLOSE_COMMAND: LazyLock<Regex> =
    regex!(r"(?-u:\b)cafe\s+(?:pr|stack)\s+(?:merge|close)(?-u:\b)");

fn is_gitcafe_host(host_name: &str) -> bool {
    HOSTS.contains(&host_name.to_lowercase().as_str())
}

fn parse_change_request(url: &Url) -> Option<ParsedChangeRequestUrl> {
    is_gitcafe_host(&hostname(url))
        .then(|| parse_change_request_path(url, &CHANGE_REQUEST_PATH))
        .flatten()
}

pub fn decode_gitcafe_path(path: &str) -> Option<String> {
    let segments = path
        .split('/')
        .map(decode_uri_component)
        .collect::<Option<Vec<_>>>()?;
    if segments
        .iter()
        .any(|segment| segment.chars().any(|c| is_js_space(c) || c == '/'))
    {
        return None;
    }
    Some(segments.join("/"))
}

pub fn parse_pull_request_url(value: &str) -> Option<ParsedChangeRequestUrl> {
    parse_change_request(&Url::parse(value).ok()?)
}

pub fn canonicalize_pull_request_url(value: &str) -> String {
    let Some(parsed) = parse_pull_request_url(value) else {
        return value.to_owned();
    };
    GitCafe
        .change_request_url(&ChangeRequestUrlInput {
            host: parsed.link.host,
            repository: parsed.link.repository,
            number: parsed.link.number,
            ..Default::default()
        })
        .unwrap_or_else(|| value.to_owned())
}

const SETTINGS: &[SettingsField] = &[SettingsField {
    key: "token",
    title: "Token",
    description: "A git.cafe token, used before CAFE_TOKEN and the cafe login, so GitCafe works without the CLI signed in.",
    secret: true,
    hidden: false,
    placeholder: None,
}];

#[derive(Debug, Clone, Copy, Default)]
pub struct GitCafe;

impl SourceControlDefinition for GitCafe {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind(KIND)
    }
    fn label(&self) -> &'static str {
        "GitCafe"
    }
    fn repository_path_hint(&self) -> &'static str {
        "owner/repo"
    }
    // Escaped and plain spellings of one remote must select, and list, the same repository.
    fn repository_selector(&self, identity: &ProjectIdentity) -> Option<String> {
        let path = default_repository_selector(identity).unwrap_or_default();
        let decoded = decode_gitcafe_path(&path)?;
        let selector = decoded.strip_suffix(".git").unwrap_or(&decoded);
        (!selector.is_empty()).then(|| selector.to_owned())
    }
    fn public_host(&self) -> Option<&'static str> {
        Some("git.cafe")
    }
    fn publish_description(&self) -> &'static str {
        "git.cafe"
    }
    fn publish_host(&self, _signed_in_host: Option<&str>) -> String {
        "git.cafe".to_owned()
    }
    fn new_repository_owner(&self, account: Option<&str>) -> Option<Option<String>> {
        account
            .filter(|account| !account.is_empty())
            .map(|account| Some(account.to_owned()))
    }
    fn default_clone_transport(&self) -> CloneTransport {
        CloneTransport::Ssh
    }
    fn change_request_url(&self, input: &ChangeRequestUrlInput) -> Option<String> {
        Some(
            match input.web_url.as_deref().filter(|web| !web.is_empty()) {
                Some(web_url) => {
                    change_request_url_below(web_url, &format!("pulls/{}", input.number))
                }
                None => format!(
                    "https://{}/{}/pulls/{}",
                    input.host, input.repository, input.number
                ),
            },
        )
    }
    // `/pull/` and `/pulls/` are GitHub's and Forgejo's shapes too, so only GitCafe's own hosts
    // claim them.
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl> {
        parse_change_request(url)
    }
    fn parse_issue_url(&self, url: &Url, _known: bool) -> Option<IssueLink> {
        let link = is_gitcafe_host(&hostname(url))
            .then(|| parse_issue_path(url, &ISSUE_PATH))
            .flatten()?;
        let scope = decode_gitcafe_path(&link.scope)?.to_lowercase();
        (!scope.is_empty()).then(|| IssueLink { scope, ..link })
    }
    fn commit_url(&self, input: &CommitUrlInput) -> Option<String> {
        build_commit_url(input, "commit")
    }
    fn parse_commit_url(&self, url: &Url, _known: bool) -> Option<CommitLink> {
        is_gitcafe_host(&hostname(url))
            .then(|| parse_commit_path(url, &COMMIT_PATH))
            .flatten()
    }
    fn repository_url_from_page(&self, url: &Url, _known: bool) -> Option<String> {
        is_gitcafe_host(&hostname(url))
            .then(|| repository_url_from_page_path(url, &REPOSITORY_PAGE_PATH))
            .flatten()
    }
    fn change_request_actions(&self) -> &'static [PullRequestAction] {
        use PullRequestAction::*;
        &[Ready, Draft, Close, Reopen, Merge, UpdateBranch]
    }
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        Some(format!("cafe pr checkout {}", change_request.number))
    }
    fn change_request_close_command(&self) -> Option<&'static Regex> {
        Some(&CLOSE_COMMAND)
    }
    fn checkout_command_argument(&self, input: &str) -> Option<String> {
        CHECKOUT_COMMAND
            .captures(input)
            .map(|captures| captures[1].trim().to_owned())
    }
    fn is_change_request_reference(&self, url: &str) -> bool {
        parse_pull_request_url(url).is_some()
    }
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        HOSTS
            .contains(&remote.hostname.as_str())
            .then(|| SourceControlProviderInfo {
                kind: provider_kind(KIND),
                name: "GitCafe".to_owned(),
                base_url: format!("https://{}", remote.hostname),
            })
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
    fn settings_fields(&self) -> &'static [SettingsField] {
        SETTINGS
    }
}
