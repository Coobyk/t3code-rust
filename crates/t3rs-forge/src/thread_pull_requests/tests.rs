use serde_json::json;
use t3rs_contracts::ThreadPullRequestLink;

use super::*;
use crate::definitions::built_in_source_control_definitions;

fn api() -> ThreadPullRequests<'static> {
    ThreadPullRequests::new(built_in_source_control_definitions())
}

fn link(
    number: u64,
    state: &str,
    head: &str,
    base: &str,
    linked_at: &str,
) -> ThreadPullRequestLink {
    serde_json::from_value(json!({
        "host": "github.com",
        "repository": "o/r",
        "number": number,
        "url": format!("https://github.com/o/r/pull/{number}"),
        "source": "manual",
        "linkedAt": linked_at,
        "snapshot": {
            "state": state,
            "title": format!("PR {number}"),
            "headBranch": head,
            "baseBranch": base,
            "isDraft": false,
            "updatedAt": linked_at,
            "syncedAt": linked_at,
        },
        "stack": null,
    }))
    .unwrap()
}

fn numbers(links: &[&ThreadPullRequestLink]) -> Vec<u64> {
    links.iter().map(|link| link.number).collect()
}

const T1: &str = "2024-01-01T00:00:00.000Z";
const T2: &str = "2024-01-02T00:00:00.000Z";
const T3: &str = "2024-01-03T00:00:00.000Z";

#[test]
fn normalizes_keys_through_the_registry() {
    let api = api();
    let key = api.normalize_key(KeySource {
        host: " GitHub.com ",
        repository: " O/R ",
        number: 3,
        authority: None,
        url: None,
    });
    assert_eq!(
        (key.host.as_str(), key.repository.as_str(), key.number),
        ("github.com", "o/r", 3)
    );
    // A Forgejo link's port comes from its URL; another pull request's URL contributes nothing.
    let forgejo = KeySource {
        host: "code.example.com",
        repository: "o/r",
        number: 3,
        authority: None,
        url: Some("https://code.example.com:3000/o/r/pulls/3"),
    };
    assert_eq!(api.key_of(forgejo), "code.example.com:3000/o/r#3");
    assert_eq!(
        api.key_of(KeySource {
            url: Some("https://code.example.com:3000/o/r/pulls/4"),
            ..forgejo
        }),
        "code.example.com/o/r#3"
    );
    assert!(api.keys_equal(
        KeySource {
            host: "source.tanstack.com",
            repository: "@o/r.private",
            number: 1,
            authority: None,
            url: None
        },
        KeySource {
            host: "source.tanstack.com",
            repository: "o/r",
            number: 1,
            authority: None,
            url: None
        },
    ));
}

#[test]
fn legacy_keys_fall_back_to_the_url_host() {
    let api = api();
    assert_eq!(
        key_string(&api.legacy_key("O/R", 2, "https://GitHub.com/o/r/pull/2", None)),
        "github.com/o/r#2"
    );
    assert_eq!(
        key_string(&api.legacy_key("o/r", 2, "not a url", None)),
        "unknown/o/r#2"
    );
    assert_eq!(
        key_string(&api.legacy_key("o/r", 2, "not a url", Some(" Host "))),
        "host/o/r#2"
    );
    assert_eq!(
        key_string(&api.legacy_key("o/r", 2, "https://code.example.com:3000/o/r/pulls/2", None)),
        "code.example.com:3000/o/r#2"
    );
}

#[test]
fn derives_chains_from_branches() {
    let links = vec![
        link(3, "open", "c", "b", T3),
        link(1, "open", "a", "main", T1),
        link(2, "open", "b", "a", T2),
        link(9, "open", "z", "main", T1),
    ];
    let chains = api().resolve_chains(&links);
    assert_eq!(chains.len(), 2);
    assert_eq!(
        (numbers(&chains[0].layers), chains[0].depths.clone()),
        (vec![1, 2, 3], vec![0, 1, 2])
    );
    assert_eq!(chains[0].kind, ChainKind::Derived);
    assert_eq!(numbers(&chains[1].layers), vec![9]);
}

