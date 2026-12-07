//! TanStack Source.

use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{PullRequestAction, SourceControlProviderInfo, SourceControlProviderKind};
use url::Url;

use super::github::media_file_name;
use crate::definition::*;
use crate::git_remote::{regex, GitRemoteHost};
use crate::text::{encode_uri_component, hostname, origin};

pub const KIND: &str = "tanstack-source";
pub const TANSTACK_SOURCE_HOST: &str = "source.tanstack.com";

/// Web pages name the owner with a leading `@`, as `/@TanStack/router`; clone URLs may omit it.
static CHANGE_REQUEST_PATH: LazyLock<Regex> =
    regex!(r"^/(?:@|%40)?([^/@%]+/[^/]+)/pull/([0-9]+)(?:/|$)");
static ISSUE_PATH: LazyLock<Regex> = regex!(r"^/(?:@|%40)?([^/@%]+/[^/]+)/issues/([0-9]+)(?:/|$)");
static COMMIT_PATH: LazyLock<Regex> =
    regex!(r"(?i)^/(?:@|%40)?([^/@%]+/[^/]+)/commit/([0-9a-f]+)/?$");
static REPOSITORY_PAGE_PATH: LazyLock<Regex> = regex!(r"^/(@[^/@]+/[^/]+)/(?:tree|blob)/[^/]");
/// `https://<host>/<owner>/<repo>/assets/<path>`; the web also spells the owner `@owner`.
static ASSET_PATH: LazyLock<Regex> =
    regex!(r"^/(?:@|%40)?([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/assets/([^?#]*[^/])$");
static PINNED_VERSION: LazyLock<Regex> = regex!(r"^[0-9]+$");
static CHECKOUT_COMMAND: LazyLock<Regex> = regex!(r"(?i)^src\s+pr\s+checkout\s+(.+)$");
static PRIVATE_SUFFIX: LazyLock<Regex> = regex!(r"(?i)\.private$");
static OWNER_MARK: LazyLock<Regex> = regex!(r"(?i)^(?:@|%40)");
static ENCODED_OWNER_MARK: LazyLock<Regex> = regex!(r"(?i)^/%40");
static REMOTE_KEY: LazyLock<Regex> = regex!(r"^source\.tanstack\.com/(?:@|%40)([^/@%]+/[^/]+)$");
static CLOSE_COMMAND: LazyLock<Regex> = regex!(r"(?-u:\b)src\s+pr\s+(?:merge|close)(?-u:\b)");
static CREATE_COMMAND: LazyLock<Regex> = regex!(r"(?-u:\b)src\s+pr\s+(?:create|new)(?-u:\b)");

fn is_tanstack_source_host(host_name: &str) -> bool {
    host_name.to_lowercase() == TANSTACK_SOURCE_HOST
}

/// A private pull request's branch lives in the companion `<owner>/<name>.private`, but the pull
/// request itself, its number and its page belong to `<owner>/<name>`; the companion has none.
pub fn pull_request_repository(repository: &str) -> String {
    PRIVATE_SUFFIX.replace(repository, "").into_owned()
}

/// `owner/name` as the API names it. The web spells it `@owner/name`, and a client without this
/// definition percent-encodes that as `%40owner/name`.
pub fn without_owner_mark(repository: &str) -> String {
    OWNER_MARK.replace(repository, "").into_owned()
}

fn parse_change_request(url: &Url) -> Option<ParsedChangeRequestUrl> {
    if !is_tanstack_source_host(&hostname(url)) {
        return None;
    }
    let mut parsed = parse_change_request_path(url, &CHANGE_REQUEST_PATH)?;
    parsed.link.repository = pull_request_repository(&parsed.link.repository);
    let written = CHANGE_REQUEST_PATH.captures(url.path())?.get(1)?.as_str();
    parsed.repository_url = format!("{}/@{}", origin(url), pull_request_repository(written));
    Some(parsed)
}

pub fn parse_pull_request_url(value: &str) -> Option<ParsedChangeRequestUrl> {
    parse_change_request(&Url::parse(value).ok()?)
}

/// Links stored with the web's spelling, or naming the private companion, compare equal to the
/// project's own key.
fn canonical_repository_key(key: &str) -> Option<String> {
    let slash = key.find('/').filter(|slash| *slash > 0)?;
    is_tanstack_source_host(&key[..slash]).then(|| {
        format!(
            "{TANSTACK_SOURCE_HOST}/{}",
            pull_request_repository(&without_owner_mark(&key[slash + 1..]))
        )
    })
}

