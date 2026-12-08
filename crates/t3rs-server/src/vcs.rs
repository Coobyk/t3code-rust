//! Git repository and worktree RPC handlers.
//!
//! This wires the ported Git driver to the websocket contract. The operations are
//! real Git operations. Status subscriptions are currently poller-based rather
//! than upstream's index/ref watcher, and host pull-request enrichment is left to
//! the provider integration layer.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use futures::stream;
use serde_json::{json, Value};
use t3rs_contracts::{
    GitCommandError, VcsCreateRefInput, VcsCreateWorktreeInput, VcsInitInput, VcsInitInputKind,
    VcsListRefsInput, VcsListRefsInputRefKind, VcsPullInput, VcsRefreshStatusRpcPayload,
    VcsRemoveWorktreeInput, VcsStatusInput, VcsStatusSubscriptionInput, VcsSwitchRefInput,
};
use t3rs_git::commit::PullStatus;
use t3rs_git::git::{Git, ListRefsInput, StatusDetails, StatusOptions};

use crate::rpc::server::{decode_payload, RpcCall, RpcError, RpcReply, RpcRouter};

fn git_error(error: GitCommandError) -> RpcError {
    RpcError::fail(error)
}

fn git_failure(operation: &str, cwd: &str, detail: impl Into<String>) -> GitCommandError {
    GitCommandError {
        tag: Default::default(),
        operation: operation.into(),
        command: "git".into(),
        cwd: cwd.into(),
        argument_count: None,
        exit_code: None,
        stdout_length: None,
        stderr_length: None,
        output_length: None,
        reason: None,
        detail: detail.into(),
        cause: None,
    }
}

fn ref_json(reference: t3rs_git::git::GitRef) -> Value {
    json!({
        "name": reference.name,
        "isRemote": reference.is_remote,
        "remoteName": reference.remote_name,
        "upstreamRef": reference.upstream_ref,
        "current": reference.current,
        "isDefault": reference.is_default,
        "worktreePath": reference.worktree_path,
    })
}

async fn list_refs(input: VcsListRefsInput) -> Result<RpcReply, RpcError> {
    let git = Git::default();
    let repository = git.detect_repository(&input.cwd).await.map_err(git_error)?;
    let Some(repository) = repository else {
        return RpcReply::value(json!({
            "refs": [],
            "isRepo": false,
            "hasPrimaryRemote": false,
            "nextCursor": null,
            "totalCount": 0,
        }));
    };
    let remote = match input.ref_kind {
        Some(VcsListRefsInputRefKind::Local) => Some(false),
        Some(VcsListRefsInputRefKind::Remote) => Some(true),
        _ => None,
    };
    let result = git
        .list_refs(ListRefsInput {
            cwd: input.cwd.clone(),
            query: input.query,
            cursor: input.cursor.map(|cursor| cursor as usize),
            limit: input.limit.map(|limit| limit as usize),
            remote,
        })
        .await
        .map_err(git_error)?;
    let cwd_physical = std::fs::canonicalize(&input.cwd).ok();
    let root_physical = std::fs::canonicalize(&repository.root_path).ok();
    let is_at_repository_root = match (cwd_physical, root_physical) {
        (Some(cwd), Some(root)) => Some(cwd == root),
        _ => None,
    };
    let mut response = json!({
        "refs": result.refs.into_iter().map(ref_json).collect::<Vec<_>>(),
        "isRepo": result.is_repo,
        "hasPrimaryRemote": result.has_primary_remote,
        "nextCursor": result.next_cursor,
        "totalCount": result.total_count,
    });
    if let Some(is_root) = is_at_repository_root {
        response["isAtRepositoryRoot"] = json!(is_root);
    }
    RpcReply::value(response)
}

async fn create_ref(input: VcsCreateRefInput) -> Result<RpcReply, RpcError> {
    let git = Git::default();
    git.create_ref(&input.cwd, &input.ref_name, None)
        .await
        .map_err(git_error)?;
    if input.switch_ref == Some(true) {
        git.switch_ref(&input.cwd, &input.ref_name)
            .await
            .map_err(git_error)?;
    }
    RpcReply::value(json!({"refName": input.ref_name}))
}

async fn switch_ref(input: VcsSwitchRefInput) -> Result<RpcReply, RpcError> {
    let current = Git::default()
        .switch_ref(&input.cwd, &input.ref_name)
        .await
        .map_err(git_error)?;
    RpcReply::value(json!({"refName": current}))
}

