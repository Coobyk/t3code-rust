use t3rs_contracts::{RepositoryIdentity, RepositoryIdentityLocator, RepositoryOrigin};
use url::Url;

use super::*;
use crate::definition::*;
use crate::registry::{RegistryOptions, SourceControlDefinitionRegistry};

fn registry() -> &'static SourceControlDefinitionRegistry {
    built_in_source_control_definitions()
}

fn claimed(url: &str) -> Option<(String, ChangeRequestLink)> {
    registry().parse_change_request_url(url).map(|parsed| {
        (
            parsed.definition.kind().as_str().to_owned(),
            parsed.link.link,
        )
    })
}

fn link(host: &str, repository: &str, number: u64, authority: Option<&str>) -> ChangeRequestLink {
    ChangeRequestLink {
        host: host.to_owned(),
        repository: repository.to_owned(),
        number,
        authority: authority.map(str::to_owned),
    }
}

#[test]
fn rejects_duplicate_kinds() {
    let error = SourceControlDefinitionRegistry::new(
        vec![Arc::new(github::GitHub), Arc::new(github::GitHub)],
        RegistryOptions::default(),
    )
    .err()
    .unwrap();
    assert_eq!(error.kind, "github");
}

#[test]
fn keeps_display_order_and_falls_back_to_unknown() {
    let kinds: Vec<String> = registry()
        .definitions()
        .iter()
        .map(|definition| definition.kind().as_str().to_owned())
        .collect();
    assert_eq!(
        kinds,
        [
            "github",
            "cursor-origin",
            "gitlab",
            "gitcafe",
            "tanstack-source",
            "forgejo",
            "bitbucket",
            "azure-devops"
        ]
    );
    assert_eq!(registry().get(None).kind().as_str(), "github");
    assert_eq!(registry().get(Some("nope")).kind().as_str(), "unknown");
    assert!(registry().find("nope").is_none());
}

#[test]
fn claims_change_request_urls_in_order() {
    assert_eq!(
        claimed("https://github.com/Owner/Repo/pull/12/files?x=1"),
        Some(("github".into(), link("github.com", "owner/repo", 12, None)))
    );
    assert_eq!(
        claimed("https://ghe.example.com/owner/repo/pull/3"),
        Some((
            "github".into(),
            link("ghe.example.com", "owner/repo", 3, None)
        ))
    );
    assert_eq!(
        claimed("https://git.cafe/owner/repo/pull/4"),
        Some(("gitcafe".into(), link("git.cafe", "owner/repo", 4, None)))
    );
    assert_eq!(
        claimed("https://staging.git.cafe/owner/repo/pulls/4"),
        Some((
            "gitcafe".into(),
            link("staging.git.cafe", "owner/repo", 4, None)
        ))
    );
    assert_eq!(
        claimed("https://gitlab.com/group/sub/project/-/merge_requests/7/diffs"),
        Some((
            "gitlab".into(),
            link("gitlab.com", "group/sub/project", 7, None)
        ))
    );
    assert_eq!(
        claimed("https://code.example.com:3000/owner/repo/pulls/9"),
        Some((
            "forgejo".into(),
            link(
                "code.example.com",
                "owner/repo",
                9,
                Some("code.example.com:3000")
            )
        ))
    );
    assert_eq!(
        claimed("https://bitbucket.org/ws/repo/pull-requests/5"),
        Some((
            "bitbucket".into(),
            link("bitbucket.org", "ws/repo", 5, None)
        ))
    );
    assert_eq!(
        claimed("https://dev.azure.com/org/project/_git/repo/pullrequest/8"),
        Some((
            "azure-devops".into(),
            link("dev.azure.com", "org/project/_git/repo", 8, None)
        ))
    );
    assert_eq!(
        claimed("https://cursor.com/codebase/Owner/Repo/pull/2"),
        Some((
            "cursor-origin".into(),
            link("origin.cursor.com", "owner/repo", 2, None)
        ))
    );
    assert_eq!(
        claimed("https://source.tanstack.com/@TanStack/router.private/pull/6"),
        Some((
            "tanstack-source".into(),
            link("source.tanstack.com", "tanstack/router", 6, None)
        ))
    );
    assert_eq!(claimed("ftp://github.com/owner/repo/pull/1"), None);
    assert_eq!(claimed("https://github.com/owner/repo/pull/0"), None);
    assert_eq!(
        claimed("https://example.com/owner/repo/pull-requests/1"),
        None
    );
}

