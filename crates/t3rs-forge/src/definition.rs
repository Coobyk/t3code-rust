//! What the server and every client know about a forge: plain data and pure functions.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{
    PullRequestAction, PullRequestReviewVerdict, RepositoryIdentity, RepositoryOrigin,
    SourceControlProviderInfo, SourceControlProviderKind,
};
use url::Url;

use crate::git_remote::{canonical_repository_path, parse_git_remote_host, regex, GitRemoteHost};
use crate::text::{host, hostname, is_http, origin, positive_safe_integer};

pub fn provider_kind(kind: &str) -> SourceControlProviderKind {
    SourceControlProviderKind::new(kind)
}

/// The two strings are what `change_request_host` and the project's repository identity produce
/// from a git remote — lower case, no port, the full path below the host — because links are
/// matched against those. `authority` keeps the port for hosts whose identity includes it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChangeRequestLink {
    pub host: String,
    pub repository: String,
    pub number: u64,
    pub authority: Option<String>,
}

/// An issue as a URL names it: the host it is served from, the container the tracker addresses
/// it by, and its native key there, lower case like a project's own binding.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IssueLink {
    pub host: String,
    pub scope: String,
    /// An equivalent binding scope when the provider allows another spelling in URLs.
    pub scope_alias: Option<String>,
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ParsedChangeRequestUrl {
    pub link: ChangeRequestLink,
    /// The repository's browser URL, without query or hash.
    pub repository_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommitLink {
    pub host: String,
    pub repository: String,
    pub sha: String,
    pub authority: Option<String>,
}

/// The part of a change request or commit link that places it on a host and in a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkTarget<'a> {
    pub host: &'a str,
    pub repository: &'a str,
    pub authority: Option<&'a str>,
}

impl<'a> From<&'a ChangeRequestLink> for LinkTarget<'a> {
    fn from(link: &'a ChangeRequestLink) -> Self {
        Self {
            host: &link.host,
            repository: &link.repository,
            authority: link.authority.as_deref(),
        }
    }
}

impl<'a> From<&'a ParsedChangeRequestUrl> for LinkTarget<'a> {
    fn from(parsed: &'a ParsedChangeRequestUrl) -> Self {
        (&parsed.link).into()
    }
}