async fn init(input: VcsInitInput) -> Result<RpcReply, RpcError> {
    if matches!(input.kind, Some(VcsInitInputKind::Jj)) {
        return Err(git_error(git_failure(
            "VcsProvisioning.initRepository",
            &input.cwd,
            "Jujutsu repositories are not supported by this server yet.",
        )));
    }
    Git::default()
        .init_repository(&input.cwd)
        .await
        .map_err(git_error)?;
    Ok(RpcReply::Void)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

fn stable_hash(text: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn default_worktree_path(cwd: &str, branch: &str) -> PathBuf {
    let repo_name = Path::new(cwd)
        .canonicalize()
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "repository".into());
    let mut prefix = branch.replace('/', "-");
    prefix.truncate(23);
    if prefix.is_empty() {
        prefix.push_str("worktree");
    }
    let hash = stable_hash(&format!("{cwd}\0{branch}"));
    home_dir()
        .join(".t3rs")
        .join("worktrees")
        .join(repo_name)
        .join(format!("{prefix}-{hash:016x}"))
}

async fn create_worktree(input: VcsCreateWorktreeInput) -> Result<RpcReply, RpcError> {
    let target_branch = input
        .new_ref_name
        .clone()
        .unwrap_or_else(|| input.ref_name.clone());
    let path = match input.path.clone() {
        Some(path) => PathBuf::from(path),
        None => default_worktree_path(&input.cwd, &target_branch),
    };
    if !path.is_absolute() {
        return Err(git_error(git_failure(
            "GitVcsDriver.createWorktree",
            &input.cwd,
            "The worktree path must be absolute.",
        )));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            git_error(git_failure(
                "GitVcsDriver.createWorktree",
                &input.cwd,
                format!("Failed to create the worktree parent directory: {error}"),
            ))
        })?;
    }
    let worktree = Git::default()
        .create_worktree(t3rs_git::git::CreateWorktreeInput {
            cwd: input.cwd,
            ref_name: input.ref_name,
            new_ref_name: input.new_ref_name,
            path: path.to_string_lossy().into_owned(),
        })
        .await
        .map_err(git_error)?;
    RpcReply::value(json!({"worktree": {"path": worktree.path, "refName": worktree.ref_name}}))
}

async fn remove_worktree(input: VcsRemoveWorktreeInput) -> Result<RpcReply, RpcError> {
    Git::default()
        .remove_worktree(&input.cwd, &input.path, input.force == Some(true))
        .await
        .map_err(git_error)?;
    Ok(RpcReply::Void)
}

fn working_tree_json(details: &StatusDetails, omit_files: bool) -> Value {
    let files = if omit_files {
        Vec::new()
    } else {
        details
            .working_tree
            .files
            .iter()
            .map(|file| {
                json!({"path": file.path, "insertions": file.insertions, "deletions": file.deletions})
            })
            .collect()
    };
    let mut tree = json!({
        "files": files,
        "insertions": details.working_tree.insertions,
        "deletions": details.working_tree.deletions,
    });
    if let Some(root) = &details.working_tree.root_path {
        tree["rootPath"] = json!(root);
    }
    if omit_files {
        tree["filesOmitted"] = json!(true);
        tree["fileCount"] = json!(details.working_tree.files.len());
    }
    tree
}

fn local_status_json(details: &StatusDetails, omit_files: bool) -> Value {
    json!({
        "isRepo": details.is_repo,
        "hasPrimaryRemote": details.has_origin_remote,
        "isDefaultRef": details.is_default_branch,
        "refName": details.branch,
        "hasWorkingTreeChanges": details.has_working_tree_changes,
        "workingTree": working_tree_json(details, omit_files),
    })
}

fn remote_status_json(details: &StatusDetails) -> Value {
    json!({
        "hasUpstream": details.has_upstream,
        "aheadCount": details.ahead_count,
        "behindCount": details.behind_count,
        "aheadOfDefaultCount": details.ahead_of_default_count,
        "pr": null,
    })
}

fn full_status_json(details: &StatusDetails, omit_files: bool) -> Value {
    let mut value = local_status_json(details, omit_files);
    let object = value.as_object_mut().expect("status object");
    let remote = remote_status_json(details)
        .as_object()
        .expect("remote object")
        .clone();
    object.extend(remote);
    value
}

async fn status_details(cwd: &str, include_divergence: bool) -> Result<StatusDetails, RpcError> {
    Git::default()
        .status_details(cwd, StatusOptions { include_divergence })
        .await
        .map_err(git_error)
}

async fn refresh_status(input: VcsRefreshStatusRpcPayload) -> Result<RpcReply, RpcError> {
    let details = status_details(&input.cwd, input.local_only != Some(true)).await?;
    if input.omit_result == Some(true) {
        return RpcReply::value(json!({"omitted": true}));
    }
    RpcReply::value(full_status_json(&details, false))
}

async fn pull(input: VcsPullInput) -> Result<RpcReply, RpcError> {
    let result = Git::default()
        .pull_current_branch(&input.cwd)
        .await
        .map_err(git_error)?;
    RpcReply::value(json!({
        "status": match result.status {
            PullStatus::Pulled => "pulled",
            PullStatus::SkippedUpToDate => "skipped_up_to_date",
        },
        "refName": result.ref_name,
        "upstreamRef": result.upstream_ref,
    }))
}