#[test]
fn compares_change_requests_and_labels_hosts() {
    assert!(registry().is_same_change_request(
        "https://github.com/Owner/Repo/pull/1",
        "https://github.com/owner/repo/pull/1/files"
    ));
    assert!(!registry().is_same_change_request(
        "https://code.example.com:3000/o/r/pulls/1",
        "https://code.example.com:4000/o/r/pulls/1"
    ));
    assert_eq!(
        registry().host_label_for_change_request_url("https://gitlab.com/a/b/-/merge_requests/1"),
        "GitLab"
    );
    assert_eq!(
        registry().host_label_for_change_request_url("https://example.com/"),
        "the host"
    );
}

#[test]
fn recognizes_remotes_in_recognition_order() {
    let kind = |remote: &str| {
        let info = registry().recognize_remote(remote).unwrap();
        (info.kind.as_str().to_owned(), info.name, info.base_url)
    };
    assert_eq!(
        kind("git@github.com:o/r.git"),
        (
            "github".into(),
            "GitHub".into(),
            "https://github.com".into()
        )
    );
    assert_eq!(
        kind("https://github.acme.com/o/r"),
        (
            "github".into(),
            "GitHub Self-Hosted".into(),
            "https://github.acme.com".into()
        )
    );
    assert_eq!(kind("git@acme.ghe.com:o/r.git").0, "github");
    assert_eq!(
        kind("git@altssh.gitlab.com:g/p.git"),
        (
            "gitlab".into(),
            "GitLab".into(),
            "https://gitlab.com".into()
        )
    );
    assert_eq!(kind("git@gitlab.acme.com:g/p.git").1, "GitLab Self-Hosted");
    assert_eq!(
        kind("git@ssh.bitbucket.org:w/r.git"),
        (
            "bitbucket".into(),
            "Bitbucket".into(),
            "https://bitbucket.org".into()
        )
    );
    assert_eq!(kind("git@ssh.dev.azure.com:v3/o/p/r").0, "azure-devops");
    assert_eq!(
        kind("https://org.visualstudio.com/p/_git/r").0,
        "azure-devops"
    );
    assert_eq!(kind("https://codeberg.org/o/r.git").0, "forgejo");
    assert_eq!(
        kind("http://gitea.local:3000/o/r.git").2,
        "http://gitea.local:3000"
    );
    // One hostname can carry several hosts' labels; Forgejo is asked before GitHub.
    assert_eq!(kind("https://forgejo.github.example/o/r").0, "forgejo");
    assert_eq!(kind("git@git.cafe:o/r.git").0, "gitcafe");
    assert_eq!(
        kind("https://origin.cursor.com/o/r").2,
        "https://cursor.com/codebase"
    );
    assert_eq!(
        kind("https://source.tanstack.com/@o/r").0,
        "tanstack-source"
    );
    assert_eq!(kind("git@example.com:o/r.git").0, "unknown");
    assert!(registry().recognize_remote("/local/path").is_none());
}

