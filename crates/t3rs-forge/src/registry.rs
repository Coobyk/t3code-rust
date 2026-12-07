//! The ordered set of forge definitions, and everything that is asked of "whichever host this is".

use std::collections::HashMap;
use std::sync::Arc;

use t3rs_contracts::{RepositoryIdentity, SourceControlProviderInfo};

use crate::definition::*;
use crate::git_remote::{
    canonical_repository_path, normalize_git_remote_url, parse_git_remote_host,
    parse_git_remote_repository, GitRemoteHost,
};
use crate::text::{host, http_url, origin};

pub type Definition = Arc<dyn SourceControlDefinition>;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("Source control host '{kind}' is defined more than once.")]
pub struct DuplicateDefinitionError {
    pub kind: String,
}

#[derive(Clone)]
pub struct ParsedChangeRequest {
    pub definition: Definition,
    pub link: ParsedChangeRequestUrl,
}

#[derive(Clone)]
pub struct ParsedIssue {
    pub definition: Definition,
    pub link: IssueLink,
}

#[derive(Clone)]
pub struct ParsedCommit {
    pub definition: Definition,
    pub link: CommitLink,
}

#[derive(Clone)]
pub struct SourceControlMedia {
    pub definition: Definition,
    pub media: SourceControlMediaUrl,
}

#[derive(Debug, Clone, Default)]
pub struct RegistryOptions {
    /// Hosts whose URL routes are specific, asked before hosts that accept a route on any hostname.
    pub claim_change_request_urls_first: Vec<&'static str>,
    /// Remote recognition needs its own order because one hostname can carry several hosts' labels.
    pub recognize_remotes_in: Vec<&'static str>,
}

/// `definitions` sets display order and the fallback for repositories with an unknown host.
pub struct SourceControlDefinitionRegistry {
    definitions: Vec<Definition>,
    by_kind: HashMap<String, usize>,
    claim_order: Vec<usize>,
    recognition_order: Vec<usize>,
    unknown: Definition,
}