#[test]
fn siblings_share_a_depth_and_ambiguous_heads_name_no_parent() {
    let links = vec![
        link(1, "open", "a", "main", T1),
        link(2, "open", "b", "a", T1),
        link(3, "open", "c", "a", T1),
    ];
    let chains = api().resolve_chains(&links);
    assert_eq!(
        (numbers(&chains[0].layers), chains[0].depths.clone()),
        (vec![1, 2, 3], vec![0, 1, 1])
    );

    let ambiguous = vec![
        link(1, "open", "a", "main", T1),
        link(2, "open", "a", "main", T1),
        link(3, "open", "c", "a", T1),
    ];
    assert_eq!(api().resolve_chains(&ambiguous).len(), 3);
}

#[test]
fn a_pull_request_landed_before_its_parent_was_linked_is_not_a_layer() {
    let mut landed = link(2, "merged", "b", "a", T1);
    landed.snapshot.as_mut().unwrap().merged_at = Some(Some(T1.into()));
    let links = vec![link(1, "open", "a", "main", T2), landed];
    assert_eq!(api().resolve_chains(&links).len(), 2);
}

#[test]
fn cycles_and_duplicate_identities_terminate() {
    let cycle = vec![link(1, "open", "a", "b", T1), link(2, "open", "b", "a", T1)];
    let chains = api().resolve_chains(&cycle);
    assert_eq!(
        chains.iter().map(|chain| chain.layers.len()).sum::<usize>(),
        2
    );
    let duplicate = vec![
        link(1, "open", "a", "main", T1),
        link(1, "open", "x", "main", T1),
        link(2, "open", "b", "a", T1),
    ];
    assert_eq!(
        api()
            .resolve_chains(&duplicate)
            .iter()
            .map(|chain| chain.layers.len())
            .sum::<usize>(),
        2
    );
}

#[test]
fn native_stacks_order_by_the_best_covering_snapshot() {
    let stack = |layers: &[u64]| {
        json!({
            "kind": "native", "id": "s1", "number": 1, "url": "https://github.com/o/r/stacks/1", "base": "main",
            "layers": layers.iter().map(|n| json!({"number": n, "headBranch": format!("b{n}"), "state": "open"})).collect::<Vec<_>>(),
        })
    };
    let with_stack = |number: u64, layers: &[u64]| {
        let mut value =
            serde_json::to_value(link(number, "open", &format!("b{number}"), "main", T1)).unwrap();
        value["stack"] = stack(layers);
        serde_json::from_value::<ThreadPullRequestLink>(value).unwrap()
    };
    let links = vec![
        with_stack(3, &[1, 2]),
        with_stack(1, &[1, 2, 3]),
        with_stack(2, &[1, 2]),
        link(7, "open", "q", "main", T1),
    ];
    let chains = api().resolve_chains(&links);
    assert_eq!(chains[0].kind, ChainKind::Native);
    assert_eq!(numbers(&chains[0].layers), vec![1, 2, 3]);
    assert_eq!(numbers(&chains[1].layers), vec![7]);
    assert_eq!(
        api().resolve_badge(&links),
        Some(ThreadPullRequestBadge::PullRequest {
            others: 3,
            state: BadgeState::Open
        })
    );
}

#[test]
fn current_pull_request_prefers_open_then_stack_top() {
    let api = api();
    assert_eq!(api.resolve_current(&[]), None);
    let one_open = vec![
        link(1, "merged", "a", "main", T1),
        link(2, "open", "b", "main", T2),
    ];
    assert_eq!(api.resolve_current_link(&one_open).unwrap().number, 2);

    let stack = vec![
        link(1, "open", "a", "main", T1),
        link(2, "open", "b", "a", T2),
        link(3, "merged", "c", "b", T3),
    ];
    match api.resolve_current(&stack).unwrap() {
        ThreadCurrentPullRequest::Stack { open, top } => {
            assert_eq!(numbers(&open), vec![2, 1]);
            assert_eq!(top.number, 2);
        }
        other => panic!("expected a stack, got {other:?}"),
    }

    // Separate open chains: the most recently linked chain leads.
    let separate = vec![
        link(1, "open", "a", "main", T1),
        link(2, "open", "b", "main", T3),
    ];
    assert_eq!(api.resolve_current_link(&separate).unwrap().number, 2);

    // Nothing open: the top of a single chain, else the most recently updated.
    let landed_stack = vec![
        link(1, "merged", "a", "main", T1),
        link(2, "closed", "b", "a", T1),
    ];
    assert_eq!(api.resolve_current_link(&landed_stack).unwrap().number, 2);
    let landed = vec![
        link(1, "merged", "a", "main", T3),
        link(2, "closed", "b", "main", T1),
    ];
    assert_eq!(api.resolve_current_link(&landed).unwrap().number, 1);
}

