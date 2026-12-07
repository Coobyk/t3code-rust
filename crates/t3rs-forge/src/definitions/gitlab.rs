//! GitLab.com and self-managed GitLab.

use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{PullRequestAction, SourceControlProviderInfo, SourceControlProviderKind};
use url::Url;

use crate::definition::*;
use crate::git_remote::{regex, GitRemoteHost};
use crate::text::encode_uri_component;

pub const KIND: &str = "gitlab";

static CHECKOUT_COMMAND: LazyLock<Regex> = regex!(r"(?i)^glab\s+mr\s+checkout\s+(.+)$");
static CHANGE_REQUEST_REFERENCE: LazyLock<Regex> = regex!(
    r"(?is)^https?://[^/?#\s]+/[^/?#\s]+(?:/[^/?#\s]+)+/-/merge_requests/(\d+)(?:[/?#].*)?$"
);
// Self-managed GitLab runs on any hostname and nests projects in groups.
static CHANGE_REQUEST_PATH: LazyLock<Regex> =
    regex!(r"^/([^/]+(?:/[^/]+)+)/-/merge_requests/([0-9]+)(?:/|$)");
static COMMIT_PATH: LazyLock<Regex> = regex!(r"(?i)^/([^/]+(?:/[^/]+)+)/-/commit/([0-9a-f]+)/?$");
// An incident is an issue that GitLab also serves at `/-/issues/incident/<iid>`.
static ISSUE_PATH: LazyLock<Regex> =
    regex!(r"^/([^/]+(?:/[^/]+)+)/-/(?:issues(?:/incident)?|work_items)/([0-9]+)(?:/|$)");
// Every GitLab page inside a project sits below its first `/-/`.
static REPOSITORY_PAGE_PATH: LazyLock<Regex> = regex!(r"^/([^/]+(?:/[^/]+)+?)/-/");
// GitLab.com also serves SSH on port 443 from this host but names every project on `gitlab.com`.
static ALT_SSH_HOST_KEY: LazyLock<Regex> = regex!(r"^altssh\.gitlab\.com/(.+)$");
// `accept` is glab's alias for `merge`.
static CLOSE_COMMAND: LazyLock<Regex> =
    regex!(r"(?-u:\b)glab\s+mr\s+(?:merge|accept|close)(?-u:\b)");
// `new` is glab's alias for `create`.
static CREATE_COMMAND: LazyLock<Regex> = regex!(r"(?-u:\b)glab\s+mr\s+(?:create|new)(?-u:\b)");

fn canonical_key(key: &str) -> Option<String> {
    ALT_SSH_HOST_KEY
        .captures(key)
        .map(|captures| format!("gitlab.com/{}", &captures[1]))
}

// Saved identities reach the predicates as written, so a key from before this mapping still matches.
pub(crate) fn with_canonical_key(
    identity: &ProjectIdentity,
    canonical: impl Fn(&str) -> Option<String>,
) -> ProjectIdentity {
    let mut identity = identity.clone();
    if let Some(key) = identity.canonical_key.as_deref().and_then(canonical) {
        identity.canonical_key = Some(key);
    }
    identity
}

