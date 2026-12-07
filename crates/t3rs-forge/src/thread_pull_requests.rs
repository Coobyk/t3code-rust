//! Thread pull-request identity, stacks and badges.
//!
//! Identity reads a link's URL through the forges in a registry, so each side binds these once
//! to its own registry. Nothing here caches: every function is a pure pass over the links it is
//! given, and callers that render repeatedly memoize on their own link revision.

use std::collections::{HashMap, HashSet};

use chrono::DateTime;
use t3rs_contracts::{
    OrchestrationV2AppThread, PullRequestState, ThreadLinkedPullRequest, ThreadPullRequestLink,
    ThreadPullRequestLinkSource,
};
use t3rs_core::pull_requests::{PullRequestKey, PullRequestKeys};
use url::Url;

use crate::definition::ChangeRequestLink;
use crate::git_remote::canonical_repository_path;
use crate::registry::SourceControlDefinitionRegistry;
use crate::text::hostname;

/// A pull request named by a link, a parsed URL or a provider record.
#[derive(Debug, Clone, Copy)]
pub struct KeySource<'a> {
    pub host: &'a str,
    pub repository: &'a str,
    pub number: u64,
    pub authority: Option<&'a str>,
    pub url: Option<&'a str>,
}

impl<'a> From<&'a ThreadPullRequestLink> for KeySource<'a> {
    fn from(link: &'a ThreadPullRequestLink) -> Self {
        Self {
            host: &link.host,
            repository: &link.repository,
            number: link.number,
            authority: None,
            url: Some(&link.url),
        }
    }
}

impl<'a> From<&'a ChangeRequestLink> for KeySource<'a> {
    fn from(link: &'a ChangeRequestLink) -> Self {
        Self {
            host: &link.host,
            repository: &link.repository,
            number: link.number,
            authority: link.authority.as_deref(),
            url: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainKind {
    /// The forge reports the stack itself.
    Native,
    /// Inferred from one pull request's base being another's head.
    Derived,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadPullRequestChain<'l> {
    pub kind: ChainKind,
    pub layers: Vec<&'l ThreadPullRequestLink>,
    /// One per layer: 0 for the base, parent's depth + 1 above it. Siblings share a depth.
    pub depths: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ThreadCurrentPullRequest<'l> {
    Single {
        link: &'l ThreadPullRequestLink,
    },
    Stack {
        open: Vec<&'l ThreadPullRequestLink>,
        top: &'l ThreadPullRequestLink,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeState {
    Open,
    Closed,
    Merged,
    Draft,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadPullRequestBadge {
    Stack { layers: usize, state: BadgeState },
    PullRequest { others: usize, state: BadgeState },
}

/// What a badge reads of one link; `None` for a link whose state has not loaded.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkStatus {
    pub state: PullRequestState,
    pub is_draft: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PullRequestListLine<'l> {
    pub link: &'l ThreadPullRequestLink,
    pub depth: usize,
    pub chain_key: String,
    pub stack: Option<(ChainKind, usize)>,
}

fn parse_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp_millis())
}

fn is_open(link: &ThreadPullRequestLink) -> bool {
    link.snapshot
        .as_ref()
        .is_none_or(|snapshot| snapshot.state == PullRequestState::Open)
}

/// Milliseconds of the link's last known change; 0 when unreadable.
pub fn thread_pull_request_updated_at_ms(link: &ThreadPullRequestLink) -> i64 {
    let value = link
        .snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.updated_at.as_deref())
        .unwrap_or(&link.linked_at);
    parse_ms(value).unwrap_or(0)
}

fn linked_at_ms(link: &ThreadPullRequestLink) -> i64 {
    parse_ms(&link.linked_at).unwrap_or(0)
}

