//! Cursor Origin.

use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{PullRequestAction, SourceControlProviderInfo, SourceControlProviderKind};
use url::Url;

use crate::definition::*;
use crate::git_remote::{regex, GitRemoteHost};
use crate::text::{hostname, is_http, positive_safe_integer};

pub const KIND: &str = "cursor-origin";

/// Origin's git host; its browser pages live under `cursor.com/codebase` instead.
pub const CURSOR_ORIGIN_GIT_HOST: &str = "origin.cursor.com";
pub const CURSOR_ORIGIN_WEB_BASE_URL: &str = "https://cursor.com/codebase";

static CHECKOUT_COMMAND: LazyLock<Regex> = regex!(r"(?i)^origin\s+pr\s+checkout\s+(.+)$");
static CHANGE_REQUEST_PATH: LazyLock<Regex> =
    regex!(r"^/codebase/([^/]+/[^/]+)/pull/([0-9]+)(?:/|$)");
static CLOSE_COMMAND: LazyLock<Regex> = regex!(r"(?-u:\b)origin\s+pr\s+(?:merge|close)(?-u:\b)");

/// A cursor.com page names a repository on Origin's git host, which is what projects key under.
pub fn parse_change_request_url(url: &Url) -> Option<ParsedChangeRequestUrl> {
    let host_name = hostname(url).to_lowercase();
    if !is_http(url) || (host_name != "cursor.com" && host_name != "www.cursor.com") {
        return None;
    }
    let captures = CHANGE_REQUEST_PATH.captures(url.path())?;
    let repository = &captures[1];
    let number = positive_safe_integer(&captures[2])?;
    Some(ParsedChangeRequestUrl {
        link: ChangeRequestLink {
            host: CURSOR_ORIGIN_GIT_HOST.to_owned(),
            repository: repository.to_lowercase(),
            number,
            authority: None,
        },
        repository_url: format!("{CURSOR_ORIGIN_WEB_BASE_URL}/{repository}"),
    })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CursorOrigin;

impl SourceControlDefinition for CursorOrigin {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind(KIND)
    }
    fn label(&self) -> &'static str {
        "Cursor Origin"
    }
    fn search_keywords(&self) -> &'static [&'static str] {
        &["cursor", "origin"]
    }
    fn repository_path_hint(&self) -> &'static str {
        "owner/repo"
    }
    fn public_host(&self) -> Option<&'static str> {
        Some(CURSOR_ORIGIN_GIT_HOST)
    }
    fn publish_description(&self) -> &'static str {
        CURSOR_ORIGIN_GIT_HOST
    }
    fn publish_host(&self, _signed_in_host: Option<&str>) -> String {
        CURSOR_ORIGIN_GIT_HOST.to_owned()
    }
    fn new_repository_owner(&self, account: Option<&str>) -> Option<Option<String>> {
        Some(account.map(str::to_owned))
    }
    fn default_clone_transport(&self) -> CloneTransport {
        CloneTransport::Https
    }
    fn change_request_url(&self, input: &ChangeRequestUrlInput) -> Option<String> {
        Some(format!(
            "{CURSOR_ORIGIN_WEB_BASE_URL}/{}/pull/{}",
            input.repository, input.number
        ))
    }
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl> {
        parse_change_request_url(url)
    }
    fn change_request_actions(&self) -> &'static [PullRequestAction] {
        use PullRequestAction::*;
        &[Merge, Ready, Draft, Close, Reopen]
    }
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        Some(format!("origin pr checkout {}", change_request.number))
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
        Url::parse(url).is_ok_and(|url| parse_change_request_url(&url).is_some())
    }
    fn checkout_change_request_host(&self, identity: &ProjectIdentity) -> Option<String> {
        Some(project_change_request_host(Some(identity), KIND))
    }
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        (remote.hostname == CURSOR_ORIGIN_GIT_HOST).then(|| SourceControlProviderInfo {
            kind: provider_kind(KIND),
            name: "Cursor Origin".to_owned(),
            base_url: CURSOR_ORIGIN_WEB_BASE_URL.to_owned(),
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
}
