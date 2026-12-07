//! Turn diffs between checkpoints: file summaries, authored-path detection
//! and bounded patches that leave out what a pull or rebase brought in.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use crate::checkpoint::{
    CheckpointRange, DiffCheckpointsInput, DiffFormat, CHECKPOINT_DIFF_MAX_OUTPUT_BYTES,
};
use crate::error::GitResult;
use crate::git::{Git, GitOptions};
use crate::process::OutputMode;

pub const CHECKPOINT_DIFF_TRUNCATED_MARKER: &str = "\n\n[truncated]";
const MAX_PATHSPEC_CHARS: usize = 24_000;
const HEAD_MOVES_SCAN_LIMIT: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnDiffFileSummary {
    pub path: String,
    pub previous_path: Option<String>,
    pub additions: u64,
    pub deletions: u64,
}

/// Parses `git diff --numstat -z`. Binary files count zero lines; a rename is an
/// empty path followed by the old and new names.
pub fn parse_turn_diff_files_from_numstat(numstat: &str) -> Vec<TurnDiffFileSummary> {
    let records: Vec<&str> = numstat.split('\0').collect();
    let mut files = Vec::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        index += 1;
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let count = |field: &str| match field {
            "-" => Some(0),
            digits if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                digits.parse::<u64>().ok()
            }
            _ => None,
        };
        let (Some(additions), Some(deletions)) = (count(added), count(deleted)) else {
            continue;
        };
        let (path, previous_path) = if path.is_empty() {
            let previous = records.get(index).map(|p| p.to_string());
            let renamed = records.get(index + 1).copied().unwrap_or("");
            index += 2;
            (renamed, previous)
        } else {
            (path, None)
        };
        if path.is_empty() {
            continue;
        }
        files.push(TurnDiffFileSummary {
            path: path.to_string(),
            previous_path,
            additions,
            deletions,
        });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

/// True when a changed file came from Git history the turn did not author.
pub fn is_git_import(file: &TurnDiffFileSummary, authored_paths: Option<&HashSet<String>>) -> bool {
    authored_paths.is_some_and(|authored| {
        !authored.contains(&file.path)
            && file
                .previous_path
                .as_ref()
                .is_none_or(|p| !authored.contains(p))
    })
}