#[test]
fn normalizes_repository_keys() {
    let r = registry();
    assert_eq!(
        r.repository_key_from_remote("git@github.com:Owner/Repo.git"),
        "github.com/owner/repo"
    );
    assert_eq!(
        r.repository_key_from_remote("git@altssh.gitlab.com:g/p.git"),
        "gitlab.com/g/p"
    );
    assert_eq!(
        r.repository_key_from_remote("git@altssh.bitbucket.org:w/r.git"),
        "bitbucket.org/w/r"
    );
    assert_eq!(
        r.repository_key_from_remote("git@ssh.dev.azure.com:v3/org/proj/repo"),
        "dev.azure.com/org/proj/_git/repo"
    );
    assert_eq!(
        r.repository_key_from_remote("https://source.tanstack.com/@TanStack/router.git"),
        "source.tanstack.com/tanstack/router"
    );
    assert_eq!(
        r.canonical_repository_key("org.visualstudio.com/defaultcollection/proj/_git/repo"),
        "dev.azure.com/org/proj/_git/repo"
    );
    assert_eq!(
        r.canonical_repository_key("dev.azure.com/org/_git/repo"),
        "dev.azure.com/org/repo/_git/repo"
    );
    assert_eq!(
        r.canonical_repository_key("altssh.gitlab.com/g/p"),
        "gitlab.com/g/p"
    );
    assert_eq!(
        r.canonical_repository_key("example.com/A%20b/C"),
        "example.com/a%20b/c"
    );
    assert_eq!(
        r.find_by_repository_key("ssh.bitbucket.org/w/r")
            .unwrap()
            .kind()
            .as_str(),
        "bitbucket"
    );
    assert!(r.find_by_repository_key("github.com/o/r").is_none());
}

#[test]
fn finds_public_hosts_and_domains() {
    let r = registry();
    assert_eq!(
        r.find_by_public_host("GitHub.com").unwrap().kind().as_str(),
        "github"
    );
    assert!(r.find_by_public_host("gist.github.com").is_none());
    assert_eq!(
        r.find_by_public_domain("gist.github.com")
            .unwrap()
            .kind()
            .as_str(),
        "github"
    );
    assert!(r.find_by_public_domain("notgithub.com").is_none());
}

#[test]
fn parses_issue_and_commit_urls() {
    let r = registry();
    let issue = r
        .parse_issue_url("https://github.com/Owner/Repo/issues/5", None)
        .unwrap();
    assert_eq!(
        (
            issue.definition.kind().as_str(),
            issue.link.scope.as_str(),
            issue.link.key.as_str()
        ),
        ("github", "owner/repo", "5")
    );
    // A generic `/issues/` path is believed only when a known project vouches for the host.
    assert!(r
        .parse_issue_url("https://code.example.com/o/r/issues/5", None)
        .is_none());
    assert!(r
        .parse_issue_url("https://code.example.com/o/r/issues/5", Some("github"))
        .is_some());
    let work_item = r
        .parse_issue_url("https://gitlab.com/g/s/p/-/work_items/3", None)
        .unwrap();
    assert_eq!(work_item.link.scope, "g/s/p");
    assert!(r
        .parse_issue_url("https://gitlab.com/groups/g/-/work_items/3", None)
        .is_none());
    let azure = r
        .parse_issue_url(
            "https://dev.azure.com/Org/My%20Project/_workitems/edit/7",
            None,
        )
        .unwrap();
    assert_eq!(
        (azure.link.scope.as_str(), azure.link.scope_alias.as_deref()),
        ("org/my project", None)
    );
    let legacy = r
        .parse_issue_url("https://org.visualstudio.com/Proj/_workitems/edit/7", None)
        .unwrap();
    assert_eq!(
        (
            legacy.link.scope.as_str(),
            legacy.link.scope_alias.as_deref()
        ),
        ("proj", Some("defaultcollection/proj"))
    );

    let sha = "a".repeat(40);
    let commit = r
        .parse_commit_url(
            &format!("https://github.com/o/r/pull/3/commits/{sha}"),
            None,
        )
        .unwrap();
    assert_eq!(
        (commit.definition.kind().as_str(), commit.link.sha.as_str()),
        ("github", sha.as_str())
    );
    let commit = r
        .parse_commit_url(
            &format!("https://gitlab.example.com/g/p/-/commit/{sha}"),
            None,
        )
        .unwrap();
    assert_eq!(commit.definition.kind().as_str(), "gitlab");
    assert!(r
        .parse_commit_url("https://github.com/o/r/commit/abc1234", None)
        .is_none());
}

