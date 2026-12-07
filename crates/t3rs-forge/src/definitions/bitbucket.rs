//! Bitbucket Cloud and self-hosted Bitbucket.

use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{PullRequestAction, SourceControlProviderInfo, SourceControlProviderKind};
use url::Url;

use super::gitlab::with_canonical_key;
use crate::definition::*;
use crate::git_remote::{regex, GitRemoteHost};
use crate::text::{hostname, http_url};

pub const KIND: &str = "bitbucket";

static SAFE_SHELL_ARGUMENT: LazyLock<Regex> = regex!(r"^[A-Za-z0-9._/@+=,-]+$");
static REPOSITORY_NAME: LazyLock<Regex> = regex!(r"^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$");
static CHANGE_REQUEST_PATH: LazyLock<Regex> =
    regex!(r"^/([^/]+/[^/]+)/pull-requests/([0-9]+)(?:/|$)");
static COMMIT_PATH: LazyLock<Regex> = regex!(r"(?i)^/([^/]+/[^/]+)/commits/([0-9a-f]+)/?$");
static REPOSITORY_PAGE_PATH: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/src/[^/]");
// Bitbucket Cloud clones over SSH from these hosts but names every repository on `bitbucket.org`.
static CLOUD_SSH_HOST_KEY: LazyLock<Regex> = regex!(r"^(?:alt)?ssh\.bitbucket\.org/([^/]+/[^/]+)$");

fn canonical_key(key: &str) -> Option<String> {
    CLOUD_SSH_HOST_KEY
        .captures(key)
        .map(|captures| format!("bitbucket.org/{}", &captures[1]))
}

pub fn is_bitbucket_host(host_name: &str) -> bool {
    let host = host_name.to_lowercase();
    host == "bitbucket.org"
        || host.ends_with(".bitbucket.org")
        || host.split('.').any(|label| label == "bitbucket")
}

const SETTINGS: &[SettingsField] = &[
    SettingsField {
        key: "accessToken",
        title: "Access token",
        description: "Scoped to one repository, project, or workspace. Create it in that item's Bitbucket settings.",
        secret: true,
        hidden: false,
        placeholder: None,
    },
    SettingsField {
        key: "email",
        title: "Atlassian account email",
        description: "With an API token instead of an access token.",
        secret: false,
        hidden: false,
        placeholder: Some("you@example.com"),
    },
    SettingsField {
        key: "apiToken",
        title: "API token",
        description: "Reaches every repository your Atlassian account can. Give it read and write access to repositories and pull requests, plus read:user:bitbucket and read:workspace:bitbucket.",
        secret: true,
        hidden: false,
        placeholder: None,
    },
];

#[derive(Debug, Clone, Copy, Default)]
pub struct Bitbucket;

impl SourceControlDefinition for Bitbucket {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind(KIND)
    }
    fn label(&self) -> &'static str {
        "Bitbucket"
    }
    fn repository_path_hint(&self) -> &'static str {
        "workspace/repository"
    }
    fn public_host(&self) -> Option<&'static str> {
        Some("bitbucket.org")
    }
    fn publish_description(&self) -> &'static str {
        "bitbucket.org"
    }
    fn publish_host(&self, _signed_in_host: Option<&str>) -> String {
        "bitbucket.org".to_owned()
    }
    // The signed-in account does not identify a workspace.
    fn new_repository_owner(&self, _account: Option<&str>) -> Option<Option<String>> {
        None
    }
    fn default_clone_transport(&self) -> CloneTransport {
        CloneTransport::Ssh
    }
    fn change_request_url(&self, input: &ChangeRequestUrlInput) -> Option<String> {
        Some(
            match input.web_url.as_deref().filter(|web| !web.is_empty()) {
                Some(web_url) => {
                    change_request_url_below(web_url, &format!("pull-requests/{}", input.number))
                }
                None => format!(
                    "https://{}/{}/pull-requests/{}",
                    input.host, input.repository, input.number
                ),
            },
        )
    }
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl> {
        is_bitbucket_host(&hostname(url))
            .then(|| parse_change_request_path(url, &CHANGE_REQUEST_PATH))
            .flatten()
    }
    fn commit_url(&self, input: &CommitUrlInput) -> Option<String> {
        build_commit_url(input, "commits")
    }
    fn parse_commit_url(&self, url: &Url, _known: bool) -> Option<CommitLink> {
        is_bitbucket_host(&hostname(url))
            .then(|| parse_commit_path(url, &COMMIT_PATH))
            .flatten()
    }
    fn repository_url_from_page(&self, url: &Url, _known: bool) -> Option<String> {
        is_bitbucket_host(&hostname(url))
            .then(|| repository_url_from_page_path(url, &REPOSITORY_PAGE_PATH))
            .flatten()
    }
    // No endpoint reopens a declined pull request, and nothing documented moves one in or out of
    // draft, so neither is offered rather than failing when pressed.
    fn change_request_actions(&self) -> &'static [PullRequestAction] {
        &[PullRequestAction::Merge, PullRequestAction::Close]
    }
    // Bitbucket has no checkout CLI.
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        let repository = change_request.head_repository_name_with_owner.as_deref()?;
        (REPOSITORY_NAME.is_match(repository) && SAFE_SHELL_ARGUMENT.is_match(&change_request.head_branch)).then(|| {
            format!(
                "git clone --single-branch --branch {} https://bitbucket.org/{repository}.git t3code-pr-{}",
                change_request.head_branch, change_request.number
            )
        })
    }
    fn is_change_request_reference(&self, reference: &str) -> bool {
        http_url(reference).is_some_and(|url| self.parse_change_request_url(&url).is_some())
    }
    // Cloud also clones from `ssh.bitbucket.org` and `altssh.bitbucket.org`.
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        if remote.hostname == "bitbucket.org" || remote.hostname.ends_with(".bitbucket.org") {
            Some(SourceControlProviderInfo {
                kind: provider_kind(KIND),
                name: "Bitbucket".to_owned(),
                base_url: "https://bitbucket.org".to_owned(),
            })
        } else if remote.hostname.split('.').any(|label| label == "bitbucket") {
            Some(SourceControlProviderInfo {
                kind: provider_kind(KIND),
                name: "Bitbucket Self-Hosted".to_owned(),
                base_url: format!("https://{}", remote.host),
            })
        } else {
            None
        }
    }
    fn repository_key_from_remote(&self, key: &str) -> Option<String> {
        canonical_key(key).map(|key| key.strip_suffix(".git").map(str::to_owned).unwrap_or(key))
    }
    fn canonical_repository_key(&self, key: &str) -> Option<String> {
        canonical_key(key)
    }
    fn is_change_request_in_repository(
        &self,
        saved: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool {
        let identity = with_canonical_key(saved, canonical_key);
        is_change_request_in_project_repository(
            &project_change_request_host(Some(&identity), KIND),
            &identity,
            link,
        )
    }
    fn can_read_change_request_on_host(
        &self,
        saved: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool {
        let identity = with_canonical_key(saved, canonical_key);
        is_change_request_on_project_host(
            &project_change_request_host(Some(&identity), KIND),
            &identity,
            link,
        )
    }
    fn settings_fields(&self) -> &'static [SettingsField] {
        SETTINGS
    }
}