fn in_order(definitions: &[Definition], first_kinds: &[&'static str]) -> Vec<usize> {
    let mut order: Vec<usize> = Vec::with_capacity(definitions.len());
    for kind in first_kinds {
        if let Some(index) = definitions
            .iter()
            .position(|definition| definition.kind().as_str() == *kind)
        {
            order.push(index);
        }
    }
    let first = order.clone();
    order.extend((0..definitions.len()).filter(|index| !first.contains(index)));
    order
}

// Keys persisted before paths had one spelling still compare equal.
fn canonical_key_path(key: &str) -> String {
    match key.split_once('/') {
        Some((host, path)) => format!("{host}/{}", canonical_repository_path(path)),
        None => key.to_owned(),
    }
}

impl SourceControlDefinitionRegistry {
    pub fn new(
        definitions: Vec<Definition>,
        options: RegistryOptions,
    ) -> Result<Self, DuplicateDefinitionError> {
        let mut by_kind = HashMap::new();
        for (index, definition) in definitions.iter().enumerate() {
            let kind = definition.kind().as_str().to_owned();
            if by_kind.insert(kind.clone(), index).is_some() {
                return Err(DuplicateDefinitionError { kind });
            }
        }
        Ok(Self {
            claim_order: in_order(&definitions, &options.claim_change_request_urls_first),
            recognition_order: in_order(&definitions, &options.recognize_remotes_in),
            definitions,
            by_kind,
            unknown: Arc::new(UnknownSourceControl),
        })
    }

    pub fn definitions(&self) -> &[Definition] {
        &self.definitions
    }

    fn claiming(&self) -> impl Iterator<Item = &Definition> {
        self.claim_order
            .iter()
            .map(|index| &self.definitions[*index])
    }

    fn recognizing(&self) -> impl Iterator<Item = &Definition> {
        self.recognition_order
            .iter()
            .map(|index| &self.definitions[*index])
    }

    /// The definition of `kind`; the first definition when no kind is given; the unknown client
    /// for a kind this registry does not hold.
    pub fn get(&self, kind: Option<&str>) -> Definition {
        let found = match kind {
            None => self.definitions.first().cloned(),
            Some(kind) => self.find(kind),
        };
        found.unwrap_or_else(|| self.unknown.clone())
    }

    pub fn find(&self, kind: &str) -> Option<Definition> {
        self.by_kind
            .get(kind)
            .map(|index| self.definitions[*index].clone())
    }

    pub fn find_by_public_host(&self, hostname: &str) -> Option<Definition> {
        let host = hostname.to_lowercase();
        self.definitions
            .iter()
            .find(|definition| definition.public_host() == Some(host.as_str()))
            .cloned()
    }

    /// The host whose public host is `hostname` or a parent domain of it, such as GitHub for
    /// `gist.github.com`: which host a link is on, not one that can be read from.
    pub fn find_by_public_domain(&self, hostname: &str) -> Option<Definition> {
        let host = hostname.to_lowercase();
        self.definitions
            .iter()
            .find(|definition| {
                definition
                    .public_host()
                    .is_some_and(|public| host == public || host.ends_with(&format!(".{public}")))
            })
            .cloned()
    }

    /// The first host, in claim order, that reads `url` as one of its change requests.
    pub fn parse_change_request_url(&self, value: &str) -> Option<ParsedChangeRequest> {
        let url = http_url(value)?;
        self.claiming().find_map(|definition| {
            definition
                .parse_change_request_url(&url)
                .map(|link| ParsedChangeRequest {
                    definition: definition.clone(),
                    link,
                })
        })
    }

    /// The first host, in claim order, that reads `url` as one of its issues, or `kind` alone.
    pub fn parse_issue_url(&self, value: &str, kind: Option<&str>) -> Option<ParsedIssue> {
        let url = http_url(value)?;
        match kind {
            None => self.claiming().find_map(|definition| {
                definition
                    .parse_issue_url(&url, false)
                    .map(|link| ParsedIssue {
                        definition: definition.clone(),
                        link,
                    })
            }),
            Some(kind) => {
                let definition = self.find(kind)?;
                definition
                    .parse_issue_url(&url, true)
                    .map(|link| ParsedIssue { definition, link })
            }
        }
    }

    pub fn parse_commit_url(&self, value: &str, kind: Option<&str>) -> Option<ParsedCommit> {
        let url = http_url(value)?;
        match kind {
            None => self.claiming().find_map(|definition| {
                definition
                    .parse_commit_url(&url, false)
                    .map(|link| ParsedCommit {
                        definition: definition.clone(),
                        link,
                    })
            }),
            Some(kind) => {
                let definition = self.find(kind)?;
                definition
                    .parse_commit_url(&url, true)
                    .map(|link| ParsedCommit { definition, link })
            }
        }
    }

    pub fn find_by_change_request_url(&self, url: &str) -> Option<Definition> {
        self.parse_change_request_url(url)
            .map(|parsed| parsed.definition)
    }

    pub fn host_label_for_change_request_url(&self, url: &str) -> &'static str {
        self.parse_change_request_url(url)
            .map_or("the host", |parsed| parsed.definition.label())
    }

    pub fn is_same_change_request(&self, left: &str, right: &str) -> bool {
        match (
            self.parse_change_request_url(left),
            self.parse_change_request_url(right),
        ) {
            (Some(a), Some(b)) => a.link.link == b.link.link,
            _ => false,
        }
    }

    pub fn change_request_url_from_reference_autolink(&self, value: &str) -> Option<String> {
        let url = http_url(value)?;
        self.claiming()
            .find_map(|definition| definition.change_request_url_from_reference_autolink(&url))
    }

    fn remote_owner(&self, remote: &GitRemoteHost) -> Option<&Definition> {
        self.recognizing()
            .find(|definition| definition.recognize_remote(remote).is_some())
    }

    /// The repository a page URL copied from a browser is in, such as a branch or file view.
    pub fn repository_url_from_page(&self, value: &str) -> Option<String> {
        let url = http_url(value)?;
        // A recognized host's paths are its own, so another host's any-host route never rewrites them.
        if let Some(owner) =
            parse_git_remote_host(value).and_then(|remote| self.remote_owner(&remote))
        {
            return owner.repository_url_from_page(&url, true);
        }
        // Elsewhere a path ending in `.git` is already a clone URL, whatever routes it contains.
        if url
            .path()
            .strip_suffix('/')
            .unwrap_or(url.path())
            .ends_with(".git")
        {
            return None;
        }
        // On an unrecognized host, only rewrite when every route that matches agrees. A route that
        // answers with the page itself says it may already be the clone URL.
        let mut answers: Vec<String> = Vec::new();
        for definition in self.claiming() {
            if let Some(answer) = definition.repository_url_from_page(&url, false) {
                if !answers.contains(&answer) {
                    answers.push(answer);
                }
            }
        }
        match answers.as_slice() {
            [only] if only != url.as_str() => Some(only.clone()),
            _ => None,
        }
    }

    /// The host a remote is on, from the first definition in recognition order that claims it, or
    /// an unknown host. `None` when the remote names no host.
    pub fn recognize_remote(&self, remote_url: &str) -> Option<SourceControlProviderInfo> {
        let remote = parse_git_remote_host(remote_url)?;
        Some(
            self.recognizing()
                .find_map(|definition| definition.recognize_remote(&remote))
                .unwrap_or_else(|| unknown_remote_provider(&remote)),
        )
    }

    /// `normalize_git_remote_url`, in the spelling the remote's host uses on the web.
    pub fn repository_key_from_remote(&self, remote_url: &str) -> String {
        let key = normalize_git_remote_url(remote_url);
        let Some(written) = parse_git_remote_repository(remote_url, true) else {
            return key;
        };
        let written = format!("{}/{}", written.host, written.path);
        self.definitions
            .iter()
            .find_map(|definition| definition.repository_key_from_remote(&written))
            .unwrap_or(key)
    }

    fn repository_key_owner(&self, written: &str) -> Option<(&Definition, String)> {
        let key = canonical_key_path(written);
        self.definitions.iter().find_map(|definition| {
            definition
                .canonical_repository_key(&key)
                .map(|canonical| (definition, canonical))
        })
    }

    pub fn canonical_repository_key(&self, key: &str) -> String {
        self.repository_key_owner(key)
            .map_or_else(|| canonical_key_path(key), |(_, canonical)| canonical)
    }

    /// The host that has more than one spelling of `key`, if any does.
    pub fn find_by_repository_key(&self, key: &str) -> Option<Definition> {
        self.repository_key_owner(key)
            .map(|(definition, _)| definition.clone())
    }

    fn definition_of(&self, identity: &ProjectIdentity) -> Option<Definition> {
        self.find(identity.provider.as_ref()?.as_str())
    }

    pub fn repository_selector(&self, identity: Option<&ProjectIdentity>) -> Option<String> {
        let identity = identity?;
        match self.definition_of(identity) {
            Some(definition) => definition.repository_selector(identity),
            None => default_repository_selector(identity),
        }
    }

    /// Where the project's issues live: the host's `issue_scope`, else its repository.
    pub fn issue_scope(&self, identity: Option<&ProjectIdentity>) -> Option<String> {
        let identity = identity?;
        match self
            .definition_of(identity)
            .and_then(|definition| definition.issue_scope(identity))
        {
            Some(scope) => scope,
            None => self.repository_selector(Some(identity)),
        }
    }

    /// The host change requests in the project are listed and keyed under: the definition's own
    /// answer, else the host of the project's repository key, else `kind`.
    pub fn change_request_host(
        &self,
        identity: Option<&ProjectIdentity>,
        kind: Option<&str>,
    ) -> Option<String> {
        kind.and_then(|kind| self.find(kind))
            .and_then(|definition| definition.change_request_host(identity))
            .or_else(|| project_key_host(identity))
            .or_else(|| kind.map(str::to_owned))
    }

    /// Every repository whose issues are the project's own: its primary one, then the fork its
    /// `origin` remote names when that is on the same host. Empty for a project with no host.
    pub fn issue_bindings(&self, identity: Option<&RepositoryIdentity>) -> Vec<IssueBinding> {
        let Some(repository) = identity else {
            return Vec::new();
        };
        let Some(tracker) = repository
            .provider
            .clone()
            .filter(|kind| kind.as_str() != "unknown")
        else {
            return Vec::new();
        };
        let identity = ProjectIdentity::from(repository);
        let Some(scope) = self.issue_scope(Some(&identity)) else {
            return Vec::new();
        };
        let host_name = self
            .change_request_host(Some(&identity), Some(tracker.as_str()))
            .unwrap_or_else(|| tracker.as_str().to_owned());
        let primary = IssueBinding {
            tracker: tracker.clone(),
            host: host_name.clone(),
            scope: scope.clone(),
        };
        let Some(origin_remote) = repository.origin.as_ref() else {
            return vec![primary];
        };
        // The origin keeps no provider or web URL, so it is read only on the primary's server. Keys
        // drop schemes and ports, so an HTTP origin must match the primary's remote, its web
        // address when the remote is SSH, else the issue host.
        let origin_identity = ProjectIdentity::from(origin_remote);
        let origin_url = origin_remote.remote_url.as_deref().and_then(http_url);
        let primary_url = http_url(&repository.locator.remote_url)
            .or_else(|| repository.web_url.as_deref().and_then(http_url));
        let elsewhere = origin_url.is_some_and(|origin_url| match &primary_url {
            None => host(&origin_url) != host_name,
            Some(primary_url) => origin(&origin_url) != origin(primary_url),
        });
        if project_key_host(Some(&origin_identity)) != project_key_host(Some(&identity))
            || elsewhere
        {
            return vec![primary];
        }
        let origin_scope = self.issue_scope(Some(&ProjectIdentity {
            provider: Some(tracker.clone()),
            canonical_key: Some(origin_remote.canonical_key.clone()),
            display_name: Some(origin_remote.display_name.clone().unwrap_or_else(|| {
                origin_remote
                    .canonical_key
                    .split('/')
                    .skip(1)
                    .collect::<Vec<_>>()
                    .join("/")
            })),
            ..ProjectIdentity::default()
        }));
        match origin_scope {
            Some(origin_scope) if origin_scope.to_lowercase() != scope.to_lowercase() => {
                vec![
                    primary,
                    IssueBinding {
                        tracker,
                        host: host_name,
                        scope: origin_scope,
                    },
                ]
            }
            _ => vec![primary],
        }
    }

    /// The first host, in registry order, that keeps `url` behind a credential.
    pub fn media_url(&self, value: &str) -> Option<SourceControlMedia> {
        let url = http_url(value)?;
        self.definitions.iter().find_map(|definition| {
            definition.media_url(&url).map(|media| SourceControlMedia {
                definition: definition.clone(),
                media,
            })
        })
    }
}
