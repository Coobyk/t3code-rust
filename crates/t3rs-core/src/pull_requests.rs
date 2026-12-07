//! Identity of thread pull-request links.
//!
//! Upstream canonicalizes link keys through a forge registry that lives with
//! source control. Core stays registry-free: callers that own a registry
//! implement [`PullRequestKeys`]; [`PlainPullRequestKeys`] compares the
//! stored host/repository case-insensitively, which matches upstream for
//! links whose keys were already canonical when stored.

use t3rs_contracts::{
    OrchestrationV2AppThread, ThreadLinkedPullRequest, ThreadPullRequestLink,
    ThreadPullRequestLinkSource,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PullRequestKey {
    pub host: String,
    pub repository: String,
    pub number: u64,
}

pub trait PullRequestKeys {
    /// Canonical key of a `host`/`repository`/`number` triple.
    fn normalize(
        &self,
        host: &str,
        repository: &str,
        number: u64,
        url: Option<&str>,
    ) -> PullRequestKey;

    /// Key of a pre-multi-link `linkedPullRequest` record, which stored no host.
    fn key_of_legacy(&self, linked: &ThreadLinkedPullRequest) -> PullRequestKey;

    fn key_of_link(&self, link: &ThreadPullRequestLink) -> PullRequestKey {
        self.normalize(&link.host, &link.repository, link.number, Some(&link.url))
    }
}

/// Registry-free keys: trimmed, lower-cased host and repository.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlainPullRequestKeys;

impl PullRequestKeys for PlainPullRequestKeys {
    fn normalize(
        &self,
        host: &str,
        repository: &str,
        number: u64,
        _url: Option<&str>,
    ) -> PullRequestKey {
        PullRequestKey {
            host: host.trim().to_lowercase(),
            repository: repository.trim().to_lowercase(),
            number,
        }
    }

    fn key_of_legacy(&self, linked: &ThreadLinkedPullRequest) -> PullRequestKey {
        let host = url_host(&linked.url).unwrap_or_default();
        PullRequestKey {
            host: if host.is_empty() {
                "unknown".to_owned()
            } else {
                host
            },
            repository: linked.repository.trim().to_lowercase(),
            number: linked.number,
        }
    }
}

fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?;
    Some(host.trim().to_lowercase())
}

/// Older event payloads stored one link; an explicit empty array means it was unlinked.
pub fn thread_pull_requests_of(
    thread: &OrchestrationV2AppThread,
    keys: &dyn PullRequestKeys,
) -> Vec<ThreadPullRequestLink> {
    if let Some(links) = &thread.pull_requests {
        return links.clone();
    }
    match &thread.linked_pull_request {
        Some(Some(linked)) => {
            let key = keys.key_of_legacy(linked);
            vec![ThreadPullRequestLink {
                host: key.host,
                repository: key.repository,
                number: key.number,
                url: linked.url.clone(),
                repository_web_url: None,
                source: ThreadPullRequestLinkSource::Manual,
                linked_at: "1970-01-01T00:00:00.000Z".to_owned(),
                snapshot: None,
                stack: None,
                watch: None,
                ended_watch: None,
            }]
        }
        _ => Vec::new(),
    }
}

/// Ends a link's watch, keeping the last one as `endedWatch`.
pub fn end_pull_request_watch(link: &mut ThreadPullRequestLink) {
    if let Some(previous) = link.watch.take() {
        link.ended_watch = Some(previous);
    }
}