/// Assets of a private repository answer 404 to a request without the reader's token, so every
/// asset goes through the server, which also loads public ones without a sign-in.
fn media_url(url: &Url) -> Option<SourceControlMediaUrl> {
    if url.scheme() != "https" || url.port().is_some() || !is_tanstack_source_host(&hostname(url)) {
        return None;
    }
    let captures = ASSET_PATH.captures(url.path())?;
    let (owner, name, path) = (&captures[1], &captures[2], &captures[3]);
    if [owner, name]
        .iter()
        .any(|segment| *segment == "." || *segment == "..")
    {
        return None;
    }
    let version = url
        .query_pairs()
        .find(|(key, _)| key == "v")
        .map(|(_, value)| value.into_owned());
    let pinned = version.filter(|version| PINNED_VERSION.is_match(version));
    let query = pinned
        .map(|version| format!("?v={version}"))
        .unwrap_or_default();
    // Not `immutable`, even when pinned: a private asset must not outlive the reader's access in
    // a persistent client cache.
    Some(SourceControlMediaUrl {
        fetch_url: format!("https://{TANSTACK_SOURCE_HOST}/{owner}/{name}/assets/{path}{query}"),
        file_name: media_file_name(path, "source-asset"),
        kind: None,
        immutable: false,
    })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TanStackSource;

impl SourceControlDefinition for TanStackSource {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind(KIND)
    }
    fn label(&self) -> &'static str {
        "TanStack Source"
    }
    fn search_keywords(&self) -> &'static [&'static str] {
        &["tanstack", "src"]
    }
    fn credentials(&self) -> Option<SourceControlHostCredentials> {
        Some(SourceControlHostCredentials {
            cli_name: "src",
            cli_label: "TanStack Source CLI",
            login_command: "src auth login --web",
            token_env_var: "SRC_TOKEN",
            token_access: "read and write access to repositories, issues and pull requests",
            new_token_path: "/settings/tokens",
            app_sign_in: None,
        })
    }
    fn repository_path_hint(&self) -> &'static str {
        "owner/repo"
    }
    fn public_host(&self) -> Option<&'static str> {
        Some(TANSTACK_SOURCE_HOST)
    }
    fn publish_description(&self) -> &'static str {
        TANSTACK_SOURCE_HOST
    }
    fn publish_host(&self, _signed_in_host: Option<&str>) -> String {
        TANSTACK_SOURCE_HOST.to_owned()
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
        Some(
            match input.web_url.as_deref().filter(|web| !web.is_empty()) {
                Some(web_url) => change_request_url_below(
                    &pull_request_repository(web_url.trim_end_matches('/')),
                    &format!("pull/{}", input.number),
                ),
                None => format!(
                    "https://{}/@{}/pull/{}",
                    input.host,
                    pull_request_repository(&without_owner_mark(&input.repository)),
                    input.number
                ),
            },
        )
    }
    fn commit_url(&self, input: &CommitUrlInput) -> Option<String> {
        if input.web_url.as_deref().is_some_and(|web| !web.is_empty()) {
            return build_commit_url(input, "commit");
        }
        let web_url = format!(
            "https://{}/@{}",
            input.host,
            without_owner_mark(&input.repository)
        );
        build_commit_url(
            &CommitUrlInput {
                web_url: Some(web_url),
                ..input.clone()
            },
            "commit",
        )
    }
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl> {
        parse_change_request(url)
    }
    fn parse_issue_url(&self, url: &Url, _known: bool) -> Option<IssueLink> {
        is_tanstack_source_host(&hostname(url))
            .then(|| parse_issue_path(url, &ISSUE_PATH))
            .flatten()
    }
    fn parse_commit_url(&self, url: &Url, _known: bool) -> Option<CommitLink> {
        is_tanstack_source_host(&hostname(url))
            .then(|| parse_commit_path(url, &COMMIT_PATH))
            .flatten()
    }
    fn repository_url_from_page(&self, url: &Url, _known: bool) -> Option<String> {
        if !is_tanstack_source_host(&hostname(url)) {
            return None;
        }
        let mut page = url.clone();
        let path = ENCODED_OWNER_MARK.replace(url.path(), "/@").into_owned();
        page.set_path(&path);
        repository_url_from_page_path(&page, &REPOSITORY_PAGE_PATH)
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
        ]
    }
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        Some(format!("src pr checkout {}", change_request.number))
    }
    fn change_request_close_command(&self) -> Option<&'static Regex> {
        Some(&CLOSE_COMMAND)
    }
    fn change_request_create_command(&self) -> Option<&'static Regex> {
        Some(&CREATE_COMMAND)
    }
    fn author_profile_url(
        &self,
        login: &str,
        _is_bot: Option<bool>,
        _repository_url: &str,
    ) -> Option<String> {
        (!login.ends_with("[bot]")).then(|| {
            format!(
                "https://{TANSTACK_SOURCE_HOST}/@{}",
                encode_uri_component(login)
            )
        })
    }
    fn checkout_command_argument(&self, input: &str) -> Option<String> {
        CHECKOUT_COMMAND
            .captures(input)
            .map(|captures| captures[1].trim().to_owned())
    }
    fn is_change_request_reference(&self, url: &str) -> bool {
        parse_pull_request_url(url).is_some()
    }
    fn change_request_head_ref(&self, number: u64) -> Option<String> {
        Some(format!("refs/pull/{number}/head"))
    }
    fn media_url(&self, url: &Url) -> Option<SourceControlMediaUrl> {
        media_url(url)
    }
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        is_tanstack_source_host(&remote.hostname).then(|| SourceControlProviderInfo {
            kind: provider_kind(KIND),
            name: "TanStack Source".to_owned(),
            base_url: format!("https://{TANSTACK_SOURCE_HOST}"),
        })
    }
    /// Keys drop the owner's `@`, so a project's repository is `owner/name` as the API names it.
    fn repository_key_from_remote(&self, key: &str) -> Option<String> {
        // Remote parsing spells the `@` percent-encoded.
        let repository = REMOTE_KEY.captures(key)?.get(1)?.as_str();
        Some(format!(
            "{TANSTACK_SOURCE_HOST}/{}",
            repository.strip_suffix(".git").unwrap_or(repository)
        ))
    }
    fn canonical_repository_key(&self, key: &str) -> Option<String> {
        canonical_repository_key(key)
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
        HOST_CREDENTIAL_SETTINGS_FIELDS
    }
}