#[test]
fn badges_summarize_state_and_hide_tombstones() {
    let api = api();
    assert_eq!(api.resolve_badge(&[]), None);
    let mut draft = link(1, "open", "a", "main", T1);
    draft.snapshot.as_mut().unwrap().is_draft = true;
    assert_eq!(
        api.resolve_badge(std::slice::from_ref(&draft)),
        Some(ThreadPullRequestBadge::PullRequest {
            others: 0,
            state: BadgeState::Draft
        })
    );
    let stack = vec![
        link(1, "merged", "a", "main", T1),
        link(2, "merged", "b", "a", T1),
    ];
    assert_eq!(
        api.resolve_badge(&stack),
        Some(ThreadPullRequestBadge::Stack {
            layers: 2,
            state: BadgeState::Merged
        })
    );
    let mixed = vec![
        link(1, "merged", "a", "main", T1),
        link(2, "closed", "b", "main", T1),
    ];
    assert_eq!(
        api.resolve_badge(&mixed),
        Some(ThreadPullRequestBadge::PullRequest {
            others: 1,
            state: BadgeState::Closed
        })
    );
    // A link with no status counts as open.
    assert_eq!(
        api.resolve_badge_with(&mixed, |_| None),
        Some(ThreadPullRequestBadge::PullRequest {
            others: 1,
            state: BadgeState::Open
        })
    );
    let mut dismissed = link(3, "open", "c", "main", T1);
    dismissed.source = ThreadPullRequestLinkSource::StackDismissed;
    assert_eq!(api.resolve_badge(std::slice::from_ref(&dismissed)), None);
    assert!(api.is_dismissed(
        std::slice::from_ref(&dismissed),
        "https://github.com/O/R/pull/3/files"
    ));
    assert!(!api.is_dismissed(
        std::slice::from_ref(&dismissed),
        "https://github.com/o/r/pull/4"
    ));
    assert!(!api.is_dismissed(&mixed, "https://github.com/o/r/pull/1"));
}

#[test]
fn list_lines_put_the_newest_chain_first() {
    let links = vec![
        link(1, "open", "a", "main", T1),
        link(2, "open", "b", "a", T1),
        link(9, "open", "z", "main", T3),
    ];
    let chains = api().resolve_chains(&links);
    let lines = pull_request_list_lines(&chains);
    assert_eq!(
        lines
            .iter()
            .map(|line| (line.link.number, line.depth))
            .collect::<Vec<_>>(),
        [(9, 0), (1, 0), (2, 1)]
    );
    assert_eq!(lines[0].stack, None);
    assert_eq!(lines[1].stack, Some((ChainKind::Derived, 2)));
    assert_eq!(lines[2].chain_key, "github.com/o/r#1");
}

#[test]
fn search_terms_title_only_the_newest_links() {
    let links = vec![
        link(1, "open", "a", "main", T1),
        link(2, "open", "b", "main", T2),
        link(3, "open", "c", "main", T3),
        link(4, "open", "d", "main", "2024-01-04T00:00:00.000Z"),
    ];
    let found = thread_search_pull_requests(Some(&links), None, None);
    assert_eq!(
        found.iter().map(|pr| pr.number).collect::<Vec<_>>(),
        [4, 3, 2, 1]
    );
    assert_eq!(found[2].title.as_deref(), Some("PR 2"));
    assert_eq!(found[3].title, None);

    let branch: ThreadLinkedPullRequest = serde_json::from_value(json!({
        "projectId": "p", "repository": "O/R", "number": 1, "url": "https://github.com/o/r/pull/1/files"
    }))
    .unwrap();
    let with_branch = thread_search_pull_requests(Some(&links), None, Some(&branch));
    assert_eq!(with_branch.len(), 4);
    assert_eq!(
        with_branch[3].references,
        [
            "o/r#1",
            "https://github.com/o/r/pull/1",
            "https://github.com/o/r/pull/1/files"
        ]
    );
    let terms = thread_pull_request_search_terms(None, Some(&branch), None);
    assert_eq!(
        terms,
        ["#1", "O/R#1", "https://github.com/o/r/pull/1/files"]
    );
}