fn web_host(host: &str) -> &str {
    if host == "altssh.gitlab.com" {
        "gitlab.com"
    } else {
        host
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GitLab;

impl SourceControlDefinition for GitLab {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind(KIND)
    }
    fn label(&self) -> &'static str {
        "GitLab"
    }
    fn change_request(&self) -> ChangeRequestTerminology {
        ChangeRequestTerminology {
            short_label: "MR",
            short_label_with_article: "an MR",
            singular: "merge request",
            plural: "merge requests",
        }
    }
    fn repository_path_hint(&self) -> &'static str {
        "group/project"
    }
    fn public_host(&self) -> Option<&'static str> {
        Some("gitlab.com")
    }
    fn publish_description(&self) -> &'static str {
        "gitlab.com"
    }
    fn publish_host(&self, _signed_in_host: Option<&str>) -> String {
        "gitlab.com".to_owned()
    }
    fn new_repository_owner(&self, account: Option<&str>) -> Option<Option<String>> {
        Some(account.map(str::to_owned))
    }
    fn default_clone_transport(&self) -> CloneTransport {
        CloneTransport::Ssh
    }
    fn change_request_url(&self, input: &ChangeRequestUrlInput) -> Option<String> {
        Some(
            match input.web_url.as_deref().filter(|web| !web.is_empty()) {
                Some(web_url) => {
                    change_request_url_below(web_url, &format!("-/merge_requests/{}", input.number))
                }
                None => format!(
                    "{}/{}/-/merge_requests/{}",
                    remote_web_origin(web_host(&input.host), input.remote_url.as_deref()),
                    input.repository,
                    input.number
                ),
            },
        )
    }
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl> {
        parse_change_request_path(url, &CHANGE_REQUEST_PATH)
    }
    fn parse_issue_url(&self, url: &Url, _known: bool) -> Option<IssueLink> {
        // No project is below `/groups/`: a work item there is the group's own, such as an epic.
        if url.path().starts_with("/groups/") {
            return None;
        }
        parse_issue_path(url, &ISSUE_PATH)
    }
    fn commit_url(&self, input: &CommitUrlInput) -> Option<String> {
        build_commit_url(
            &CommitUrlInput {
                host: web_host(&input.host).to_owned(),
                ..input.clone()
            },
            "-/commit",
        )
    }
    fn parse_commit_url(&self, url: &Url, _known: bool) -> Option<CommitLink> {
        parse_commit_path(url, &COMMIT_PATH)
    }
    fn repository_url_from_page(&self, url: &Url, _known: bool) -> Option<String> {
        repository_url_from_page_path(url, &REPOSITORY_PAGE_PATH)
    }
    // `!12` already links the merge request itself; `#12` is always an issue.
    fn change_request_url_from_reference_autolink(&self, url: &Url) -> Option<String> {
        CHANGE_REQUEST_PATH
            .is_match(url.path())
            .then(|| url.to_string())
    }
    fn change_request_actions(&self) -> &'static [PullRequestAction] {
        use PullRequestAction::*;
        &[
            Merge,
            Ready,
            Draft,
            Close,
            Reopen,
            UpdateBranch,
            EnableAutoMerge,
            DisableAutoMerge,
            Revert,
            DeleteBranch,
        ]
    }
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        Some(format!("glab mr checkout {}", change_request.number))
    }
    fn change_request_close_command(&self) -> Option<&'static Regex> {
        Some(&CLOSE_COMMAND)
    }
    fn change_request_create_command(&self) -> Option<&'static Regex> {
        Some(&CREATE_COMMAND)
    }
    // Bot users, unlike GitHub's, have real profile pages.
    fn author_profile_url(
        &self,
        login: &str,
        _is_bot: Option<bool>,
        repository_url: &str,
    ) -> Option<String> {
        let base = Url::parse(repository_url).ok()?;
        Some(
            base.join(&format!("/{}", encode_uri_component(login)))
                .ok()?
                .to_string(),
        )
    }
    fn checkout_command_argument(&self, input: &str) -> Option<String> {
        CHECKOUT_COMMAND
            .captures(input)
            .map(|captures| captures[1].trim().to_owned())
    }
    fn is_change_request_reference(&self, url: &str) -> bool {
        CHANGE_REQUEST_REFERENCE.is_match(url)
    }
    fn change_request_head_ref(&self, number: u64) -> Option<String> {
        Some(format!("refs/merge-requests/{number}/head"))
    }
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        let info = |name: &str, base_url: String| SourceControlProviderInfo {
            kind: provider_kind(KIND),
            name: name.to_owned(),
            base_url,
        };
        if remote.hostname == "altssh.gitlab.com" {
            Some(info("GitLab", "https://gitlab.com".to_owned()))
        } else if remote.hostname == "gitlab.com" {
            Some(info("GitLab", format!("https://{}", remote.host)))
        } else if remote.hostname.split('.').any(|label| label == "gitlab") {
            Some(info(
                "GitLab Self-Hosted",
                format!("https://{}", remote.host),
            ))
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
}
