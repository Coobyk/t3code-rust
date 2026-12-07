//! Forgejo, Gitea and Codeberg.

use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{
    PullRequestAction, PullRequestReviewVerdict, SourceControlProviderInfo,
    SourceControlProviderKind,
};
use url::Url;

use crate::definition::*;
use crate::git_remote::{canonical_repository_path, regex, GitRemoteHost};
use crate::text::{host, hostname, http_url, origin};

pub const KIND: &str = "forgejo";

static CHECKOUT_COMMAND: LazyLock<Regex> =
    regex!(r"(?i)^(?:(?:fj|gt)\s+pr|tea\s+(?:pr|pulls?))\s+(?:checkout|co)\s+(.+)$");
static CHANGE_REQUEST_REFERENCE: LazyLock<Regex> =
    regex!(r"(?is)^https?://[^/\s]+/(?:[^/\s]+/)+[^/\s]+/pulls/(\d+)(?:[/?#].*)?$");
// Forgejo and Gitea run on any hostname, possibly mounted below a path.
static CHANGE_REQUEST_PATH: LazyLock<Regex> = regex!(r"^/([^/]+(?:/[^/]+)+)/pulls/([0-9]+)(?:/|$)");
static COMMIT_PATH: LazyLock<Regex> = regex!(r"(?i)^/([^/]+(?:/[^/]+)+)/commit/([0-9a-f]+)/?$");
static ISSUE_PATH: LazyLock<Regex> = regex!(r"^/([^/]+(?:/[^/]+)+)/issues/([0-9]+)(?:/|$)");
static REPOSITORY_PAGE_PATH: LazyLock<Regex> =
    regex!(r"^/([^/]+(?:/[^/]+)+?)/src/(?:branch|tag|commit)/[^/]");
// The archived tea also took `pull` for `pulls` and `m` for `merge`.
static CLOSE_COMMAND: LazyLock<Regex> =
    regex!(r"(?-u:\b)(?:tea\s+(?:pr|pulls?)|(?:fj|gt)\s+pr)\s+(?:merge|m|close)(?-u:\b)");
static HTTP_REMOTE: LazyLock<Regex> = regex!(r"(?i)^https?:");

pub fn is_forgejo_host(host_name: &str) -> bool {
    let host = host_name.to_lowercase();
    host == "codeberg.org"
        || host
            .split('.')
            .any(|label| label == "forgejo" || label == "gitea")
}

fn head_ref(number: u64) -> String {
    format!("refs/pull/{number}/head")
}

/// The repository's browser URL the server resolved from the signed-in account, which is the
/// only place a Forgejo mounted below a path says so.
fn resolved_web_url(identity: Option<&ProjectIdentity>) -> Option<Url> {
    http_url(identity?.web_url.as_deref().filter(|web| !web.is_empty())?)
}

/// A server's identity includes its port, which only its web URL or an HTTP remote names.
fn change_request_host(identity: Option<&ProjectIdentity>) -> String {
    if let Some(web) = resolved_web_url(identity) {
        return host(&web).to_lowercase();
    }
    // SSH remotes do not name the web server.
    if let Some(remote) = identity
        .and_then(|identity| identity.remote_url.as_deref())
        .and_then(http_url)
    {
        return host(&remote).to_lowercase();
    }
    project_change_request_host(identity, KIND)
}