/// Splits paths into batches whose pathspecs fit one command line.
pub fn batch_file_paths(files: &[TurnDiffFileSummary]) -> Vec<Vec<String>> {
    let mut batches: Vec<Vec<String>> = Vec::new();
    let mut batch: Vec<String> = Vec::new();
    let mut chars = 0;
    for file in files {
        // A rename's patch needs both sides selected.
        let paths: Vec<&String> = file.previous_path.iter().chain([&file.path]).collect();
        let size: usize = paths.iter().map(|p| p.len() + 16).sum();
        if !batch.is_empty() && chars + size > MAX_PATHSPEC_CHARS {
            batches.push(std::mem::take(&mut batch));
            chars = 0;
        }
        batch.extend(paths.into_iter().cloned());
        chars += size;
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

/// Cuts `diff` to `max_bytes` including the truncation marker, on a character boundary.
pub fn truncate_diff(diff: &str, max_bytes: usize) -> String {
    let mut end = max_bytes
        .saturating_sub(CHECKPOINT_DIFF_TRUNCATED_MARKER.len())
        .min(diff.len());
    while !diff.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{CHECKPOINT_DIFF_TRUNCATED_MARKER}", &diff[..end])
}

struct ReflogEntry {
    commit: String,
    fetched: bool,
    subject: String,
}

fn parse_reflog_entry(line: &str) -> ReflogEntry {
    let mut fields = line.splitn(3, ' ');
    let commit = fields.next().unwrap_or("").to_string();
    let selector = fields.next().unwrap_or("");
    ReflogEntry {
        commit,
        fetched: selector.starts_with("refs/remotes/"),
        subject: fields.next().unwrap_or("").to_string(),
    }
}

// Reflog subjects that only point a ref at an existing commit. Anything else counts as
// creating one, so an unknown subject keeps its commit attributed.
fn is_local_creation(entry: &ReflogEntry) -> bool {
    static REF_MOVE: OnceLock<Regex> = OnceLock::new();
    let pattern = REF_MOVE.get_or_init(|| {
        Regex::new(r"(?i)^(?:$|(?:checkout|reset|branch|clone|fetch)\b|[^:]*\((?:start|finish|abort|reset)\): |(?:merge|pull|rebase|cherry-pick)\b[^()]*: fast-forward$)")
            .expect("valid pattern")
    });
    !entry.fetched && !pattern.is_match(&entry.subject)
}

fn supports_remerge_diff(version_output: &str) -> bool {
    let Some(rest) = version_output.strip_prefix("git version ") else {
        return false;
    };
    let mut parts = rest.split('.').map(|p| p.trim().parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => major > 2 || (major == 2 && minor >= 36),
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct Comparison {
    pub cwd: String,
    pub from_checkpoint_ref: String,
    pub to_checkpoint_ref: String,
    pub ignore_whitespace: bool,
    pub exclude_paths: Vec<String>,
    pub range: Option<CheckpointRange>,
}

impl Comparison {
    fn diff_input(&self) -> DiffCheckpointsInput {
        DiffCheckpointsInput {
            cwd: self.cwd.clone(),
            from_checkpoint_ref: self.from_checkpoint_ref.clone(),
            to_checkpoint_ref: self.to_checkpoint_ref.clone(),
            ignore_whitespace: self.ignore_whitespace,
            exclude_paths: self.exclude_paths.clone(),
            range: self.range.as_ref().map(|r| (r.from.clone(), r.to.clone())),
            ..Default::default()
        }
    }
}

const OP: &str = "GitVcsDriver.checkpoints.listAuthoredPaths";

impl Git {
    async fn authored_lines(
        &self,
        cwd: &str,
        args: &[&str],
        stdin: Option<String>,
        timeout_ms: Option<u64>,
    ) -> GitResult<Vec<String>> {
        // log.showSignature prints verification text into the output.
        let mut full = vec!["-c", "log.showSignature=false"];
        full.extend_from_slice(args);
        let mut options = GitOptions {
            output_mode: OutputMode::Error,
            ..GitOptions::default().max_output(CHECKPOINT_DIFF_MAX_OUTPUT_BYTES)
        };
        options.stdin = stdin.map(String::into_bytes);
        options.timeout_ms = timeout_ms;
        let result = self.run(OP, cwd, &full, options).await?;
        Ok(result
            .stdout
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect())
    }

    async fn authored_paths(
        &self,
        cwd: &str,
        args: &[&str],
        stdin: Option<String>,
    ) -> GitResult<Vec<String>> {
        let mut full = vec!["-c", "diff.relative=false", "-c", "log.showSignature=false"];
        full.extend_from_slice(args);
        full.extend(["--name-only", "-z", "--no-renames", "--no-ext-diff"]);
        let mut options = GitOptions {
            output_mode: OutputMode::Error,
            ..GitOptions::default().max_output(CHECKPOINT_DIFF_MAX_OUTPUT_BYTES)
        };
        options.stdin = stdin.map(String::into_bytes);
        let result = self.run(OP, cwd, &full, options).await?;
        Ok(result
            .stdout
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect())
    }

    // Refs under `namespace` containing any of `commits`. Only the oldest commits of the set
    // are passed on, since a ref containing a descendant also contains its ancestors.
    async fn refs_containing(
        &self,
        cwd: &str,
        commits: &HashSet<String>,
        namespace: &str,
    ) -> GitResult<Vec<String>> {
        let stdin = commits.iter().map(|c| format!("{c}\n")).collect::<String>();
        let lines = self
            .authored_lines(
                cwd,
                &["rev-list", "--no-walk=unsorted", "--parents", "--stdin"],
                Some(stdin),
                None,
            )
            .await?;
        let roots: Vec<String> = lines
            .iter()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let commit = fields.next()?;
                (!fields.any(|parent| commits.contains(parent))).then(|| commit.to_string())
            })
            .collect();
        let mut refs: Vec<String> = Vec::new();
        for chunk in roots.chunks(256) {
            let mut args = vec!["for-each-ref", "--format=%(refname)"];
            for commit in chunk {
                args.extend(["--contains", commit]);
            }
            args.push(namespace);
            for name in self.authored_lines(cwd, &args, None, None).await? {
                if !refs.contains(&name) {
                    refs.push(name);
                }
            }
        }
        Ok(refs)
    }

    // With --walk-reflogs, --max-age compares each entry's own time. Walking many reflogs at
    // once slows down quadratically, so only the listed refs are read.
    async fn walk_reflogs(
        &self,
        cwd: &str,
        revision_args: &[&str],
        refs: &[String],
        captured_at: &str,
    ) -> GitResult<Vec<ReflogEntry>> {
        let max_age = format!("--max-age={captured_at}");
        let mut args = vec!["log", "--walk-reflogs"];
        args.extend_from_slice(revision_args);
        // A listed ref may be pruned before this walk reads it.
        args.extend([
            max_age.as_str(),
            "--format=%H %gD %gs",
            "--ignore-missing",
            "--stdin",
        ]);
        let stdin = refs.iter().map(|r| format!("{r}\n")).collect::<String>();
        Ok(self
            .authored_lines(cwd, &args, Some(stdin), None)
            .await?
            .iter()
            .map(|l| parse_reflog_entry(l))
            .collect())
    }

    // A commit is an import when a fetch delivered it since the previous checkpoint and no
    // reflog shows this repository creating it.
    async fn imported_commits(
        &self,
        cwd: &str,
        candidates: &HashSet<String>,
        captured_at: &str,
        start_head: &str,
    ) -> GitResult<HashSet<String>> {
        let remote_refs = self
            .refs_containing(cwd, candidates, "refs/remotes")
            .await?;
        if remote_refs.is_empty() {
            return Ok(HashSet::new());
        }
        // A push records commits this repository already had.
        let fetched_tips: HashSet<String> = self
            .walk_reflogs(cwd, &[], &remote_refs, captured_at)
            .await?
            .into_iter()
            .filter(|e| e.fetched && e.subject != "update by push")
            .map(|e| e.commit)
            .collect();
        if fetched_tips.is_empty() {
            return Ok(fetched_tips);
        }
        let max_age = format!("--max-age={captured_at}");
        let stdin = fetched_tips
            .iter()
            .map(|c| format!("{c}\n"))
            .collect::<String>()
            + &format!("^{start_head}\n");
        let fetched: HashSet<String> = self
            .authored_lines(cwd, &["rev-list", &max_age, "--stdin"], Some(stdin), None)
            .await?
            .into_iter()
            .filter(|c| candidates.contains(c))
            .collect();
        if fetched.is_empty() {
            return Ok(fetched);
        }
        // Fetching another branch can deliver a commit that was made here and pushed. Every
        // worktree's HEAD reflog is read; --all with refs/* excluded yields exactly those HEADs.
        let local_refs = self.refs_containing(cwd, &fetched, "refs/heads").await?;
        let created_here: HashSet<String> = self
            .walk_reflogs(
                cwd,
                &["--exclude=refs/*", "--all"],
                &local_refs,
                captured_at,
            )
            .await?
            .into_iter()
            .filter(is_local_creation)
            .map(|e| e.commit)
            .collect();
        Ok(fetched
            .into_iter()
            .filter(|c| !created_here.contains(c))
            .collect())
    }

    // Paths more than one parent of a merge changed since the merge base.
    async fn merge_shared_paths(
        &self,
        cwd: &str,
        args: &[&str],
        stdin: Option<String>,
    ) -> GitResult<Vec<String>> {
        let mut list = vec!["rev-list", "--merges", "--parents"];
        list.extend_from_slice(args);
        let mut shared = Vec::new();
        for merge in self.authored_lines(cwd, &list, stdin, None).await? {
            let parents: Vec<&str> = merge.split(' ').skip(1).collect();
            let mut base_args = vec!["merge-base", "--octopus"];
            base_args.extend(&parents);
            // Unrelated histories have no merge base; the combined diff still applies.
            let Some(base) = self
                .authored_lines(cwd, &base_args, None, None)
                .await
                .ok()
                .and_then(|l| l.into_iter().next())
            else {
                continue;
            };
            let mut counts: HashMap<String, usize> = HashMap::new();
            for parent in parents {
                let changed: HashSet<String> = self
                    .authored_paths(cwd, &["diff", &base, parent], None)
                    .await?
                    .into_iter()
                    .collect();
                for path in changed {
                    *counts.entry(path).or_default() += 1;
                }
            }
            shared.extend(
                counts
                    .into_iter()
                    .filter(|(_, count)| *count > 1)
                    .map(|(path, _)| path),
            );
        }
        Ok(shared)
    }

    // Remerge diffs retain merge conflict fixes while excluding clean upstream changes. Older
    // Git gets dense combined diffs plus every path more than one parent changed.
    async fn commit_paths(
        &self,
        cwd: &str,
        remerge: bool,
        args: &[&str],
        stdin: Option<String>,
    ) -> GitResult<Vec<String>> {
        let mut log = vec!["log"];
        log.extend_from_slice(args);
        if remerge {
            log.extend(["--format=", "--diff-merges=remerge"]);
            return self.authored_paths(cwd, &log, stdin).await;
        }
        log.extend(["--format=", "--cc"]);
        let mut paths = self.authored_paths(cwd, &log, stdin.clone()).await?;
        paths.extend(self.merge_shared_paths(cwd, args, stdin).await?);
        Ok(paths)
    }

    /// The paths a turn itself changed between two checkpoints, when HEAD moved between them.
    /// `None` means HEAD is unchanged or unrecorded, so every changed path belongs to the turn.
    pub async fn list_authored_paths(
        &self,
        cwd: &str,
        from_checkpoint_ref: &str,
        to_checkpoint_ref: &str,
        range: Option<&CheckpointRange>,
    ) -> GitResult<Option<HashSet<String>>> {
        let (turn_start, to, captured_at, start_head, end_head) = match range {
            Some(range) => (
                range.from.clone(),
                range.to.clone(),
                range.from_captured_at.clone(),
                range.start_head.clone(),
                range.end_head.clone(),
            ),
            None => {
                let turn_start = self
                    .resolve_turn_start(cwd, from_checkpoint_ref, to_checkpoint_ref)
                    .await?;
                let from_spec = format!("{turn_start}^{{commit}}");
                let to_spec = format!("{to_checkpoint_ref}^{{commit}}");
                let heads = self
                    .run(
                        OP,
                        cwd,
                        &[
                            "-c",
                            "log.showSignature=false",
                            "log",
                            "--no-walk=unsorted",
                            "--format=%ct %P",
                            &from_spec,
                            &to_spec,
                        ],
                        GitOptions::default(),
                    )
                    .await?;
                let mut lines = heads.stdout.trim_end().lines();
                let mut from_fields = lines.next().unwrap_or("").split(' ');
                let captured_at = from_fields.next().unwrap_or("").to_string();
                let start_head = from_fields.next().unwrap_or("").to_string();
                let end_head = lines
                    .next()
                    .unwrap_or("")
                    .split(' ')
                    .nth(1)
                    .unwrap_or("")
                    .to_string();
                (
                    turn_start,
                    to_checkpoint_ref.to_string(),
                    captured_at,
                    start_head,
                    end_head,
                )
            }
        };
        if start_head.is_empty() || end_head.is_empty() || start_head == end_head {
            return Ok(None);
        }
        let version = self
            .run(
                "GitVcsDriver.supportsRemergeDiff",
                cwd,
                &["version"],
                GitOptions::allow_fail(),
            )
            .await;
        let remerge = version.is_ok_and(|v| v.exit_code == 0 && supports_remerge_diff(&v.stdout));
        let max_age = format!("--max-age={captured_at}");
        let forward = format!("{start_head}..{end_head}");
        let backward = format!("{end_head}..{start_head}");
        let start_commit = format!("{turn_start}^{{commit}}");
        let to_commit = format!("{to}^{{commit}}");
        let recent = self
            .authored_lines(cwd, &["rev-list", &max_age, &forward], None, None)
            .await?;
        let mut paths: HashSet<String> = HashSet::new();
        paths.extend(
            self.authored_paths(cwd, &["diff", &start_head, &start_commit], None)
                .await?,
        );
        paths.extend(
            self.authored_paths(cwd, &["diff", &end_head, &to_commit], None)
                .await?,
        );
        paths.extend(self.commit_paths(cwd, remerge, &[&backward], None).await?);

        // Local creation evidence already overrides fetched history in the full scan.
        let mut unproven: HashSet<String> = recent.iter().cloned().collect();
        if !recent.is_empty() && recent.len() <= HEAD_MOVES_SCAN_LIMIT {
            let max_count = format!("--max-count={HEAD_MOVES_SCAN_LIMIT}");
            let since = format!("--since=@{captured_at}");
            if let Ok(lines) = self
                .authored_lines(
                    cwd,
                    &[
                        "log",
                        "--walk-reflogs",
                        &max_count,
                        "HEAD",
                        &since,
                        "--format=%H %gD %gs",
                    ],
                    None,
                    Some(1_000),
                )
                .await
            {
                for line in lines {
                    let entry = parse_reflog_entry(&line);
                    if is_local_creation(&entry) {
                        unproven.remove(&entry.commit);
                    }
                }
            }
        }
        // Without readable reflogs every recent commit stays attributed.
        let imported = if unproven.is_empty() {
            HashSet::new()
        } else {
            self.imported_commits(cwd, &unproven, &captured_at, &start_head)
                .await
                .unwrap_or_default()
        };
        let own: Vec<&String> = recent.iter().filter(|c| !imported.contains(*c)).collect();
        if !own.is_empty() {
            let stdin = own.iter().map(|c| format!("{c}\n")).collect::<String>();
            paths.extend(
                self.commit_paths(
                    cwd,
                    remerge,
                    &["--no-walk=unsorted", "--stdin"],
                    Some(stdin),
                )
                .await?,
            );
        }
        Ok(Some(paths))
    }

    /// The changed files that are the turn's own work, or `None` to keep every changed file.
    pub async fn retained_files(
        &self,
        comparison: &Comparison,
    ) -> Option<Vec<TurnDiffFileSummary>> {
        let authored = self
            .list_authored_paths(
                &comparison.cwd,
                &comparison.from_checkpoint_ref,
                &comparison.to_checkpoint_ref,
                comparison.range.as_ref(),
            )
            .await
            .ok()
            .flatten()?;
        let numstat = self
            .diff_checkpoints(DiffCheckpointsInput {
                format: DiffFormat::Numstat,
                ..comparison.diff_input()
            })
            .await;
        let files = numstat
            .map(|n| parse_turn_diff_files_from_numstat(&n))
            .unwrap_or_default();
        let retained: Vec<_> = files
            .iter()
            .filter(|f| !is_git_import(f, Some(&authored)))
            .cloned()
            .collect();
        (retained.len() != files.len()).then_some(retained)
    }

    /// A turn's patch of at most `max_bytes`. Retained paths are selected before the patch is
    /// generated, so imported bulk cannot exhaust the limit.
    pub async fn patch_between(
        &self,
        comparison: &Comparison,
        max_bytes: usize,
    ) -> GitResult<String> {
        let batches: Vec<Option<Vec<String>>> = match self.retained_files(comparison).await {
            None => vec![None],
            Some(files) => batch_file_paths(&files).into_iter().map(Some).collect(),
        };
        let mut diff = String::new();
        let mut remaining = max_bytes;
        for file_paths in batches {
            let patch = self
                .diff_checkpoints(DiffCheckpointsInput {
                    file_paths,
                    // One extra byte distinguishes an exact fit from a truncated patch.
                    max_output_bytes: Some(remaining + 1),
                    ..comparison.diff_input()
                })
                .await?;
            let patch = patch
                .strip_suffix(crate::process::OUTPUT_TRUNCATED_MARKER)
                .unwrap_or(&patch);
            diff.push_str(patch);
            if patch.len() > remaining {
                return Ok(truncate_diff(&diff, max_bytes));
            }
            remaining -= patch.len();
        }
        Ok(diff)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoint::{scope_ref, CaptureCheckpointInput};
    use crate::testing::{git_in, TestRepo};

    #[test]
    fn parses_numstat_records() {
        let files =
            parse_turn_diff_files_from_numstat("3\t1\tz.txt\0-\t-\tbin.png\0".to_string().as_str());
        assert_eq!(
            files
                .iter()
                .map(|f| (f.path.as_str(), f.additions, f.deletions))
                .collect::<Vec<_>>(),
            vec![("bin.png", 0, 0), ("z.txt", 3, 1)]
        );
        let renamed = parse_turn_diff_files_from_numstat("1\t0\t\0old.txt\0new.txt\0garbage\0");
        assert_eq!(renamed.len(), 1);
        assert_eq!(renamed[0].previous_path.as_deref(), Some("old.txt"));
        let authored: HashSet<String> = ["old.txt".to_string()].into();
        assert!(!is_git_import(&renamed[0], Some(&authored)));
        assert!(!is_git_import(&renamed[0], None));
        assert!(is_git_import(&renamed[0], Some(&HashSet::new())));
    }

    #[test]
    fn batches_and_truncates() {
        let file = |path: String| TurnDiffFileSummary {
            path,
            previous_path: None,
            additions: 0,
            deletions: 0,
        };
        let files: Vec<_> = (0..30)
            .map(|i| file(format!("{i}-{}", "x".repeat(1_000))))
            .collect();
        let batches = batch_file_paths(&files);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches.iter().map(Vec::len).sum::<usize>(), 30);
        let cut = truncate_diff("aé-and-more-text-here", 15);
        assert_eq!(cut, format!("a{CHECKPOINT_DIFF_TRUNCATED_MARKER}"));
        assert!(supports_remerge_diff("git version 2.45.1.windows.1\n"));
        assert!(!supports_remerge_diff("git version 2.34.1"));
        let entry = |subject: &str| parse_reflog_entry(&format!("abc HEAD@{{0}} {subject}"));
        assert!(is_local_creation(&entry("commit: work")));
        assert!(!is_local_creation(&entry("pull: Fast-forward")));
        assert!(!is_local_creation(&entry("checkout: moving from a to b")));
        assert!(!is_local_creation(&parse_reflog_entry(
            "abc refs/remotes/origin/main@{0} fetch: fast-forward"
        )));
    }

    #[tokio::test]
    async fn pulled_commits_are_not_the_turns_work_but_local_commits_are() {
        let git = Git::default();
        let repo = TestRepo::new();
        let remote = repo.with_origin();
        let capture = |name: &str, previous: Option<&str>| CaptureCheckpointInput {
            cwd: repo.cwd(),
            checkpoint_ref: scope_ref("s", name),
            previous_checkpoint_ref: previous.map(|p| scope_ref("s", p)),
            exclude_paths: Vec::new(),
        };
        git.capture_checkpoint(capture("0", None)).await.unwrap();
        let other = tempfile::tempdir().unwrap();
        git_in(
            other.path(),
            &["clone", "-q", &remote.path().to_string_lossy(), "."],
        );
        git_in(other.path(), &["config", "user.name", "T"]);
        git_in(other.path(), &["config", "user.email", "t@example.com"]);
        std::fs::write(other.path().join("upstream.txt"), "upstream\n").unwrap();
        git_in(other.path(), &["add", "-A"]);
        git_in(other.path(), &["commit", "-q", "-m", "upstream"]);
        git_in(other.path(), &["push", "-q"]);
        repo.git(&["pull", "-q", "--ff-only"]);
        repo.write("local.txt", "committed by the turn\n");
        repo.commit_all("turn commit");
        repo.write("edit.txt", "uncommitted\n");
        let range = git
            .capture_checkpoint(capture("1", Some("0")))
            .await
            .unwrap()
            .unwrap();
        let expected: HashSet<String> = ["local.txt".to_string(), "edit.txt".to_string()].into();
        for range in [Some(&range), None] {
            let authored = git
                .list_authored_paths(
                    &repo.cwd(),
                    &scope_ref("s", "0"),
                    &scope_ref("s", "1"),
                    range,
                )
                .await
                .unwrap()
                .unwrap();
            assert_eq!(authored, expected);
        }
        let comparison = Comparison {
            cwd: repo.cwd(),
            from_checkpoint_ref: scope_ref("s", "0"),
            to_checkpoint_ref: scope_ref("s", "1"),
            ignore_whitespace: false,
            exclude_paths: Vec::new(),
            range: Some(range),
        };
        let patch = git.patch_between(&comparison, 1_000_000).await.unwrap();
        assert!(
            patch.contains("b/local.txt")
                && patch.contains("b/edit.txt")
                && !patch.contains("upstream.txt")
        );
        let cut = git.patch_between(&comparison, 120).await.unwrap();
        assert!(cut.len() <= 120 && cut.ends_with(CHECKPOINT_DIFF_TRUNCATED_MARKER));

        // HEAD did not move: every changed path is the turn's.
        repo.write("more.txt", "more\n");
        git.capture_checkpoint(capture("2", Some("1")))
            .await
            .unwrap();
        assert_eq!(
            git.list_authored_paths(
                &repo.cwd(),
                &scope_ref("s", "1"),
                &scope_ref("s", "2"),
                None
            )
            .await
            .unwrap(),
            None
        );
    }
}