struct StatusPoll {
    cwd: String,
    include_remote: bool,
    omit_files: bool,
    first: bool,
    last_local: Option<String>,
    last_remote: Option<String>,
    pending: VecDeque<Value>,
}

fn subscribe_status(input: VcsStatusSubscriptionInput) -> Result<RpcReply, RpcError> {
    let state = StatusPoll {
        cwd: input.cwd,
        include_remote: input.include_remote != Some(false),
        omit_files: input.omit_working_tree_files == Some(true),
        first: true,
        last_local: None,
        last_remote: None,
        pending: VecDeque::new(),
    };
    let stream = stream::unfold(state, |mut state| async move {
        loop {
            if let Some(value) = state.pending.pop_front() {
                return Some((Ok(value), state));
            }
            if !state.first {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
            }
            let details = match status_details(&state.cwd, state.include_remote).await {
                Ok(details) => details,
                Err(error) if state.first => return Some((Err(error), state)),
                Err(_) => continue,
            };
            let local = local_status_json(&details, state.omit_files);
            let remote = state.include_remote.then(|| remote_status_json(&details));
            let local_key = local.to_string();
            let remote_key = remote.as_ref().map(ToString::to_string);
            if state.first {
                state.first = false;
                let mut snapshot = json!({"_tag": "snapshot", "local": local});
                if let Some(remote) = remote {
                    snapshot["remote"] = remote;
                }
                state.last_local = Some(local_key);
                state.last_remote = remote_key;
                state.pending.push_back(snapshot);
                continue;
            }
            if state.last_local.as_deref() != Some(local_key.as_str()) {
                state.last_local = Some(local_key);
                state
                    .pending
                    .push_back(json!({"_tag": "localUpdated", "local": local}));
            }
            if state.last_remote != remote_key {
                state.last_remote = remote_key.clone();
                state
                    .pending
                    .push_back(json!({"_tag": "remoteUpdated", "remote": remote}));
            }
        }
    });
    Ok(RpcReply::Stream(Box::pin(stream)))
}

async fn branch_status(cwd: &str) -> Result<Value, RpcError> {
    let details = status_details(cwd, false).await?;
    Ok(json!({"refName": details.branch, "isRepo": details.is_repo}))
}

fn subscribe_branch(input: VcsStatusInput) -> Result<RpcReply, RpcError> {
    struct BranchPoll {
        cwd: String,
        first: bool,
        last: Option<String>,
    }
    let state = BranchPoll {
        cwd: input.cwd,
        first: true,
        last: None,
    };
    let stream = stream::unfold(state, |mut state| async move {
        loop {
            if !state.first {
                tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            }
            let value = match branch_status(&state.cwd).await {
                Ok(value) => value,
                Err(error) if state.first => return Some((Err(error), state)),
                Err(_) => continue,
            };
            let key = value.to_string();
            if state.first || state.last.as_deref() != Some(key.as_str()) {
                state.first = false;
                state.last = Some(key);
                return Some((Ok(value), state));
            }
        }
    });
    Ok(RpcReply::Stream(Box::pin(stream)))
}

/// Registers Git repository methods.
pub fn register(router: &mut RpcRouter<()>) {
    macro_rules! unary {
        ($name:literal, $input:ty, $handler:expr) => {
            router
                .register($name, |_call: RpcCall<()>, payload: Value| async move {
                    let input = decode_payload::<$input>(payload)?;
                    $handler(input).await
                })
                .expect(concat!($name, " is a declared RPC"));
        };
    }
    unary!("vcs.listRefs", VcsListRefsInput, list_refs);
    unary!("vcs.createRef", VcsCreateRefInput, create_ref);
    unary!("vcs.switchRef", VcsSwitchRefInput, switch_ref);
    unary!("vcs.init", VcsInitInput, init);
    unary!(
        "vcs.createWorktree",
        VcsCreateWorktreeInput,
        create_worktree
    );
    unary!(
        "vcs.removeWorktree",
        VcsRemoveWorktreeInput,
        remove_worktree
    );
    unary!(
        "vcs.refreshStatus",
        VcsRefreshStatusRpcPayload,
        refresh_status
    );
    unary!("vcs.pull", VcsPullInput, pull);
    router
        .register(
            "subscribeVcsStatus",
            |_call: RpcCall<()>, payload: Value| async move {
                let input = decode_payload::<VcsStatusSubscriptionInput>(payload)?;
                subscribe_status(input)
            },
        )
        .expect("subscribeVcsStatus is a declared RPC");
    router
        .register(
            "subscribeVcsBranch",
            |_call: RpcCall<()>, payload: Value| async move {
                let input = decode_payload::<VcsStatusInput>(payload)?;
                subscribe_branch(input)
            },
        )
        .expect("subscribeVcsBranch is a declared RPC");
    unary!(
        "vcs.refreshBranch",
        VcsStatusInput,
        |_input: VcsStatusInput| async move { Ok(RpcReply::Void) }
    );
}