#[test]
fn builds_change_request_and_commit_urls() {
    let input = |host: &str, repository: &str| ChangeRequestUrlInput {
        host: host.to_owned(),
        repository: repository.to_owned(),
        number: 4,
        ..Default::default()
    };
    let url = |kind: &str, input: &ChangeRequestUrlInput| {
        registry().get(Some(kind)).change_request_url(input)
    };
    assert_eq!(
        url("github", &input("github.com", "o/r")).as_deref(),
        Some("https://github.com/o/r/pull/4")
    );
    assert_eq!(url("github", &input("github.com", "o/r/../x")), None);
    assert_eq!(
        url("gitlab", &input("altssh.gitlab.com", "g/s/p")).as_deref(),
        Some("https://gitlab.com/g/s/p/-/merge_requests/4")
    );
    assert_eq!(
        url(
            "azure-devops",
            &input("ssh.dev.azure.com", "v3/org/proj/repo")
        )
        .as_deref(),
        Some("https://dev.azure.com/org/proj/_git/repo/pullrequest/4")
    );
    assert_eq!(
        url(
            "forgejo",
            &ChangeRequestUrlInput {
                remote_url: Some("http://code.example.com:3000/o/r.git".into()),
                ..input("code.example.com", "o/r")
            }
        )
        .as_deref(),
        Some("http://code.example.com:3000/o/r/pulls/4")
    );
    assert_eq!(
        url(
            "forgejo",
            &ChangeRequestUrlInput {
                web_url: Some("https://example.com/git/o/r/".into()),
                ..input("example.com", "o/r")
            }
        )
        .as_deref(),
        Some("https://example.com/git/o/r/pulls/4")
    );
    assert_eq!(
        url("cursor-origin", &input("origin.cursor.com", "o/r")).as_deref(),
        Some("https://cursor.com/codebase/o/r/pull/4")
    );
    assert_eq!(
        url(
            "tanstack-source",
            &input("source.tanstack.com", "%40o/r.private")
        )
        .as_deref(),
        Some("https://source.tanstack.com/@o/r/pull/4")
    );
    assert_eq!(url("unknown", &input("example.com", "o/r")), None);
}

#[test]
fn reduces_page_urls_to_repositories() {
    let r = registry();
    assert_eq!(
        r.repository_url_from_page("https://github.com/o/r/tree/main/src?x=1#f")
            .as_deref(),
        Some("https://github.com/o/r")
    );
    assert_eq!(
        r.repository_url_from_page("https://gitlab.com/g/s/p/-/tree/main")
            .as_deref(),
        Some("https://gitlab.com/g/s/p")
    );
    assert_eq!(
        r.repository_url_from_page("https://codeberg.org/o/r/src/branch/main/x")
            .as_deref(),
        Some("https://codeberg.org/o/r")
    );
    assert_eq!(r.repository_url_from_page("https://github.com/o/r"), None);
    assert_eq!(
        r.repository_url_from_page("https://example.com/o/r.git"),
        None
    );
    // On an unrecognized host Forgejo's route may be a GitLab group path, so nothing is rewritten.
    assert_eq!(
        r.repository_url_from_page("https://example.com/o/r/src/branch/main"),
        None
    );
    assert_eq!(
        r.repository_url_from_page("https://example.com/g/p/-/tree/main")
            .as_deref(),
        Some("https://example.com/g/p")
    );
}