impl<'a> From<&'a CommitLink> for LinkTarget<'a> {
    fn from(link: &'a CommitLink) -> Self {
        Self {
            host: &link.host,
            repository: &link.repository,
            authority: link.authority.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeRequestUrlInput {
    pub host: String,
    pub repository: String,
    pub number: u64,
    pub remote_url: Option<String>,
    /// The repository's browser URL; when given, the result is this plus the host's route.
    pub web_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitUrlInput {
    pub host: String,
    pub repository: String,
    pub sha: String,
    pub remote_url: Option<String>,
    pub web_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeRequestTerminology {
    pub short_label: &'static str,
    /// Spelled out because the article follows how the label is said: "an MR".
    pub short_label_with_article: &'static str,
    pub singular: &'static str,
    pub plural: &'static str,
}

pub const PULL_REQUEST_TERMINOLOGY: ChangeRequestTerminology = ChangeRequestTerminology {
    short_label: "PR",
    short_label_with_article: "a PR",
    singular: "pull request",
    plural: "pull requests",
};

/// What the forge predicates read of a project's repository identity. Every field is optional so
/// partially known and saved identities are read as written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectIdentity {
    pub canonical_key: Option<String>,
    pub remote_url: Option<String>,
    pub web_url: Option<String>,
    pub display_name: Option<String>,
    pub owner: Option<String>,
    pub name: Option<String>,
    pub provider: Option<SourceControlProviderKind>,
}

impl From<&RepositoryIdentity> for ProjectIdentity {
    fn from(identity: &RepositoryIdentity) -> Self {
        Self {
            canonical_key: Some(identity.canonical_key.clone()),
            remote_url: Some(identity.locator.remote_url.clone()),
            web_url: identity.web_url.clone(),
            display_name: identity.display_name.clone(),
            owner: identity.owner.clone(),
            name: identity.name.clone(),
            provider: identity.provider.clone(),
        }
    }
}

impl From<&RepositoryOrigin> for ProjectIdentity {
    fn from(origin: &RepositoryOrigin) -> Self {
        Self {
            canonical_key: Some(origin.canonical_key.clone()),
            remote_url: origin.remote_url.clone(),
            display_name: origin.display_name.clone(),
            ..Self::default()
        }
    }
}

/// A git-host tracker a project's issues are read from and filed in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IssueBinding {
    pub tracker: SourceControlProviderKind,
    pub host: String,
    pub scope: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeRequestCheckoutInput {
    pub number: u64,
    pub head_branch: String,
    pub head_repository_name_with_owner: Option<String>,
    pub repository_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Unknown,
}

/// Media a host serves only to a request carrying a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceControlMediaUrl {
    /// The canonical URL to fetch, the same for every spelling of one file.
    pub fetch_url: String,
    /// A file name for the media, safe to put in a path or a download.
    pub file_name: String,
    pub kind: Option<MediaKind>,
    /// Set when the bytes behind `fetch_url` can never change.
    pub immutable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceAutolinkKind {
    Reference,
    Commit,
    Mention,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceAutolink {
    /// Byte offset where `text` starts in the string that was searched.
    pub index: usize,
    pub text: String,
    /// What to show for the link, which can be shorter than `text`, as for a commit SHA.
    pub label: String,
    pub url: String,
    pub kind: ReferenceAutolinkKind,
}

/// A forge app the server signs in to with a device code, on the hosts it is registered on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceControlAppSignIn {
    pub app_name: &'static str,
    pub hosts: &'static [&'static str],
    pub install_url: &'static str,
    pub revoke_url: &'static str,
}

/// For a host whose server signs in per hostname, with a saved token or one of a CLI's logins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceControlHostCredentials {
    pub cli_name: &'static str,
    pub cli_label: &'static str,
    pub login_command: &'static str,
    /// The variable the server reads a token from, which a saved token takes precedence over.
    pub token_env_var: &'static str,
    /// What a token must be granted, completing "Give it …".
    pub token_access: &'static str,
    /// The path below `https://<host>` where a new token is created.
    pub new_token_path: &'static str,
    pub app_sign_in: Option<SourceControlAppSignIn>,
}

impl SourceControlHostCredentials {
    pub fn new_token_url(&self, host: &str) -> String {
        format!("https://{host}{}", self.new_token_path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneTransport {
    Https,
    Ssh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeRequestListScope {
    Host,
    Repository,
}

/// One user-editable setting of a forge, as its settings form shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsField {
    pub key: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub secret: bool,
    pub hidden: bool,
    pub placeholder: Option<&'static str>,
}

/// Per-hostname settings of a host with `credentials`, keyed by lower-case hostname.
pub const HOST_CREDENTIAL_SETTINGS_FIELDS: &[SettingsField] = &[
    SettingsField {
        key: "hosts",
        title: "",
        description: "",
        secret: false,
        hidden: true,
        placeholder: None,
    },
    SettingsField {
        key: "tokens",
        title: "",
        description: "",
        secret: true,
        hidden: true,
        placeholder: None,
    },
    SettingsField {
        key: "signIns",
        title: "",
        description: "",
        secret: true,
        hidden: true,
        placeholder: None,
    },
];

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostAccountChoice {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

/// The saved form of [`HOST_CREDENTIAL_SETTINGS_FIELDS`]. Host names are trimmed and lower-cased
/// on read; an entry whose name is blank is dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct HostCredentialSettings {
    pub hosts: BTreeMap<String, HostAccountChoice>,
    pub tokens: BTreeMap<String, String>,
    #[serde(rename = "signIns")]
    pub sign_ins: BTreeMap<String, String>,
}

impl HostCredentialSettings {
    /// Reads saved settings, falling back to the empty settings when `saved` does not decode.
    pub fn read(saved: Option<&serde_json::Value>) -> Self {
        #[derive(serde::Deserialize, Default)]
        struct Raw {
            #[serde(default)]
            hosts: BTreeMap<String, HostAccountChoice>,
            #[serde(default)]
            tokens: BTreeMap<String, String>,
            #[serde(default, rename = "signIns")]
            sign_ins: BTreeMap<String, String>,
        }
        fn keyed<V>(map: BTreeMap<String, V>) -> Option<BTreeMap<String, V>> {
            map.into_iter()
                .map(|(key, value)| {
                    let key = key.trim().to_lowercase();
                    (!key.is_empty()).then_some((key, value))
                })
                .collect()
        }
        let decoded = saved
            .and_then(|value| serde_json::from_value::<Raw>(value.clone()).ok())
            .and_then(|raw| {
                let mut hosts = keyed(raw.hosts)?;
                for choice in hosts.values_mut() {
                    choice.account = match choice.account.take() {
                        Some(account) if account.trim().is_empty() => return None,
                        Some(account) => Some(account.trim().to_owned()),
                        None => None,
                    };
                }
                let sign_ins = keyed(raw.sign_ins)?
                    .into_iter()
                    .map(|(host, session)| (host, session.trim().to_owned()))
                    .collect();
                Some(Self {
                    hosts,
                    tokens: keyed(raw.tokens)?,
                    sign_ins,
                })
            });
        decoded.unwrap_or_default()
    }
}

/// What the server and every client know about a forge.
///
/// Methods with a default are the ones upstream leaves optional; the default is the behavior of
/// a host that does not define them.
pub trait SourceControlDefinition: Send + Sync {
    fn kind(&self) -> SourceControlProviderKind;
    fn label(&self) -> &'static str;
    fn picker_label(&self) -> &'static str {
        self.label()
    }
    /// Further words settings search finds this host by, besides its label.
    fn search_keywords(&self) -> &'static [&'static str] {
        &[]
    }
    fn credentials(&self) -> Option<SourceControlHostCredentials> {
        None
    }
    fn change_request(&self) -> ChangeRequestTerminology {
        PULL_REQUEST_TERMINOLOGY
    }
    fn repository_path_hint(&self) -> &'static str;
    fn public_host(&self) -> Option<&'static str>;
    fn publish_description(&self) -> &'static str;
    fn publish_host(&self, signed_in_host: Option<&str>) -> String;
    /// `None` when the account names no owner; `Some(None)` when the owner is the account but
    /// the account is unknown.
    fn new_repository_owner(&self, account: Option<&str>) -> Option<Option<String>>;
    fn default_clone_transport(&self) -> CloneTransport;
    fn change_request_url(&self, input: &ChangeRequestUrlInput) -> Option<String>;
    fn commit_url(&self, _input: &CommitUrlInput) -> Option<String> {
        None
    }
    /// `known` is set when the caller already knows this host serves the URL's repository.
    fn parse_commit_url(&self, _url: &Url, _known: bool) -> Option<CommitLink> {
        None
    }
    /// `None` when the URL is not one of this host's change requests.
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl>;
    /// `None` when the URL is not one of this host's issues, or the host has none.
    fn parse_issue_url(&self, _url: &Url, _known: bool) -> Option<IssueLink> {
        None
    }
    /// The repository URL when `url` is a page inside one of this host's repositories. Off a
    /// known host, answers the page's own href when the path may already be a clone URL.
    fn repository_url_from_page(&self, _url: &Url, _known: bool) -> Option<String> {
        None
    }
    /// The change request URL a `reference` autolink might name. Only a candidate.
    fn change_request_url_from_reference_autolink(&self, _url: &Url) -> Option<String> {
        None
    }
    /// The actions this host can take on a change request.
    fn change_request_actions(&self) -> &'static [PullRequestAction];
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String>;
    /// Matches a shell command that merges or closes a change request with this host's CLI.
    fn change_request_close_command(&self) -> Option<&'static Regex> {
        None
    }
    /// Matches a shell command that opens a change request with this host's CLI.
    fn change_request_create_command(&self) -> Option<&'static Regex> {
        None
    }
    fn author_profile_url(
        &self,
        _login: &str,
        _is_bot: Option<bool>,
        _repository_url: &str,
    ) -> Option<String> {
        None
    }
    /// The references this host's own renderer links in plain text. `None` for a host whose
    /// grammar is not applied.
    fn reference_autolinks(
        &self,
        _text: &str,
        _repository_url: &str,
    ) -> Option<Vec<ReferenceAutolink>> {
        None
    }
    /// True when the host renders a single newline in change request text as a line break.
    fn hard_line_breaks(&self) -> bool {
        false
    }
    /// Where the host lists a change request's checks. `None` means the change request's own page.
    fn change_request_checks_url(&self, _change_request_url: &str) -> Option<String> {
        None
    }
    /// The actions a server too old to report its actions could still take.
    fn change_request_actions_when_unreported(&self) -> &'static [PullRequestAction] {
        &[]
    }
    fn change_request_list_scope(&self) -> ChangeRequestListScope {
        ChangeRequestListScope::Repository
    }
    fn review_summary_required(&self, _verdict: &PullRequestReviewVerdict) -> bool {
        false
    }
    fn checkout_command_argument(&self, _input: &str) -> Option<String> {
        None
    }
    fn is_change_request_reference(&self, url: &str) -> bool;
    fn is_change_request_in_repository(
        &self,
        identity: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool;
    fn can_read_change_request_on_host(
        &self,
        identity: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool;
    fn checkout_change_request_host(&self, _identity: &ProjectIdentity) -> Option<String> {
        None
    }
    /// The ref the target repository publishes change request `number`'s head under.
    fn change_request_head_ref(&self, _number: u64) -> Option<String> {
        None
    }
    /// `None` when this host does not claim the remote.
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo>;
    /// The host change requests in the project are listed and keyed under, where that is not the
    /// host of the project's repository key.
    fn change_request_host(&self, _identity: Option<&ProjectIdentity>) -> Option<String> {
        None
    }
    /// What the host's tools take to select the project's repository.
    fn repository_selector(&self, identity: &ProjectIdentity) -> Option<String> {
        default_repository_selector(identity)
    }
    /// The container the project's issues live in, where that is not its repository. The outer
    /// `None` defers to `repository_selector`; `Some(None)` means it cannot be placed.
    fn issue_scope(&self, _identity: &ProjectIdentity) -> Option<Option<String>> {
        None
    }
    /// The key of a remote's lower case `host/path`, `.git` suffix kept, for a host that spells it
    /// apart from `normalize_git_remote_url`. Persisted keys are built with it.
    fn repository_key_from_remote(&self, _key: &str) -> Option<String> {
        None
    }
    /// For a host with more than one spelling of a repository key: the one every spelling
    /// compares equal under.
    fn canonical_repository_key(&self, _key: &str) -> Option<String> {
        None
    }
    /// `None` when `url` is not media this host keeps behind a credential.
    fn media_url(&self, _url: &Url) -> Option<SourceControlMediaUrl> {
        None
    }
    /// A URL `media_url` claims for the bytes of `path` at full commit `sha`.
    fn raw_file_url(&self, _repository_url: &str, _sha: &str, _path: &str) -> Option<String> {
        None
    }
    fn settings_fields(&self) -> &'static [SettingsField] {
        &[]
    }
}