/// A PR that landed on a branch before the PR from that branch was linked is not a layer on it.
fn landed_before_linked(link: &ThreadPullRequestLink, parent: &ThreadPullRequestLink) -> bool {
    let Some(snapshot) = link
        .snapshot
        .as_ref()
        .filter(|snapshot| snapshot.state != PullRequestState::Open)
    else {
        return false;
    };
    let landed = snapshot
        .merged_at
        .clone()
        .flatten()
        .or_else(|| snapshot.closed_at.clone().flatten())
        .and_then(|value| parse_ms(&value));
    matches!((landed, parse_ms(&parent.linked_at)), (Some(landed), Some(linked)) if landed < linked)
}

/// Tombstones prevent sync from re-adding hidden members.
pub fn visible_thread_pull_requests(
    links: &[ThreadPullRequestLink],
) -> Vec<&ThreadPullRequestLink> {
    links
        .iter()
        .filter(|link| link.source != ThreadPullRequestLinkSource::StackDismissed)
        .collect()
}

fn layers_from_top<'l>(chain: &ThreadPullRequestChain<'l>) -> Vec<&'l ThreadPullRequestLink> {
    let mut order: Vec<usize> = (0..chain.layers.len()).collect();
    order.sort_by(|left, right| {
        chain.depths[*right]
            .cmp(&chain.depths[*left])
            .then(right.cmp(left))
    });
    order.into_iter().map(|index| chain.layers[index]).collect()
}

fn key_string(key: &PullRequestKey) -> String {
    format!("{}/{}#{}", key.host, key.repository, key.number)
}

#[derive(Clone, Copy)]
pub struct ThreadPullRequests<'r> {
    registry: &'r SourceControlDefinitionRegistry,
}

impl<'r> ThreadPullRequests<'r> {
    pub fn new(registry: &'r SourceControlDefinitionRegistry) -> Self {
        Self { registry }
    }

    fn parse(&self, url: &str) -> Option<ChangeRequestLink> {
        self.registry
            .parse_change_request_url(url)
            .map(|parsed| parsed.link.link)
    }

    pub fn normalize_key(&self, key: KeySource<'_>) -> PullRequestKey {
        let parsed = key.url.and_then(|url| self.parse(url));
        let authority = key.authority.map(str::to_owned).or_else(|| {
            parsed
                .filter(|parsed| {
                    parsed.repository == canonical_repository_path(key.repository.trim())
                        && parsed.number == key.number
                })
                .and_then(|parsed| parsed.authority)
        });
        let canonical = self.registry.canonical_repository_key(&format!(
            "{}/{}",
            authority
                .as_deref()
                .unwrap_or(key.host)
                .trim()
                .to_lowercase(),
            key.repository.trim().to_lowercase()
        ));
        let (host, repository) = canonical.split_once('/').unwrap_or((&canonical, ""));
        PullRequestKey {
            host: host.to_owned(),
            repository: repository.to_owned(),
            number: key.number,
        }
    }

    /// The key of a pre-multi-link `linkedPullRequest` record, which stored no host.
    pub fn legacy_key(
        &self,
        repository: &str,
        number: u64,
        url: &str,
        fallback_host: Option<&str>,
    ) -> PullRequestKey {
        if let Some(parsed) = self.parse(url).filter(|parsed| parsed.number == number) {
            if parsed.authority.is_some()
                || self
                    .registry
                    .find_by_repository_key(&format!("{}/{}", parsed.host, parsed.repository))
                    .is_some()
            {
                return self.normalize_key(KeySource::from(&parsed));
            }
        }
        let host = match fallback_host {
            Some(host) => host.to_owned(),
            None => Url::parse(url)
                .map(|url| hostname(&url))
                .unwrap_or_else(|_| "unknown".to_owned()),
        };
        let host = host.trim().to_lowercase();
        PullRequestKey {
            host: if host.is_empty() {
                "unknown".to_owned()
            } else {
                host
            },
            repository: repository.trim().to_lowercase(),
            number,
        }
    }

    pub fn keys_equal(&self, left: KeySource<'_>, right: KeySource<'_>) -> bool {
        self.normalize_key(left) == self.normalize_key(right)
    }