#[test]
fn reads_checkout_and_close_commands() {
    let r = registry();
    assert_eq!(
        r.get(Some("github"))
            .checkout_command_argument("gh pr checkout  12 ")
            .as_deref(),
        Some("12")
    );
    assert_eq!(
        r.get(Some("azure-devops"))
            .checkout_command_argument("az repos pr checkout --id 9")
            .as_deref(),
        Some("9")
    );
    assert_eq!(
        r.get(Some("azure-devops"))
            .checkout_command_argument("az repos pr checkout --id=9")
            .as_deref(),
        Some("9")
    );
    assert_eq!(
        r.get(Some("forgejo"))
            .checkout_command_argument("tea pulls co 3")
            .as_deref(),
        Some("3")
    );
    assert!(r
        .get(Some("github"))
        .change_request_close_command()
        .unwrap()
        .is_match("cd x && gh pr merge --squash"));
    assert!(!r
        .get(Some("github"))
        .change_request_close_command()
        .unwrap()
        .is_match("gh pr merged"));
    assert!(r
        .get(Some("azure-devops"))
        .change_request_close_command()
        .unwrap()
        .is_match("az repos pr update --id 3 --status completed"));
    assert!(r
        .get(Some("gitlab"))
        .change_request_create_command()
        .unwrap()
        .is_match("glab mr new"));
    let checkout = ChangeRequestCheckoutInput {
        number: 3,
        head_branch: "feat/x".into(),
        head_repository_name_with_owner: Some("w/r".into()),
        repository_url: Some("https://code.example.com/o/it's".into()),
    };
    assert_eq!(
        r.get(Some("bitbucket"))
            .checkout_command(&checkout)
            .as_deref(),
        Some("git clone --single-branch --branch feat/x https://bitbucket.org/w/r.git t3code-pr-3")
    );
    assert_eq!(
        r.get(Some("forgejo")).checkout_command(&checkout).as_deref(),
        Some("git fetch 'https://code.example.com/o/it'\\''s' refs/pull/3/head && git checkout -B pulls/3 FETCH_HEAD")
    );
}

#[test]
fn reads_github_media() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let media = registry()
        .media_url(&format!("https://github.com/o/r/blob/{sha}/docs/a%20b.png"))
        .unwrap();
    assert_eq!(media.definition.kind().as_str(), "github");
    assert_eq!(
        media.media.fetch_url,
        format!("https://raw.githubusercontent.com/o/r/{sha}/docs/a%20b.png")
    );
    assert_eq!(media.media.file_name, "a b.png");
    assert!(media.media.immutable);
    let moving = registry()
        .media_url("https://github.com/o/r/raw/main/a.png")
        .unwrap();
    assert!(!moving.media.immutable);
    let attachment = registry()
        .media_url("https://www.github.com/user-attachments/assets/ab-12")
        .unwrap();
    assert_eq!(attachment.media.kind, Some(MediaKind::Unknown));
    assert!(registry()
        .media_url("http://github.com/o/r/raw/main/a.png")
        .is_none());
    assert_eq!(
        github::lfs_media_url("https://raw.githubusercontent.com/o/r/main/a.bin?x=1").as_deref(),
        Some("https://media.githubusercontent.com/media/o/r/main/a.bin?x=1")
    );
    assert_eq!(
        github::raw_file_url("https://github.com/o/r", sha, "a b/c#.png").unwrap(),
        format!("https://github.com/o/r/raw/{sha}/a%20b/c%23.png")
    );
    assert_eq!(
        github::raw_file_url("https://github.com/o/r", "main", "a.png"),
        None
    );
    let asset = registry()
        .media_url("https://source.tanstack.com/@o/r/assets/img/a.png?v=12&x=1")
        .unwrap();
    assert_eq!(
        asset.media.fetch_url,
        "https://source.tanstack.com/o/r/assets/img/a.png?v=12"
    );
}

