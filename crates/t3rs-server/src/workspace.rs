//! Workspace folder discovery RPCs.
//!
//! `workspace.scanFolders` is disk-backed and follows the upstream discovery rules:
//! repositories own their history only when `.git` is a directory, one wrapper level is
//! inspected, `.code-workspace` entries are merged, symlinks are deduplicated, and
//! submodules stay with their parent repository. Project-scoped folder listing and task
//! folders are wired when project orchestration state lands.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use t3rs_contracts::{WorkspaceScanFoldersInput, PROJECT_TRACKED_FOLDERS_MAX};

use crate::rpc::server::{decode_payload, RpcCall, RpcError, RpcReply, RpcRouter};

fn error(operation: &str, detail: impl Into<String>) -> RpcError {
    RpcError::fail(json!({
        "_tag": "WorkspaceFoldersError",
        "operation": operation,
        "detail": detail.into(),
    }))
}

fn expand_home(input: &str) -> PathBuf {
    if input == "~" || input.starts_with("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(input.get(2..).unwrap_or(""));
        }
    }
    PathBuf::from(input)
}

fn bounded_name(name: &str) -> String {
    name.trim_start()
        .chars()
        .take(128)
        .collect::<String>()
        .trim_end()
        .to_string()
}

fn owns_history(path: &Path) -> bool {
    path.join(".git")
        .metadata()
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false)
}

fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn child_folders(path: &Path) -> Vec<PathBuf> {
    let mut children = std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    (!name.starts_with('.') && name != "node_modules" && entry.path().is_dir())
                        .then(|| entry.path())
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    children.sort();
    children
}

fn read_code_workspace(root: &Path, file_name: &str) -> Option<Vec<(PathBuf, String)>> {
    let text = std::fs::read_to_string(root.join(file_name)).ok()?;
    let document: Value = serde_json::from_str(&text).ok()?;
    let folders = document.get("folders")?.as_array()?;
    let mut out = Vec::new();
    for folder in folders {
        let Some(relative) = folder.get("path").and_then(Value::as_str) else {
            continue;
        };
        if relative.is_empty() {
            continue;
        }
        let resolved = root.join(relative);
        let resolved_text = resolved.to_string_lossy();
        if resolved_text != resolved_text.trim() {
            continue;
        }
        let fallback = resolved
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = folder
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(bounded_name)
            .unwrap_or_else(|| bounded_name(&fallback));
        out.push((resolved, name));
    }
    Some(out)
}

fn parse_gitmodules_paths(text: &str) -> Vec<String> {
    let mut in_submodule = false;
    let mut paths = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_submodule = trimmed.to_ascii_lowercase().starts_with("[submodule");
            continue;
        }
        if in_submodule && trimmed.starts_with("path") {
            if let Some((_, value)) = trimmed.split_once('=') {
                let value = value.trim().trim_matches('"');
                if !value.is_empty() {
                    paths.push(value.replace('\\', "/"));
                }
            }
        }
    }
    paths
}

fn contains_path(candidate_root: &Path, root: &Path) -> bool {
    root == candidate_root || root.starts_with(candidate_root)
}

fn scan(input: WorkspaceScanFoldersInput) -> Result<RpcReply, RpcError> {
    let root_input = input.workspace_root.trim();
    let root = expand_home(root_input);
    let root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir()
            .map_err(|err| error("scan", err.to_string()))?
            .join(root)
    };
    let entries = std::fs::read_dir(&root)
        .map_err(|_| error("scan", format!("Could not read {}.", root.display())))?;
    let mut names = entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();

    let mut code_workspace_file = None;
    let mut listed = None;
    for name in names
        .iter()
        .filter(|name| name.ends_with(".code-workspace"))
    {
        if let Some(folders) = read_code_workspace(&root, name) {
            code_workspace_file = Some(root.join(name));
            listed = Some(folders);
            break;
        }
    }

    let mut children = Vec::new();
    for name in names
        .iter()
        .filter(|name| !name.starts_with('.') && name.as_str() != "node_modules")
    {
        let folder = root.join(name);
        if !folder.is_dir() {
            continue;
        }
        if owns_history(&folder) {
            children.push((folder, bounded_name(name), "child"));
        } else if !folder.join(".git").exists() {
            for nested in child_folders(&folder) {
                if owns_history(&nested) {
                    let name = nested
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    children.push((nested, bounded_name(&name), "child"));
                }
            }
        }
    }

    let submodules = std::fs::read_to_string(root.join(".gitmodules"))
        .map(|text| parse_gitmodules_paths(&text))
        .unwrap_or_default();
    let real_root = real_path(&root);
    let mut seen = std::collections::HashSet::new();
    let mut candidates = Vec::new();
    for (path, name) in listed.unwrap_or_default() {
        candidates.push((path, name, "code-workspace"));
    }
    candidates.extend(children);

    let mut folders = Vec::new();
    for (path, name, source) in candidates {
        let real = real_path(&path);
        // A folder containing the scan root is one of its parents and must not be tracked.
        if seen.contains(&real) || contains_path(&real, &real_root) {
            continue;
        }
        seen.insert(real);
        let relative = path
            .strip_prefix(&root)
            .ok()
            .map(|path| path.to_string_lossy().replace('\\', "/"));
        if relative.is_some_and(|relative| submodules.contains(&relative)) {
            continue;
        }
        if !path.exists() {
            continue;
        }
        folders.push(json!({
            "path": path,
            "name": name,
            "isGitRepository": owns_history(&path),
            "source": source,
        }));
        if folders.len() >= PROJECT_TRACKED_FOLDERS_MAX as usize {
            break;
        }
    }

    RpcReply::value(json!({
        "workspaceRoot": root,
        "isGitRepository": root.join(".git").exists(),
        "codeWorkspaceFile": code_workspace_file,
        "folders": folders,
    }))
}

/// Registers workspace discovery methods.
pub fn register(router: &mut RpcRouter<()>) {
    router
        .register(
            "workspace.scanFolders",
            |_call: RpcCall<()>, payload: Value| async move {
                let input = decode_payload::<WorkspaceScanFoldersInput>(payload)?;
                scan(input)
            },
        )
        .expect("workspace.scanFolders is a declared RPC");
}