    /// `host/repository#number` of the normalized key.
    pub fn key_of(&self, key: KeySource<'_>) -> String {
        key_string(&self.normalize_key(key))
    }

    pub fn resolve_chains<'l>(
        &self,
        links: &'l [ThreadPullRequestLink],
    ) -> Vec<ThreadPullRequestChain<'l>> {
        let visible = visible_thread_pull_requests(links);
        // Normalizing parses the link's URL, so each link is normalized once per pass.
        let keys: Vec<PullRequestKey> = visible
            .iter()
            .map(|link| self.normalize_key(KeySource::from(*link)))
            .collect();
        let identities: Vec<String> = keys.iter().map(key_string).collect();
        let mut chains = Vec::new();
        let mut placed: HashSet<&str> = HashSet::new();

        let mut stack_order: Vec<String> = Vec::new();
        let mut native: HashMap<String, Vec<usize>> = HashMap::new();
        for (index, link) in visible.iter().enumerate() {
            let Some(stack) = &link.stack else { continue };
            let stack_key = format!(
                "{}/{}#stack:{}",
                keys[index].host, keys[index].repository, stack.id
            );
            native
                .entry(stack_key.clone())
                .or_insert_with(|| {
                    stack_order.push(stack_key);
                    Vec::new()
                })
                .push(index);
        }
        for stack_key in &stack_order {
            let mut members = native.remove(stack_key).unwrap_or_default();
            // Saved snapshots can lag behind newer members of the same stack.
            let numbers: HashSet<u64> =
                members.iter().map(|index| visible[*index].number).collect();
            let coverage_of = |index: usize| {
                let layers = &visible[index].stack.as_ref().expect("stack member").layers;
                (
                    layers
                        .iter()
                        .filter(|layer| numbers.contains(&layer.number))
                        .count(),
                    layers.len(),
                )
            };
            let mut best = members[0];
            let mut best_coverage = coverage_of(best);
            for member in &members[1..] {
                let coverage = coverage_of(*member);
                if coverage > best_coverage {
                    best = *member;
                    best_coverage = coverage;
                }
            }
            let layers = &visible[best].stack.as_ref().expect("stack member").layers;
            let position = |number: u64| {
                layers
                    .iter()
                    .position(|layer| layer.number == number)
                    .unwrap_or(layers.len())
            };
            members.sort_by_key(|index| position(visible[*index].number));
            for member in &members {
                placed.insert(&identities[*member]);
            }
            chains.push(ThreadPullRequestChain {
                kind: ChainKind::Native,
                depths: (0..members.len()).collect(),
                layers: members.iter().map(|index| visible[*index]).collect(),
            });
        }

        let remaining: Vec<usize> = (0..visible.len())
            .filter(|index| !placed.contains(identities[*index].as_str()))
            .collect();
        let branch_key = |index: usize, branch: &str| {
            format!("{}/{}:{branch}", keys[index].host, keys[index].repository)
        };
        // A head branch two links share names no single parent.
        let mut by_head: HashMap<String, Option<usize>> = HashMap::new();
        for index in &remaining {
            if let Some(snapshot) = &visible[*index].snapshot {
                by_head
                    .entry(branch_key(*index, &snapshot.head_branch))
                    .and_modify(|parent| *parent = None)
                    .or_insert(Some(*index));
            }
        }
        let parent_of = |index: usize| -> Option<usize> {
            let snapshot = visible[index].snapshot.as_ref()?;
            let parent = (*by_head.get(&branch_key(index, &snapshot.base_branch))?)?;
            (parent != index && !landed_before_linked(visible[index], visible[parent]))
                .then_some(parent)
        };
        let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
        for index in &remaining {
            if let Some(parent) = parent_of(*index) {
                children
                    .entry(&identities[parent])
                    .or_default()
                    .push(*index);
            }
        }
        for base in &remaining {
            if parent_of(*base).is_some() {
                continue;
            }
            let mut layers = Vec::new();
            let mut depths = Vec::new();
            let mut pending = vec![(*base, 0usize)];
            while let Some((index, depth)) = pending.pop() {
                // Two links with one identity would otherwise share a child list and expand forever.
                if !placed.insert(&identities[index]) {
                    continue;
                }
                layers.push(visible[index]);
                depths.push(depth);
                if let Some(below) = children.get(identities[index].as_str()) {
                    pending.extend(below.iter().rev().map(|child| (*child, depth + 1)));
                }
            }
            if !layers.is_empty() {
                chains.push(ThreadPullRequestChain {
                    kind: ChainKind::Derived,
                    layers,
                    depths,
                });
            }
        }
        // Links left over sit on a cycle of bases; each stands alone.
        for index in &remaining {
            if !placed.contains(identities[*index].as_str()) {
                chains.push(ThreadPullRequestChain {
                    kind: ChainKind::Derived,
                    layers: vec![visible[*index]],
                    depths: vec![0],
                });
            }
        }
        chains
    }

    pub fn resolve_current<'l>(
        &self,
        links: &'l [ThreadPullRequestLink],
    ) -> Option<ThreadCurrentPullRequest<'l>> {
        let visible = visible_thread_pull_requests(links);
        if visible.is_empty() {
            return None;
        }
        let open: Vec<&ThreadPullRequestLink> = visible
            .iter()
            .copied()
            .filter(|link| is_open(link))
            .collect();
        if open.len() == 1 {
            return Some(ThreadCurrentPullRequest::Single { link: open[0] });
        }
        let chains = self.resolve_chains(links);
        if open.len() > 1 {
            let mut open_chains: Vec<Vec<&ThreadPullRequestLink>> = chains
                .iter()
                .map(|chain| {
                    layers_from_top(chain)
                        .into_iter()
                        .filter(|link| is_open(link))
                        .collect::<Vec<_>>()
                })
                .filter(|layers| !layers.is_empty())
                .collect();
            if open_chains.len() > 1 {
                // Stable, so chains linked at the same time keep their order.
                open_chains.sort_by_key(|layers| {
                    std::cmp::Reverse(
                        layers
                            .iter()
                            .map(|link| linked_at_ms(link))
                            .max()
                            .unwrap_or(i64::MIN),
                    )
                });
            }
            let ordered: Vec<&ThreadPullRequestLink> = open_chains.into_iter().flatten().collect();
            let top = *ordered.first()?;
            return Some(ThreadCurrentPullRequest::Stack { open: ordered, top });
        }
        if let [chain] = chains.as_slice() {
            return layers_from_top(chain)
                .first()
                .map(|link| ThreadCurrentPullRequest::Single { link });
        }
        let mut latest = visible[0];
        let mut latest_at = thread_pull_request_updated_at_ms(latest);
        for link in &visible[1..] {
            let at = thread_pull_request_updated_at_ms(link);
            if at > latest_at {
                latest = link;
                latest_at = at;
            }
        }
        Some(ThreadCurrentPullRequest::Single { link: latest })
    }

    pub fn resolve_current_link<'l>(
        &self,
        links: &'l [ThreadPullRequestLink],
    ) -> Option<&'l ThreadPullRequestLink> {
        self.resolve_current(links).map(|current| match current {
            ThreadCurrentPullRequest::Single { link } => link,
            ThreadCurrentPullRequest::Stack { top, .. } => top,
        })
    }

    /// The badge from saved snapshots.
    pub fn resolve_badge(&self, links: &[ThreadPullRequestLink]) -> Option<ThreadPullRequestBadge> {
        self.resolve_badge_with(links, |link| {
            link.snapshot.as_ref().map(|snapshot| LinkStatus {
                state: snapshot.state.clone(),
                is_draft: Some(snapshot.is_draft),
            })
        })
    }

    /// The badge from a caller-supplied status, such as live state.
    pub fn resolve_badge_with(
        &self,
        links: &[ThreadPullRequestLink],
        status: impl Fn(&ThreadPullRequestLink) -> Option<LinkStatus>,
    ) -> Option<ThreadPullRequestBadge> {
        let visible = visible_thread_pull_requests(links);
        if visible.is_empty() {
            return None;
        }
        let (mut all_draft, mut has_open, mut all_merged) = (true, false, true);
        for link in &visible {
            let entry = status(link);
            let state = entry
                .as_ref()
                .map_or(PullRequestState::Open, |entry| entry.state.clone());
            let is_draft = entry.and_then(|entry| entry.is_draft) == Some(true);
            all_draft &= state == PullRequestState::Open && is_draft;
            has_open |= state == PullRequestState::Open;
            all_merged &= state == PullRequestState::Merged;
        }
        let state = if all_draft {
            BadgeState::Draft
        } else if has_open {
            BadgeState::Open
        } else if all_merged {
            BadgeState::Merged
        } else {
            BadgeState::Closed
        };
        Some(
            if visible.len() > 1 && self.resolve_chains(links).len() == 1 {
                ThreadPullRequestBadge::Stack {
                    layers: visible.len(),
                    state,
                }
            } else {
                ThreadPullRequestBadge::PullRequest {
                    others: visible.len() - 1,
                    state,
                }
            },
        )
    }

    /// Older V2 event payloads stored one link; an explicit empty array means it was unlinked.
    pub fn thread_pull_requests_of(
        &self,
        thread: &OrchestrationV2AppThread,
    ) -> Vec<ThreadPullRequestLink> {
        t3rs_core::pull_requests::thread_pull_requests_of(thread, self)
    }

    /// Unlinking the branch's own pull request leaves a tombstone, so it no longer stands in.
    pub fn is_dismissed(&self, links: &[ThreadPullRequestLink], url: &str) -> bool {
        let mut tombstones = links
            .iter()
            .filter(|link| link.source == ThreadPullRequestLinkSource::StackDismissed)
            .peekable();
        if tombstones.peek().is_none() {
            return false;
        }
        let parsed = self.parse(url);
        let target = url.to_lowercase();
        tombstones.any(|link| {
            link.url.to_lowercase() == target
                || parsed.as_ref().is_some_and(|parsed| {
                    self.keys_equal(KeySource::from(link), KeySource::from(parsed))
                })
        })
    }

    /// Links stored before a forge's key canonicalization widened can name one pull request
    /// twice; the update stands for both.
    pub fn apply_link_update(
        &self,
        thread: &mut OrchestrationV2AppThread,
        updated: ThreadPullRequestLink,
    ) {
        let target = self.normalize_key(KeySource::from(&updated));
        let mut replacement = Some(updated);
        let mut links = Vec::new();
        for link in self.thread_pull_requests_of(thread) {
            if self.normalize_key(KeySource::from(&link)) != target {
                links.push(link);
            } else if let Some(updated) = replacement.take() {
                links.push(updated);
            }
        }
        thread.pull_requests = Some(links);
    }
}