#[test]
fn azure_issue_scope_and_selector() {
    let azure = registry().get(Some("azure-devops"));
    let identity = |key: &str, display: &str| ProjectIdentity {
        canonical_key: Some(key.to_owned()),
        display_name: Some(display.to_owned()),
        ..Default::default()
    };
    let services = identity(
        "dev.azure.com/org/my%20proj/_git/repo",
        "org/my%20proj/_git/repo",
    );
    assert_eq!(
        azure.issue_scope(&services),
        Some(Some("org/my proj".into()))
    );
    assert_eq!(
        azure.repository_selector(&services).as_deref(),
        Some("repo")
    );
    assert_eq!(
        azure.issue_scope(&identity("dev.azure.com/org/_git/repo", "org/_git/repo")),
        Some(Some("org/repo".into()))
    );
    assert_eq!(
        azure.issue_scope(&identity(
            "org.visualstudio.com/proj/_git/repo",
            "proj/_git/repo"
        )),
        Some(Some("proj".into()))
    );
    assert_eq!(
        azure.issue_scope(&identity("org.visualstudio.com/_git/repo", "_git/repo")),
        Some(Some("repo".into()))
    );
    assert_eq!(
        azure.issue_scope(&identity("tfs.example.com/c/_git/repo", "c/_git/repo")),
        Some(None)
    );
    assert!(azure.is_change_request_in_repository(
        &identity("org.visualstudio.com/proj/_git/repo", "proj/_git/repo"),
        LinkTarget {
            host: "dev.azure.com",
            repository: "org/proj/_git/repo",
            authority: None
        },
    ));
}

#[test]
fn issue_bindings_include_a_same_host_fork() {
    let repository = RepositoryIdentity {
        canonical_key: "github.com/upstream/repo".into(),
        locator: RepositoryIdentityLocator {
            source: Default::default(),
            remote_name: "upstream".into(),
            remote_url: "git@github.com:upstream/repo.git".into(),
        },
        root_path: None,
        display_name: Some("upstream/repo".into()),
        provider: Some(provider_kind("github")),
        owner: Some("upstream".into()),
        name: Some("repo".into()),
        web_url: None,
        origin: Some(RepositoryOrigin {
            canonical_key: "github.com/me/repo".into(),
            display_name: Some("me/repo".into()),
            remote_url: Some("git@github.com:me/repo.git".into()),
        }),
    };
    let bindings = registry().issue_bindings(Some(&repository));
    assert_eq!(
        bindings
            .iter()
            .map(|binding| (binding.host.as_str(), binding.scope.as_str()))
            .collect::<Vec<_>>(),
        [("github.com", "upstream/repo"), ("github.com", "me/repo")]
    );
    let mut elsewhere = repository.clone();
    elsewhere.origin.as_mut().unwrap().canonical_key = "gitlab.com/me/repo".into();
    assert_eq!(registry().issue_bindings(Some(&elsewhere)).len(), 1);
    let mut unknown = repository;
    unknown.provider = None;
    assert!(registry().issue_bindings(Some(&unknown)).is_empty());
    assert!(registry().issue_bindings(None).is_empty());
}

#[test]
fn forgejo_reads_only_its_mount() {
    let forgejo = registry().get(Some("forgejo"));
    let identity = ProjectIdentity {
        canonical_key: Some("example.com/git/o/r".into()),
        display_name: Some("git/o/r".into()),
        web_url: Some("https://example.com:8443/git/o/r".into()),
        ..Default::default()
    };
    let target = |repository: &'static str| LinkTarget {
        host: "example.com",
        repository,
        authority: Some("example.com:8443"),
    };
    assert!(forgejo.is_change_request_in_repository(&identity, target("git/o/r")));
    assert!(forgejo.can_read_change_request_on_host(&identity, target("git/other/r")));
    assert!(!forgejo.can_read_change_request_on_host(&identity, target("elsewhere/o/r")));
    assert_eq!(
        forgejo.change_request_host(Some(&identity)).as_deref(),
        Some("example.com:8443")
    );
    let _ = Url::parse("https://example.com").unwrap();
}