fn trimmed_path(url: &Url) -> &str {
    url.path().trim_matches('/')
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Forgejo;

impl SourceControlDefinition for Forgejo {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind(KIND)
    }
    fn label(&self) -> &'static str {
        "Forgejo"
    }
    fn picker_label(&self) -> &'static str {
        "Forgejo / Gitea"
    }
    fn search_keywords(&self) -> &'static [&'static str] {
        &["gitea", "gt", "codeberg"]
    }
    fn repository_path_hint(&self) -> &'static str {
        "owner/repo"
    }
    // Codeberg is the public Forgejo; any other server is self-hosted.
    fn public_host(&self) -> Option<&'static str> {
        Some("codeberg.org")
    }
    fn publish_description(&self) -> &'static str {
        "Your signed-in server"
    }
    fn publish_host(&self, signed_in_host: Option<&str>) -> String {
        signed_in_host.unwrap_or("your server").to_owned()
    }
    fn new_repository_owner(&self, account: Option<&str>) -> Option<Option<String>> {
        account
            .filter(|account| !account.is_empty())
            .map(|account| Some(account.to_owned()))
    }
    fn default_clone_transport(&self) -> CloneTransport {
        CloneTransport::Https
    }
    // The server's resolved web URL wins; otherwise an HTTP remote on the same host names the
    // origin, which may carry a port. SSH remotes say nothing about the web origin.
    fn change_request_url(&self, input: &ChangeRequestUrlInput) -> Option<String> {
        Some(
            match input.web_url.as_deref().filter(|web| !web.is_empty()) {
                Some(web_url) => {
                    change_request_url_below(web_url, &format!("pulls/{}", input.number))
                }
                None => format!(
                    "{}/{}/pulls/{}",
                    remote_web_origin(&input.host, input.remote_url.as_deref()),
                    input.repository,
                    input.number
                ),
            },
        )
    }
    // A server's identity includes its port, so the link carries it.
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl> {
        let mut parsed = parse_change_request_path(url, &CHANGE_REQUEST_PATH)?;
        parsed.link.authority = Some(host(url).to_lowercase());
        Some(parsed)
    }
    // `/issues/` is too generic a path to believe from a host not named after Forgejo or Gitea,
    // unless a Forgejo project on that host vouches for it.
    fn parse_issue_url(&self, url: &Url, known: bool) -> Option<IssueLink> {
        (known || is_forgejo_host(&hostname(url)))
            .then(|| parse_issue_path(url, &ISSUE_PATH))
            .flatten()
    }
    fn commit_url(&self, input: &CommitUrlInput) -> Option<String> {
        build_commit_url(input, "commit")
    }
    fn parse_commit_url(&self, url: &Url, _known: bool) -> Option<CommitLink> {
        parse_commit_path(url, &COMMIT_PATH)
    }
    fn repository_url_from_page(&self, url: &Url, known: bool) -> Option<String> {
        // A mount path may itself contain `src/branch/`, so a `.git` path is always the clone URL.
        if url
            .path()
            .strip_suffix('/')
            .unwrap_or(url.path())
            .ends_with(".git")
        {
            return None;
        }
        let repository_url = repository_url_from_page_path(url, &REPOSITORY_PAGE_PATH)?;
        // Elsewhere the same path is a GitLab project nested under groups named `src` and `branch`.
        Some(if known {
            repository_url
        } else {
            url.to_string()
        })
    }
    fn change_request_actions(&self) -> &'static [PullRequestAction] {
        use PullRequestAction::*;
        &[
            Merge,
            Close,
            Reopen,
            UpdateBranch,
            EnableAutoMerge,
            DisableAutoMerge,
        ]
    }
    // `fj` does not check out by number, so the command is one any clone can run.
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        let repository_url = change_request
            .repository_url
            .as_deref()
            .filter(|url| !url.is_empty())?;
        Some(format!(
            "git fetch '{}' {} && git checkout -B pulls/{} FETCH_HEAD",
            repository_url.replace('\'', "'\\''"),
            head_ref(change_request.number),
            change_request.number
        ))
    }
    fn change_request_close_command(&self) -> Option<&'static Regex> {
        Some(&CLOSE_COMMAND)
    }
    fn hard_line_breaks(&self) -> bool {
        true
    }
    // Forgejo refuses a change request review without a summary, even with inline comments.
    fn review_summary_required(&self, verdict: &PullRequestReviewVerdict) -> bool {
        *verdict == PullRequestReviewVerdict::RequestChanges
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
        Some(head_ref(number))
    }
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        is_forgejo_host(&remote.hostname).then(|| SourceControlProviderInfo {
            kind: provider_kind(KIND),
            name: "Forgejo".to_owned(),
            base_url: match Url::parse(&remote.remote_url) {
                Ok(url) if HTTP_REMOTE.is_match(&remote.remote_url) => origin(&url),
                _ => format!("https://{}", remote.host),
            },
        })
    }
    fn change_request_host(&self, identity: Option<&ProjectIdentity>) -> Option<String> {
        Some(change_request_host(identity))
    }
    fn is_change_request_in_repository(
        &self,
        identity: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool {
        if !is_change_request_authority_of_project(identity, link) {
            return false;
        }
        let Some(web) = resolved_web_url(Some(identity)) else {
            return is_change_request_in_project_repository(
                &change_request_host(Some(identity)),
                identity,
                link,
            );
        };
        host(&web).to_lowercase() == link.authority.unwrap_or(link.host).to_lowercase()
            && canonical_repository_path(trimmed_path(&web))
                == canonical_repository_path(link.repository)
    }
    // A server mounted below a path serves only repositories under that mount.
    fn can_read_change_request_on_host(
        &self,
        identity: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool {
        let Some(web) = resolved_web_url(Some(identity)) else {
            return is_change_request_on_project_host(
                &change_request_host(Some(identity)),
                identity,
                link,
            );
        };
        let segments: Vec<&str> = trimmed_path(&web).split('/').collect();
        let mount = segments[..segments.len().saturating_sub(2)].join("/");
        host(&web).to_lowercase() == link.authority.unwrap_or(link.host).to_lowercase()
            && (mount.is_empty()
                || link
                    .repository
                    .to_lowercase()
                    .starts_with(&format!("{}/", mount.to_lowercase())))
    }
}