impl PullRequestKeys for ThreadPullRequests<'_> {
    fn normalize(
        &self,
        host: &str,
        repository: &str,
        number: u64,
        url: Option<&str>,
    ) -> PullRequestKey {
        self.normalize_key(KeySource {
            host,
            repository,
            number,
            authority: None,
            url,
        })
    }

    fn key_of_legacy(&self, linked: &ThreadLinkedPullRequest) -> PullRequestKey {
        self.legacy_key(&linked.repository, linked.number, &linked.url, None)
    }
}

/// Chains newest first, flattened to the lines a list shows; a stack's base line carries its size.
pub fn pull_request_list_lines<'l>(
    chains: &[ThreadPullRequestChain<'l>],
) -> Vec<PullRequestListLine<'l>> {
    let mut ordered: Vec<&ThreadPullRequestChain<'l>> = chains.iter().collect();
    ordered.sort_by_key(|chain| {
        std::cmp::Reverse(
            chain
                .layers
                .iter()
                .map(|link| thread_pull_request_updated_at_ms(link))
                .max()
                .unwrap_or(i64::MIN),
        )
    });
    ordered
        .into_iter()
        .flat_map(|chain| {
            let chain_key = chain
                .layers
                .first()
                .map(|bottom| format!("{}/{}#{}", bottom.host, bottom.repository, bottom.number))
                .unwrap_or_default();
            chain
                .layers
                .iter()
                .enumerate()
                .map(move |(index, link)| PullRequestListLine {
                    link,
                    depth: chain.depths[index],
                    chain_key: chain_key.clone(),
                    stack: (index == 0 && chain.layers.len() > 1)
                        .then_some((chain.kind, chain.layers.len())),
                })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadSearchPullRequest {
    pub number: u64,
    pub title: Option<String>,
    /// `owner/repo#123` and the pull request URL, matched only by a whole query.
    pub references: Vec<String>,
}

const SEARCHED_PULL_REQUEST_TITLES: usize = 3;

fn url_host(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .map(|url| crate::text::host(&url))
        .filter(|host| !host.is_empty())
}

/// Pull requests thread search matches by number, title, and reference.
pub fn thread_search_pull_requests(
    pull_requests: Option<&[ThreadPullRequestLink]>,
    linked_pull_request: Option<&ThreadLinkedPullRequest>,
    branch_pull_request: Option<&ThreadLinkedPullRequest>,
) -> Vec<ThreadSearchPullRequest> {
    let entry =
        |repository: &str, number: u64, url: &str, title: Option<String>| ThreadSearchPullRequest {
            number,
            title,
            references: vec![format!("{repository}#{number}"), url.to_owned()],
        };
    let branch: Vec<ThreadSearchPullRequest> = branch_pull_request
        .map(|branch| entry(&branch.repository, branch.number, &branch.url, None))
        .into_iter()
        .collect();
    let Some(links) = pull_requests.filter(|links| !links.is_empty()) else {
        let mut results = branch;
        results.extend(
            linked_pull_request
                .map(|linked| entry(&linked.repository, linked.number, &linked.url, None)),
        );
        return results;
    };
    // Every pull request matches by number and link, but only the newest few by title: a triage
    // thread linked to dozens would match almost any word.
    let mut newest_first = visible_thread_pull_requests(links);
    newest_first.sort_by_key(|link| std::cmp::Reverse(thread_pull_request_updated_at_ms(link)));
    // The synced link carries the title, so the same PR from the branch would only shadow it.
    // Match by identity: only the URL names the host, and another forge can share the path.
    let branch_link = branch_pull_request.and_then(|branch| {
        let branch_host = url_host(&branch.url)?;
        links.iter().find(|link| {
            link.number == branch.number
                && link.repository.to_lowercase() == branch.repository.to_lowercase()
                && url_host(&link.url).as_deref() == Some(branch_host.as_str())
        })
    });
    let mut results = if branch_link.is_some() {
        Vec::new()
    } else {
        branch
    };
    results.extend(newest_first.iter().enumerate().map(|(index, link)| {
        let title = (index < SEARCHED_PULL_REQUEST_TITLES)
            .then(|| {
                link.snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.title.clone())
            })
            .flatten();
        let mut result = entry(&link.repository, link.number, &link.url, title);
        if let (Some(branch), Some(branch_link)) = (branch_pull_request, branch_link) {
            if std::ptr::eq(*link, branch_link) && link.url != branch.url {
                result.references.push(branch.url.clone());
            }
        }
        result
    }));
    results
}

pub fn thread_pull_request_search_terms(
    pull_requests: Option<&[ThreadPullRequestLink]>,
    linked_pull_request: Option<&ThreadLinkedPullRequest>,
    branch_pull_request: Option<&ThreadLinkedPullRequest>,
) -> Vec<String> {
    thread_search_pull_requests(pull_requests, linked_pull_request, branch_pull_request)
        .into_iter()
        .flat_map(|pull_request| {
            std::iter::once(format!("#{}", pull_request.number))
                .chain(pull_request.references)
                .chain(pull_request.title)
        })
        .collect()
}

#[cfg(test)]
mod tests;