pub fn default_repository_selector(identity: &ProjectIdentity) -> Option<String> {
    if let Some(display_name) = identity
        .display_name
        .as_deref()
        .filter(|name| !name.is_empty())
    {
        return Some(display_name.to_owned());
    }
    match (identity.owner.as_deref(), identity.name.as_deref()) {
        (Some(owner), Some(name)) if !owner.is_empty() && !name.is_empty() => {
            Some(format!("{owner}/{name}"))
        }
        _ => None,
    }
}

static FULL_COMMIT_SHA: LazyLock<Regex> = regex!(r"(?i)^(?:[0-9a-f]{40}|[0-9a-f]{64})$");

fn authority_of(url: &Url) -> Option<String> {
    url.port().map(|_| host(url).to_lowercase())
}

/// Reads a commit from `url` with `route`, whose groups are the repository path and the SHA.
pub fn parse_commit_path(url: &Url, route: &Regex) -> Option<CommitLink> {
    if !is_http(url) {
        return None;
    }
    let captures = route.captures(url.path())?;
    let repository = captures.get(1)?.as_str();
    let sha = captures.get(2)?.as_str();
    (!repository.is_empty() && FULL_COMMIT_SHA.is_match(sha)).then(|| CommitLink {
        host: hostname(url).to_lowercase(),
        repository: canonical_repository_path(repository),
        sha: sha.to_lowercase(),
        authority: authority_of(url),
    })
}

