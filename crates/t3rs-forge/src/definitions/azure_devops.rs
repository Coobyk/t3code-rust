//! Azure DevOps Services and Server.

use std::sync::LazyLock;

use regex::Regex;
use t3rs_contracts::{PullRequestAction, SourceControlProviderInfo, SourceControlProviderKind};
use url::Url;

use crate::definition::*;
use crate::git_remote::{canonical_repository_path, regex, GitRemoteHost};
use crate::text::{decode_url_path_segment, host, hostname};

pub const KIND: &str = "azure-devops";

// Azure DevOps Server runs on any hostname; its `_git` route identifies it.
static CHANGE_REQUEST_PATH: LazyLock<Regex> =
    regex!(r"^/((?:[^/]+/)*_git/[^/]+)/pullrequest/([0-9]+)(?:/|$)");
static COMMIT_PATH: LazyLock<Regex> =
    regex!(r"(?i)^/((?:[^/]+/)*_git/[^/]+)/commit/([0-9a-f]+)/?$");
// Work items belong to the project: /{organization}/{project}/_workitems/edit/{id}.
static WORK_ITEM_PATH: LazyLock<Regex> = regex!(r"^/([^/]+/[^/]+)/_workitems/edit/([0-9]+)(?:/|$)");
// A legacy organization is its hostname: https://{organization}.visualstudio.com/{project}/...
static LEGACY_WORK_ITEM_PATH: LazyLock<Regex> =
    regex!(r"^/([^/]+)/_workitems/edit/([0-9]+)(?:/|$)");
static CHECKOUT_COMMAND: LazyLock<Regex> = regex!(r"(?i)^az\s+repos\s+pr\s+checkout\s+(.+)$");
static CHANGE_REQUEST_REFERENCE: LazyLock<Regex> = regex!(
    r"(?is)^https://(?:dev\.azure\.com/[^/\s]+(?:/[^/\s]+)?|[^/\s]+\.visualstudio\.com(?:/DefaultCollection)?(?:/[^/\s]+)?)/_git/[^/\s]+/pullrequest/(\d+)(?:[/?#].*)?$"
);
static SSH_KEY: LazyLock<Regex> =
    regex!(r"^(ssh\.dev\.azure\.com|vs-ssh\.visualstudio\.com)/v3/([^/]+)/([^/]+)/([^/]+)$");
static LEGACY_KEY: LazyLock<Regex> =
    regex!(r"^([^./]+)\.visualstudio\.com/(?:defaultcollection/)?((?:[^/]+/)?_git/[^/]+)$");
static SHORTHAND_KEY: LazyLock<Regex> =
    regex!(r"^(dev\.azure\.com/[^/]+)/(?:defaultcollection/)?_git/([^/]+)$");
static DEFAULT_COLLECTION_SCOPE: LazyLock<Regex> = regex!(r"^defaultcollection/([^/]+)$");
// Completing or abandoning is a status change, the same `update` this package runs.
static CLOSE_COMMAND: LazyLock<Regex> = regex!(
    r#"(?-u:\b)az\s+repos\s+pr\s+update(?-u:\b)[^;&|]*--status[\s=]+["']?(?:completed|abandoned)(?-u:\b)"#
);

// `ssh.dev.azure.com` is the default SSH clone host, so any `*.dev.azure.com` subdomain is Azure.
// Legacy hosts stay under `.visualstudio.com`, including `vs-ssh.visualstudio.com`.
fn is_azure_hostname(host_name: &str) -> bool {
    host_name == "dev.azure.com"
        || host_name.ends_with(".dev.azure.com")
        || host_name.ends_with(".visualstudio.com")
}

/// Azure alone addresses one repository under two names that share no part: `ssh.dev.azure.com`
/// and `v3/{org}/{project}/{repo}` over SSH, against `dev.azure.com` and
/// `{org}/{project}/_git/{repo}` everywhere a person sees it.
fn repository_key_from_remote(key: &str) -> Option<String> {
    let Some(captures) = SSH_KEY.captures(key) else {
        // Azure takes a name as written, so its keys keep the `.git` other hosts drop.
        return is_azure_hostname(key.split('/').next().unwrap_or("")).then(|| key.to_owned());
    };
    let (organization, project, repository) = (&captures[2], &captures[3], &captures[4]);
    Some(if &captures[1] == "ssh.dev.azure.com" {
        format!("dev.azure.com/{organization}/{project}/_git/{repository}")
    } else {
        format!("{organization}.visualstudio.com/{project}/_git/{repository}")
    })
}