pub fn build_commit_url(input: &CommitUrlInput, route: &str) -> Option<String> {
    if input.repository.is_empty() || !FULL_COMMIT_SHA.is_match(&input.sha) {
        return None;
    }
    let base = match input.web_url.as_deref().filter(|web| !web.is_empty()) {
        Some(web) => web.to_owned(),
        None => format!(
            "{}/{}",
            remote_web_origin(&input.host, input.remote_url.as_deref()),
            input.repository
        ),
    };
    let mut url = Url::parse(&base).ok()?;
    if !is_http(&url) {
        return None;
    }
    let path =
        change_request_url_below(url.path(), &format!("{route}/{}", input.sha.to_lowercase()));
    url.set_path(&path);
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

/// Reads a change request from `url` with `route`, whose first group is the repository path and
/// second the number.
pub fn parse_change_request_path(url: &Url, route: &Regex) -> Option<ParsedChangeRequestUrl> {
    if !is_http(url) {
        return None;
    }
    let captures = route.captures(url.path())?;
    let repository = captures.get(1)?.as_str();
    let number = positive_safe_integer(captures.get(2)?.as_str())?;
    (!repository.is_empty()).then(|| ParsedChangeRequestUrl {
        link: ChangeRequestLink {
            host: hostname(url).to_lowercase(),
            repository: canonical_repository_path(repository),
            number,
            authority: None,
        },
        repository_url: format!("{}/{repository}", origin(url)),
    })
}

/// Reads an issue from `url` with `route`, whose groups are the scope and the issue number.
pub fn parse_issue_path(url: &Url, route: &Regex) -> Option<IssueLink> {
    if !is_http(url) {
        return None;
    }
    let captures = route.captures(url.path())?;
    let scope = captures.get(1)?.as_str();
    let number = positive_safe_integer(captures.get(2)?.as_str())?;
    (!scope.is_empty()).then(|| IssueLink {
        host: hostname(url).to_lowercase(),
        scope: scope.to_lowercase(),
        scope_alias: None,
        key: number.to_string(),
    })
}

/// Reads a repository page from `url` with `route`, whose first group is the repository path.
pub fn repository_url_from_page_path(url: &Url, route: &Regex) -> Option<String> {
    let repository = route.captures(url.path())?.get(1)?.as_str().to_owned();
    if repository.is_empty() {
        return None;
    }
    // Keeps the credentials and port a private clone relies on.
    let mut repository_url = url.clone();
    repository_url.set_path(&format!("/{repository}"));
    repository_url.set_query(None);
    repository_url.set_fragment(None);
    Some(repository_url.to_string())
}

pub fn change_request_url_below(web_url: &str, route: &str) -> String {
    format!("{}/{route}", web_url.trim_end_matches('/'))
}

/// An HTTP remote on `host` names the server's web origin, port included; SSH remotes do not.
pub fn remote_web_origin(host_name: &str, remote_url: Option<&str>) -> String {
    if let Some(remote) = remote_url.and_then(|remote| Url::parse(remote).ok()) {
        let wanted = host_name.to_lowercase();
        if is_http(&remote)
            && (hostname(&remote).to_lowercase() == wanted
                || host(&remote).to_lowercase() == wanted)
        {
            return origin(&remote);
        }
    }
    format!("https://{host_name}")
}

pub fn is_change_request_authority_of_project(
    identity: &ProjectIdentity,
    link: LinkTarget<'_>,
) -> bool {
    let Some(authority) = link.authority else {
        return true;
    };
    match identity
        .remote_url
        .as_deref()
        .and_then(|remote| Url::parse(remote).ok())
    {
        Some(remote) if is_http(&remote) => host(&remote).to_lowercase() == authority,
        // SSH remotes do not specify the server's HTTP port.
        _ => true,
    }
}

/// The host of the project's repository key, when the key has one.
pub fn project_key_host(identity: Option<&ProjectIdentity>) -> Option<String> {
    let host = identity?
        .canonical_key
        .as_deref()?
        .split('/')
        .next()?
        .trim();
    (!host.is_empty()).then(|| host.to_lowercase())
}

/// The host of the project's repository key, or `kind` when the key has none.
pub fn project_change_request_host(identity: Option<&ProjectIdentity>, kind: &str) -> String {
    project_key_host(identity).unwrap_or_else(|| kind.to_owned())
}

/// `project_host` is the project's `change_request_host`.
pub fn is_change_request_on_project_host(
    project_host: &str,
    identity: &ProjectIdentity,
    link: LinkTarget<'_>,
) -> bool {
    is_change_request_authority_of_project(identity, link)
        && (project_host == link.host.to_lowercase() || Some(project_host) == link.authority)
}

pub fn is_change_request_in_project_repository(
    project_host: &str,
    identity: &ProjectIdentity,
    link: LinkTarget<'_>,
) -> bool {
    // Unlike the selector, an empty display name is still the project's path here.
    let repository = identity.display_name.clone().or_else(|| {
        match (identity.owner.as_deref(), identity.name.as_deref()) {
            (Some(owner), Some(name)) if !owner.is_empty() && !name.is_empty() => {
                Some(format!("{owner}/{name}"))
            }
            _ => None,
        }
    });
    repository.is_some_and(|repository| {
        canonical_repository_path(&repository) == canonical_repository_path(link.repository)
            && is_change_request_on_project_host(project_host, identity, link)
    })
}

/// What a remote on a host no definition claims reads as.
pub fn unknown_remote_provider(remote: &GitRemoteHost) -> SourceControlProviderInfo {
    SourceControlProviderInfo {
        kind: provider_kind("unknown"),
        name: remote.host.clone(),
        base_url: format!("https://{}", remote.host),
    }
}

/// What `definition` alone makes of a remote, for a host's own code that asks only about itself.
pub fn recognize_remote_with(
    definition: &dyn SourceControlDefinition,
    remote_url: &str,
) -> Option<SourceControlProviderInfo> {
    definition.recognize_remote(&parse_git_remote_host(remote_url)?)
}

/// The definition of a host nothing is known about.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnknownSourceControl;

impl SourceControlDefinition for UnknownSourceControl {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind("unknown")
    }
    fn label(&self) -> &'static str {
        "source control"
    }
    fn change_request(&self) -> ChangeRequestTerminology {
        ChangeRequestTerminology {
            short_label: "change request",
            short_label_with_article: "a change request",
            singular: "change request",
            plural: "change requests",
        }
    }
    fn repository_path_hint(&self) -> &'static str {
        "URL"
    }
    fn public_host(&self) -> Option<&'static str> {
        None
    }
    fn publish_description(&self) -> &'static str {
        "Your signed-in server"
    }
    fn publish_host(&self, signed_in_host: Option<&str>) -> String {
        signed_in_host.unwrap_or("your server").to_owned()
    }
    fn new_repository_owner(&self, _account: Option<&str>) -> Option<Option<String>> {
        None
    }
    fn default_clone_transport(&self) -> CloneTransport {
        CloneTransport::Ssh
    }
    fn change_request_url(&self, _input: &ChangeRequestUrlInput) -> Option<String> {
        None
    }
    fn parse_change_request_url(&self, _url: &Url) -> Option<ParsedChangeRequestUrl> {
        None
    }
    fn change_request_actions(&self) -> &'static [PullRequestAction] {
        &[]
    }
    fn checkout_command(&self, _change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        None
    }
    fn is_change_request_reference(&self, _url: &str) -> bool {
        false
    }
    fn is_change_request_in_repository(
        &self,
        identity: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool {
        is_change_request_in_project_repository(
            &project_change_request_host(Some(identity), "unknown"),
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
            &project_change_request_host(Some(identity), "unknown"),
            identity,
            link,
        )
    }
    fn recognize_remote(&self, _remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static ROUTE: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/pull/(\d+)(?:/|$)");
    static COMMIT: LazyLock<Regex> = regex!(r"(?i)^/([^/]+/[^/]+)/commit/([0-9a-f]+)/?$");

    #[test]
    fn parses_change_request_paths() {
        let url = Url::parse("https://GitHub.com/Owner/Repo/pull/12/files?x=1").unwrap();
        let parsed = parse_change_request_path(&url, &ROUTE).unwrap();
        assert_eq!(parsed.link.host, "github.com");
        assert_eq!(parsed.link.repository, "owner/repo");
        assert_eq!(parsed.link.number, 12);
        assert_eq!(parsed.repository_url, "https://github.com/Owner/Repo");
        assert!(
            parse_change_request_path(&Url::parse("https://x/o/r/pull/0").unwrap(), &ROUTE)
                .is_none()
        );
        assert!(
            parse_change_request_path(&Url::parse("ftp://x/o/r/pull/1").unwrap(), &ROUTE).is_none()
        );
    }

    #[test]
    fn builds_and_parses_commit_urls() {
        let sha = "A".repeat(40);
        let built = build_commit_url(
            &CommitUrlInput {
                host: "git.example.com".into(),
                repository: "o/r".into(),
                sha: sha.clone(),
                remote_url: Some("https://user:pw@git.example.com:8443/o/r.git".into()),
                web_url: None,
            },
            "commit",
        )
        .unwrap();
        assert_eq!(
            built,
            format!(
                "https://git.example.com:8443/o/r/commit/{}",
                sha.to_lowercase()
            )
        );
        let link = parse_commit_path(&Url::parse(&built).unwrap(), &COMMIT).unwrap();
        assert_eq!(link.authority.as_deref(), Some("git.example.com:8443"));
        assert_eq!(link.sha, sha.to_lowercase());
        assert!(build_commit_url(
            &CommitUrlInput {
                sha: "abc".into(),
                repository: "o/r".into(),
                ..Default::default()
            },
            "commit"
        )
        .is_none());
        let with_web = build_commit_url(
            &CommitUrlInput {
                repository: "o/r".into(),
                sha,
                web_url: Some("https://u:p@h/base/o/r/?q#f".into()),
                ..Default::default()
            },
            "-/commit",
        )
        .unwrap();
        assert!(with_web.starts_with("https://h/base/o/r/-/commit/"));
    }

    #[test]
    fn web_origin_follows_only_matching_http_remotes() {
        assert_eq!(
            remote_web_origin("h", Some("http://h:3000/o/r")),
            "http://h:3000"
        );
        assert_eq!(
            remote_web_origin("h:3000", Some("http://h:3000/o/r")),
            "http://h:3000"
        );
        assert_eq!(remote_web_origin("h", Some("git@h:o/r")), "https://h");
        assert_eq!(
            remote_web_origin("h", Some("https://other/o/r")),
            "https://h"
        );
        assert_eq!(remote_web_origin("h", None), "https://h");
    }

    #[test]
    fn matches_links_to_the_project() {
        let identity = ProjectIdentity {
            canonical_key: Some("GitHub.com/owner/repo".into()),
            remote_url: Some("https://github.com:8443/owner/repo".into()),
            display_name: Some("Owner/Repo".into()),
            ..Default::default()
        };
        let host = project_change_request_host(Some(&identity), "github");
        assert_eq!(host, "github.com");
        let link = ChangeRequestLink {
            host: "github.com".into(),
            repository: "owner/repo".into(),
            number: 1,
            authority: None,
        };
        assert!(is_change_request_in_project_repository(
            &host,
            &identity,
            (&link).into()
        ));
        let ported = ChangeRequestLink {
            authority: Some("github.com:9000".into()),
            ..link.clone()
        };
        assert!(!is_change_request_in_project_repository(
            &host,
            &identity,
            (&ported).into()
        ));
        let other = ChangeRequestLink {
            repository: "owner/other".into(),
            ..link
        };
        assert!(!is_change_request_in_project_repository(
            &host,
            &identity,
            (&other).into()
        ));
        assert!(is_change_request_on_project_host(
            &host,
            &identity,
            (&other).into()
        ));
        assert_eq!(project_change_request_host(None, "github"), "github");
    }

    #[test]
    fn reads_host_credential_settings() {
        let saved = serde_json::json!({
            "hosts": { " GitHub.COM ": { "account": " me " } },
            "tokens": { "GHE.example.com": "secret" }
        });
        let settings = HostCredentialSettings::read(Some(&saved));
        assert_eq!(
            settings.hosts["github.com"],
            HostAccountChoice {
                account: Some("me".into()),
                enabled: true
            }
        );
        assert_eq!(settings.tokens["ghe.example.com"], "secret");
        assert_eq!(
            HostCredentialSettings::read(Some(&serde_json::json!({"hosts": 3}))),
            HostCredentialSettings::default()
        );
        assert_eq!(
            HostCredentialSettings::read(None),
            HostCredentialSettings::default()
        );
    }
}