/// Every spelling of an Azure DevOps Services repository, on `dev.azure.com`.
fn canonical_repository_key(key: &str) -> Option<String> {
    let canonical = SSH_KEY.replace(key, "dev.azure.com/${2}/${3}/_git/${4}");
    let canonical = LEGACY_KEY.replace(&canonical, "dev.azure.com/${1}/${2}");
    // Shorthand URLs omit a project named like its repository; DefaultCollection is reserved.
    let canonical = SHORTHAND_KEY.replace(&canonical, "${1}/${2}/_git/${2}");
    canonical
        .starts_with("dev.azure.com/")
        .then(|| canonical.into_owned())
}

fn checkout_command_id(args: &str) -> Option<String> {
    let parts: Vec<&str> = args.split_whitespace().collect();
    for (index, part) in parts.iter().enumerate() {
        if *part == "--id" || *part == "-i" {
            return parts.get(index + 1).map(|id| (*id).to_owned());
        }
        if let Some(id) = part.strip_prefix("--id=") {
            return (!id.is_empty()).then(|| id.to_owned());
        }
    }
    parts
        .iter()
        .find(|part| !part.starts_with('-'))
        .map(|id| (*id).to_owned())
}

fn canonical_host_and_path(host_name: &str, repository: &str) -> (String, String) {
    let key = format!("{host_name}/{repository}").to_lowercase();
    let canonical = canonical_repository_key(&key).unwrap_or(key);
    let mut parts = canonical.splitn(2, '/');
    let canonical_host = parts
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(host_name)
        .to_owned();
    (canonical_host, parts.next().unwrap_or("").to_owned())
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AzureDevOps;

impl SourceControlDefinition for AzureDevOps {
    fn kind(&self) -> SourceControlProviderKind {
        provider_kind(KIND)
    }
    fn label(&self) -> &'static str {
        "Azure DevOps"
    }
    fn repository_path_hint(&self) -> &'static str {
        "project/repository"
    }
    // `az repos` reads need the checkout's organization and project, so a bare hostname names no
    // repository this client can act on.
    fn public_host(&self) -> Option<&'static str> {
        None
    }
    fn publish_description(&self) -> &'static str {
        "dev.azure.com"
    }
    fn publish_host(&self, _signed_in_host: Option<&str>) -> String {
        "dev.azure.com".to_owned()
    }
    fn new_repository_owner(&self, _account: Option<&str>) -> Option<Option<String>> {
        None
    }
    fn default_clone_transport(&self) -> CloneTransport {
        CloneTransport::Ssh
    }
    fn change_request_url(&self, input: &ChangeRequestUrlInput) -> Option<String> {
        if let Some(web_url) = input.web_url.as_deref().filter(|web| !web.is_empty()) {
            return Some(change_request_url_below(
                web_url,
                &format!("pullrequest/{}", input.number),
            ));
        }
        let (canonical_host, path) = canonical_host_and_path(&input.host, &input.repository);
        Some(format!(
            "{}/{path}/pullrequest/{}",
            remote_web_origin(&canonical_host, input.remote_url.as_deref()),
            input.number
        ))
    }
    fn commit_url(&self, input: &CommitUrlInput) -> Option<String> {
        let (canonical_host, repository) = canonical_host_and_path(&input.host, &input.repository);
        build_commit_url(
            &CommitUrlInput {
                host: canonical_host,
                repository,
                ..input.clone()
            },
            "commit",
        )
    }
    fn parse_commit_url(&self, url: &Url, _known: bool) -> Option<CommitLink> {
        parse_commit_path(url, &COMMIT_PATH)
    }
    // Servers on different ports are different servers, so a port stays in the link.
    fn parse_change_request_url(&self, url: &Url) -> Option<ParsedChangeRequestUrl> {
        let mut parsed = parse_change_request_path(url, &CHANGE_REQUEST_PATH)?;
        if url.port().is_some() {
            parsed.link.authority = Some(host(url).to_lowercase());
        }
        Some(parsed)
    }
    // A project named with spaces arrives percent-encoded; the binding it is matched against is not.
    fn parse_issue_url(&self, url: &Url, _known: bool) -> Option<IssueLink> {
        let legacy = hostname(url).to_lowercase().ends_with(".visualstudio.com");
        let link = parse_issue_path(url, &WORK_ITEM_PATH).or_else(|| {
            legacy
                .then(|| parse_issue_path(url, &LEGACY_WORK_ITEM_PATH))
                .flatten()
        })?;
        let scope = link
            .scope
            .split('/')
            .map(decode_url_path_segment)
            .collect::<Vec<_>>()
            .join("/")
            .to_lowercase();
        // On legacy hosts the default collection is optional in a work item URL.
        let scope_alias = if !legacy {
            None
        } else if let Some(captures) = DEFAULT_COLLECTION_SCOPE.captures(&scope) {
            Some(captures[1].to_owned())
        } else if scope.contains('/') {
            None
        } else {
            Some(format!("defaultcollection/{scope}"))
        };
        Some(IssueLink {
            scope,
            scope_alias,
            ..link
        })
    }
    fn change_request_actions(&self) -> &'static [PullRequestAction] {
        use PullRequestAction::*;
        &[
            Merge,
            Ready,
            Draft,
            Close,
            Reopen,
            EnableAutoMerge,
            DisableAutoMerge,
        ]
    }
    fn checkout_command(&self, change_request: &ChangeRequestCheckoutInput) -> Option<String> {
        Some(format!(
            "az repos pr checkout --id {}",
            change_request.number
        ))
    }
    fn change_request_close_command(&self) -> Option<&'static Regex> {
        Some(&CLOSE_COMMAND)
    }
    fn hard_line_breaks(&self) -> bool {
        true
    }
    fn checkout_command_argument(&self, input: &str) -> Option<String> {
        checkout_command_id(CHECKOUT_COMMAND.captures(input)?.get(1)?.as_str())
    }
    // A project or repository named with spaces is pasted as written; its URL encodes them.
    fn is_change_request_reference(&self, url: &str) -> bool {
        Url::parse(url).is_ok_and(|url| CHANGE_REQUEST_REFERENCE.is_match(url.as_str()))
    }
    fn recognize_remote(&self, remote: &GitRemoteHost) -> Option<SourceControlProviderInfo> {
        is_azure_hostname(&remote.hostname).then(|| SourceControlProviderInfo {
            kind: provider_kind(KIND),
            name: "Azure DevOps".to_owned(),
            base_url: format!("https://{}", remote.host),
        })
    }
    /// `az repos pr list --repository` takes a name; organisation and project come from checkout.
    /// Decode the remote URL's name segment: `az` treats escapes literally and returns 404.
    fn repository_selector(&self, identity: &ProjectIdentity) -> Option<String> {
        let display_name = identity.display_name.as_deref().unwrap_or("");
        let last = display_name
            .split('/')
            .filter(|part| *part != "_git")
            .next_back();
        let name = identity
            .name
            .as_deref()
            .filter(|name| !name.is_empty())
            .or(last)
            .filter(|name| !name.is_empty())?;
        Some(decode_url_path_segment(name))
    }
    // Work items belong to the project: `organization/project` out of the remote's
    // `organization/project/_git/repository`. A shorter path depends on the host.
    fn issue_scope(&self, identity: &ProjectIdentity) -> Option<Option<String>> {
        let segments: Vec<String> = identity
            .display_name
            .as_deref()
            .unwrap_or("")
            .split('/')
            .filter(|part| !part.is_empty())
            .map(decode_url_path_segment)
            .collect();
        let at = segments.iter().position(|segment| segment == "_git");
        if at == Some(2) {
            return Some(Some(segments[..2].join("/")));
        }
        let repository = segments.get(at.map_or(0, |at| at + 1));
        let (Some(at @ (0 | 1)), Some(repository)) = (at, repository) else {
            return Some(None);
        };
        let key_host = identity
            .canonical_key
            .as_deref()
            .and_then(|key| key.split('/').next())
            .unwrap_or("")
            .to_lowercase();
        let legacy = key_host.ends_with(".visualstudio.com");
        let first = segments.first().map(String::as_str).unwrap_or("");
        Some(if at == 0 {
            legacy.then(|| repository.clone())
        } else if key_host == "dev.azure.com" {
            Some(format!("{first}/{repository}"))
        } else if !legacy {
            None
        } else if first.to_lowercase() == "defaultcollection" {
            // Work item URLs on a legacy host leave the collection out.
            Some(repository.clone())
        } else {
            Some(first.to_owned())
        })
    }
    fn repository_key_from_remote(&self, key: &str) -> Option<String> {
        repository_key_from_remote(key)
    }
    fn canonical_repository_key(&self, key: &str) -> Option<String> {
        canonical_repository_key(key)
    }
    fn is_change_request_in_repository(
        &self,
        identity: &ProjectIdentity,
        link: LinkTarget<'_>,
    ) -> bool {
        if !is_change_request_authority_of_project(identity, link) {
            return false;
        }
        let project_key =
            canonical_repository_path(identity.canonical_key.as_deref().unwrap_or(""));
        let link_key = canonical_repository_path(&format!("{}/{}", link.host, link.repository));
        canonical_repository_key(&project_key).unwrap_or(project_key)
            == canonical_repository_key(&link_key).unwrap_or(link_key)
    }
    fn can_read_change_request_on_host(
        &self,
        _identity: &ProjectIdentity,
        _link: LinkTarget<'_>,
    ) -> bool {
        false
    }
}
