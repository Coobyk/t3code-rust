//! Client-side permission policy for ACP tool calls.
//!
//! Reads never prompt. A mutation is only auto-approved when every path it
//! names canonicalizes (symlinks resolved) inside the working directory or a
//! writable root; anything unreadable fails closed.

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

#[derive(Debug, Clone, Default)]
pub struct AcpRuntimePolicy {
    pub runtime_mode: String,
    pub cwd: Option<String>,
    pub approval_policy: Option<Value>,
    pub sandbox_policy: Option<Value>,
    /// The thread's other folders.
    pub extra_roots: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpPermissionDisposition {
    Allow,
    Ask,
    Deny,
}

/// Every path a file change touches, each exactly as the agent sent it, or
/// `Unknown` when any part of the change could not be read. An unknown change
/// is never approved by a folder check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpChangedPaths {
    Known(Vec<String>),
    Unknown,
}

impl AcpChangedPaths {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Known(paths) if paths.is_empty())
    }
}

/// A change that names more paths than this is treated as unknown.
const MAX_ACP_CHANGED_PATHS: usize = 256;

/// The keys of a tool call's raw input that name a file it changes.
pub const ACP_RAW_INPUT_PATH_KEYS: [&str; 3] = ["path", "filePath", "file_path"];

fn has_scheme_or_drive_prefix(value: &str) -> bool {
    let mut chars = value.chars();
    if !chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
    {
        return false;
    }
    for character in chars {
        if character == ':' {
            return true;
        }
        if !(character.is_ascii_alphanumeric() || matches!(character, '+' | '.' | '-')) {
            return false;
        }
    }
    false
}

/// The path as given when policy can resolve it the way the agent will.
fn checkable_path(value: Option<&Value>) -> Option<&str> {
    let value = value?.as_str()?;
    if value.trim().is_empty() || value.contains('\0') {
        return None;
    }
    if Path::new(value).is_absolute() {
        return Some(value);
    }
    if value.starts_with('~') || has_scheme_or_drive_prefix(value) {
        return None;
    }
    if std::path::MAIN_SEPARATOR == '/' && value.contains('\\') {
        return None;
    }
    Some(value)
}

/// Both sets together; unknown stays unknown.
pub fn merge_changed_paths(
    left: Option<&AcpChangedPaths>,
    right: Option<&AcpChangedPaths>,
) -> AcpChangedPaths {
    let (left, right) = match (left, right) {
        (Some(AcpChangedPaths::Unknown), _) | (_, Some(AcpChangedPaths::Unknown)) => {
            return AcpChangedPaths::Unknown
        }
        (Some(AcpChangedPaths::Known(left)), Some(AcpChangedPaths::Known(right))) => (left, right),
        (Some(AcpChangedPaths::Known(only)), None) | (None, Some(AcpChangedPaths::Known(only))) => {
            return AcpChangedPaths::Known(only.clone());
        }
        (None, None) => return AcpChangedPaths::Known(Vec::new()),
    };
    if left.is_empty() {
        return AcpChangedPaths::Known(right.clone());
    }
    if right.is_empty() {
        return AcpChangedPaths::Known(left.clone());
    }
    let mut merged = left.clone();
    for path in right {
        if !merged.contains(path) {
            merged.push(path.clone());
        }
    }
    if merged.len() > MAX_ACP_CHANGED_PATHS {
        AcpChangedPaths::Unknown
    } else {
        AcpChangedPaths::Known(merged)
    }
}

/// Which files a tool call changes: its locations, its diffs and the path
/// keys of its raw input. A part without a checkable path, or of a kind this
/// client does not know, makes it all unknown.
pub fn changed_paths_of_tool_call(
    locations: Option<&Value>,
    content: Option<&Value>,
    raw_input: Option<&Value>,
) -> AcpChangedPaths {
    let mut paths: Vec<String> = Vec::new();
    let mut complete = true;
    let mut require = |value: Option<&Value>, complete: &mut bool| match checkable_path(value) {
        Some(path) => {
            if !paths.iter().any(|existing| existing == path) {
                paths.push(path.to_owned());
            }
        }
        None => *complete = false,
    };
    match locations {
        Some(Value::Array(locations)) => {
            for location in locations {
                require(
                    location
                        .as_object()
                        .and_then(|location| location.get("path")),
                    &mut complete,
                );
            }
        }
        None | Some(Value::Null) => {}
        Some(_) => complete = false,
    }
    match content {
        Some(Value::Array(entries)) => {
            for entry in entries {
                let entry = entry.as_object();
                let kind = entry
                    .and_then(|entry| entry.get("type"))
                    .and_then(Value::as_str);
                let Some(entry) = entry.filter(|_| kind == Some("diff")) else {
                    if !matches!(kind, Some("content" | "terminal")) {
                        complete = false;
                    }
                    continue;
                };
                let path = entry.get("path").filter(|path| !path.is_null());
                match entry.get("changes") {
                    None | Some(Value::Null) => require(entry.get("path"), &mut complete),
                    Some(Value::Array(changes)) => {
                        if path.is_some() {
                            require(path, &mut complete);
                        }
                        for change in changes {
                            let change = change.as_object();
                            match change
                                .and_then(|change| change.get("operation"))
                                .and_then(Value::as_str)
                            {
                                Some("move") => {
                                    require(
                                        change.and_then(|change| change.get("oldPath")),
                                        &mut complete,
                                    );
                                    require(
                                        change.and_then(|change| change.get("path")),
                                        &mut complete,
                                    );
                                }
                                // A copy only reads its source.
                                Some("add" | "delete" | "modify" | "copy") => {
                                    require(
                                        change.and_then(|change| change.get("path")),
                                        &mut complete,
                                    );
                                }
                                // An unknown operation may write where its fields do not show.
                                _ => complete = false,
                            }
                        }
                    }
                    Some(_) => complete = false,
                }
            }
        }
        None | Some(Value::Null) => {}
        Some(_) => complete = false,
    }
    if let Some(input) = raw_input.and_then(Value::as_object) {
        for key in ACP_RAW_INPUT_PATH_KEYS {
            if let Some(value) = input.get(key).filter(|value| !value.is_null()) {
                require(Some(value), &mut complete);
            }
        }
    }
    if complete && paths.len() <= MAX_ACP_CHANGED_PATHS {
        AcpChangedPaths::Known(paths)
    } else {
        AcpChangedPaths::Unknown
    }
}

pub fn changed_paths_of_tool_call_value(tool_call: &Value) -> AcpChangedPaths {
    changed_paths_of_tool_call(
        tool_call.get("locations"),
        tool_call.get("content"),
        tool_call.get("rawInput"),
    )
}

/// The path is joined exactly as written; only the operating system may read it differently.
fn resolve_permission_path(path: &str, cwd: Option<&str>) -> Option<String> {
    if path.trim().is_empty() {
        return None;
    }
    if Path::new(path).is_absolute() {
        return Some(path.to_owned());
    }
    let cwd = cwd.filter(|cwd| !cwd.trim().is_empty())?;
    let separator = std::path::MAIN_SEPARATOR;
    Some(if cwd.ends_with(separator) {
        format!("{cwd}{path}")
    } else {
        format!("{cwd}{separator}{path}")
    })
}

fn lexically_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component);
                }
            }
            other => normalized.push(other),
        }
    }
    normalized
}

/// Canonicalizes the deepest existing ancestor so new files under a symlinked
/// folder are checked where they will really land. Any error other than "does
/// not exist" fails closed.
fn canonical_path_for_containment(path: &str) -> Option<PathBuf> {
    // The real path must resolve symlinks before `..`; lexical normalization can hide traversal.
    let mut candidate = PathBuf::from(path);
    let mut missing_suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        match std::fs::canonicalize(&candidate) {
            Ok(real) => {
                let mut resolved = real;
                for part in missing_suffix.iter().rev() {
                    resolved.push(part);
                }
                return Some(lexically_normalize(&resolved));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        // A dangling symlink exists but does not resolve: where it lands is unknown.
        match std::fs::symlink_metadata(&candidate) {
            Ok(_) => return None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
        let parent = candidate.parent()?.to_path_buf();
        let name = match candidate.components().next_back()? {
            Component::Normal(name) => name.to_os_string(),
            Component::ParentDir => std::ffi::OsString::from(".."),
            Component::CurDir => std::ffi::OsString::from("."),
            _ => return None,
        };
        if parent == candidate {
            return None;
        }
        missing_suffix.push(name);
        candidate = if parent.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            parent
        };
    }
}

fn path_is_within_root(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

fn policy_requires_approval(policy: &AcpRuntimePolicy) -> bool {
    match &policy.approval_policy {
        None => policy.runtime_mode == "approval-required",
        Some(approval) => approval.as_str() != Some("never"),
    }
}

fn is_read_kind(kind: &str) -> bool {
    matches!(kind, "read" | "search" | "think")
}

fn is_mutation_kind(kind: &str) -> bool {
    matches!(kind, "edit" | "delete" | "move")
}

/// `Ok(None)` is an absent sandbox policy; `Err` is one this client cannot read.
fn sandbox_type(policy: &AcpRuntimePolicy) -> Result<Option<&str>, ()> {
    match policy.sandbox_policy.as_ref().and_then(Value::as_object) {
        None => Ok(None),
        Some(sandbox) => match sandbox.get("type") {
            None => Ok(None),
            Some(Value::String(kind)) => Ok(Some(kind)),
            Some(_) => Err(()),
        },
    }
}

/// Reads never ask; an absent sandbox implies read-only in approval-required mode.
fn read_disposition(policy: &AcpRuntimePolicy) -> AcpPermissionDisposition {
    match sandbox_type(policy) {
        Ok(None | Some("readOnly" | "workspaceWrite" | "dangerFullAccess" | "externalSandbox")) => {
            AcpPermissionDisposition::Allow
        }
        _ => AcpPermissionDisposition::Deny,
    }
}

/// True when the change names at least one path and every path is inside
/// `cwd`, a sandbox writable root or one of the thread's other folders.
fn mutation_stays_in_workspace(
    policy: &AcpRuntimePolicy,
    sandbox_writable_roots: Option<&Value>,
    changed_paths: &AcpChangedPaths,
) -> bool {
    let AcpChangedPaths::Known(changed_paths) = changed_paths else {
        return false;
    };
    if changed_paths.is_empty() {
        return false;
    }
    let process_cwd = std::env::current_dir()
        .ok()
        .and_then(|cwd| cwd.to_str().map(str::to_owned));
    let cwd = policy
        .cwd
        .as_deref()
        .filter(|cwd| !cwd.trim().is_empty())
        .and_then(|cwd| resolve_permission_path(cwd, process_cwd.as_deref()));
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(cwd) = &cwd {
        roots.extend(canonical_path_for_containment(cwd));
    }
    let sandbox_roots = sandbox_writable_roots
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    for root in sandbox_roots.chain(policy.extra_roots.iter().map(String::as_str)) {
        if let Some(resolved) = resolve_permission_path(root, cwd.as_deref()) {
            roots.extend(canonical_path_for_containment(&resolved));
        }
    }
    if roots.is_empty() {
        return false;
    }
    changed_paths.iter().all(|changed| {
        resolve_permission_path(changed, cwd.as_deref())
            .and_then(|resolved| canonical_path_for_containment(&resolved))
            .is_some_and(|canonical| {
                roots
                    .iter()
                    .any(|root| path_is_within_root(&canonical, root))
            })
    })
}

fn operation_disposition(
    policy: &AcpRuntimePolicy,
    kind: Option<&str>,
    changed_paths: &AcpChangedPaths,
) -> AcpPermissionDisposition {
    use AcpPermissionDisposition::{Allow, Ask, Deny};
    let kind = kind.unwrap_or("other");
    if is_read_kind(kind) {
        return read_disposition(policy);
    }
    if policy_requires_approval(policy) {
        return Ask;
    }
    match sandbox_type(policy) {
        Ok(Some("readOnly")) => Deny,
        Ok(Some("workspaceWrite")) => {
            let writable_roots = policy
                .sandbox_policy
                .as_ref()
                .and_then(|sandbox| sandbox.get("writableRoots"));
            if is_mutation_kind(kind)
                && mutation_stays_in_workspace(policy, writable_roots, changed_paths)
            {
                Allow
            } else {
                Deny
            }
        }
        Ok(Some("dangerFullAccess" | "externalSandbox")) => Allow,
        Ok(None) => {
            if policy.runtime_mode == "approval-required" {
                return Deny;
            }
            if policy.runtime_mode == "auto-accept-edits" && policy.approval_policy.is_none() {
                // Auto-accept covers file changes in the thread's own folders; the user decides the rest.
                return if is_mutation_kind(kind)
                    && mutation_stays_in_workspace(policy, None, changed_paths)
                {
                    Allow
                } else {
                    Ask
                };
            }
            Allow
        }
        _ => Deny,
    }
}

/// How a `session/request_permission` request is answered without the user, if it can be.
pub fn permission_disposition(
    policy: &AcpRuntimePolicy,
    request: &Value,
) -> AcpPermissionDisposition {
    let tool_call = request.get("toolCall").unwrap_or(&Value::Null);
    operation_disposition(
        policy,
        tool_call.get("kind").and_then(Value::as_str),
        &changed_paths_of_tool_call_value(tool_call),
    )
}

/// MCP tool-call approval elicitations: `None` when the request is not one.
pub fn mcp_tool_approval_elicitation_disposition(
    policy: &AcpRuntimePolicy,
    request: &Value,
    native_request_id: Option<&str>,
) -> Option<AcpPermissionDisposition> {
    let is_form = request.get("mode").and_then(Value::as_str) == Some("form");
    let is_mcp_approval = request
        .pointer("/_meta/codex_approval_kind")
        .and_then(Value::as_str)
        == Some("mcp_tool_call")
        || native_request_id.is_some_and(|id| id.starts_with("mcp_tool_call_approval_"));
    if !is_form || !is_mcp_approval {
        return None;
    }
    // The authenticated MCP endpoint enforces scope; only explicit approval mode needs a prompt.
    Some(if policy_requires_approval(policy) {
        AcpPermissionDisposition::Ask
    } else {
        AcpPermissionDisposition::Allow
    })
}

pub fn client_execute_disposition(policy: &AcpRuntimePolicy) -> AcpPermissionDisposition {
    operation_disposition(policy, Some("execute"), &AcpChangedPaths::Known(Vec::new()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalScope {
    Session,
    Turn,
}

/// ACP cannot link commands to terminals; an approved execute request grants
/// execution for the turn or, when accepted for the session, for the session.
#[derive(Debug, Default)]
pub struct AcpClientPolicyGrants {
    session_execute: bool,
    turn_execute: Option<String>,
}

impl AcpClientPolicyGrants {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_approval(&mut self, tool_kind: &str, scope: ApprovalScope, turn_key: &str) {
        // Other kinds also show as command cards, but approving them must not open terminals.
        if tool_kind != "execute" {
            return;
        }
        match scope {
            ApprovalScope::Session => self.session_execute = true,
            ApprovalScope::Turn => self.turn_execute = Some(turn_key.to_owned()),
        }
    }

    pub fn allows_execute(&self, turn_key: Option<&str>) -> bool {
        self.session_execute || (turn_key.is_some() && self.turn_execute.as_deref() == turn_key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use AcpPermissionDisposition::{Allow, Ask, Deny};

    fn policy(mode: &str, cwd: &Path) -> AcpRuntimePolicy {
        AcpRuntimePolicy {
            runtime_mode: mode.to_owned(),
            cwd: cwd.to_str().map(str::to_owned),
            ..Default::default()
        }
    }

    fn edit(path: &str) -> Value {
        json!({"toolCall": {"toolCallId": "t", "kind": "edit", "locations": [{"path": path}]}})
    }

    #[test]
    fn reads_never_ask_and_unknown_sandbox_denies() {
        let dir = tempfile::tempdir().unwrap();
        let mut policy = policy("approval-required", dir.path());
        let read = json!({"toolCall": {"toolCallId": "t", "kind": "read"}});
        assert_eq!(permission_disposition(&policy, &read), Allow);
        policy.sandbox_policy = Some(json!({"type": "mystery"}));
        assert_eq!(permission_disposition(&policy, &read), Deny);
    }

    #[test]
    fn approval_required_asks_for_mutations() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            permission_disposition(&policy("approval-required", dir.path()), &edit("a.txt")),
            Ask
        );
        let mut never = policy("approval-required", dir.path());
        never.approval_policy = Some(json!("never"));
        assert_eq!(permission_disposition(&never, &edit("a.txt")), Deny);
    }

    #[test]
    fn workspace_write_contains_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let mut policy = policy("full-access", dir.path());
        policy.approval_policy = Some(json!("never"));
        policy.sandbox_policy = Some(json!({"type": "workspaceWrite"}));
        assert_eq!(
            permission_disposition(&policy, &edit("new/file.txt")),
            Allow
        );
        assert_eq!(
            permission_disposition(&policy, &edit("../escape.txt")),
            Deny
        );
        let outside_file = outside.path().join("x.txt");
        assert_eq!(
            permission_disposition(&policy, &edit(outside_file.to_str().unwrap())),
            Deny
        );
        // Unknown paths and non-mutations fail closed.
        assert_eq!(
            permission_disposition(&policy, &json!({"toolCall": {"kind": "edit"}})),
            Deny
        );
        assert_eq!(permission_disposition(&policy, &edit("~/x")), Deny);
        assert_eq!(
            permission_disposition(&policy, &json!({"toolCall": {"kind": "execute"}})),
            Deny
        );
        // A writable root or extra root widens the workspace.
        policy.extra_roots = vec![outside.path().to_str().unwrap().to_owned()];
        assert_eq!(
            permission_disposition(&policy, &edit(outside_file.to_str().unwrap())),
            Allow
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_resolved_before_containment() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("missing-target"),
            dir.path().join("dangling"),
        )
        .unwrap();
        let mut policy = policy("full-access", dir.path());
        policy.approval_policy = Some(json!("never"));
        policy.sandbox_policy = Some(json!({"type": "workspaceWrite"}));
        assert_eq!(permission_disposition(&policy, &edit("link/new.txt")), Deny);
        assert_eq!(permission_disposition(&policy, &edit("dangling")), Deny);
    }

    #[test]
    fn auto_accept_edits_allows_workspace_edits_and_asks_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let policy = policy("auto-accept-edits", dir.path());
        assert_eq!(permission_disposition(&policy, &edit("a.txt")), Allow);
        assert_eq!(permission_disposition(&policy, &edit("/etc/passwd")), Ask);
        assert_eq!(client_execute_disposition(&policy), Ask);
        assert_eq!(
            client_execute_disposition(&self::policy("full-access", dir.path())),
            Allow
        );
    }

    #[test]
    fn changed_paths_reading() {
        let known = changed_paths_of_tool_call_value(&json!({
            "locations": [{"path": "a"}],
            "content": [
                {"type": "content"},
                {"type": "diff", "path": "b", "newText": ""},
                {"type": "diff", "changes": [{"operation": "move", "oldPath": "c", "path": "d"}, {"operation": "copy", "path": "e"}]},
            ],
            "rawInput": {"file_path": "a", "filePath": null},
        }));
        assert_eq!(
            known,
            AcpChangedPaths::Known(["a", "b", "c", "d", "e"].map(String::from).to_vec())
        );
        for unknown in [
            json!({"locations": "x"}),
            json!({"content": [{"type": "image"}]}),
            json!({"content": [{"type": "diff", "changes": [{"operation": "chmod", "path": "a"}]}]}),
            json!({"rawInput": {"path": "file:///x"}}),
            json!({"rawInput": {"path": "a\\b"}}),
            json!({"locations": [{}]}),
        ] {
            assert_eq!(
                changed_paths_of_tool_call_value(&unknown),
                AcpChangedPaths::Unknown,
                "{unknown}"
            );
        }
    }

    #[test]
    fn merge_keeps_unknown_and_bounds() {
        let a = AcpChangedPaths::Known(vec!["a".into()]);
        let b = AcpChangedPaths::Known(vec!["a".into(), "b".into()]);
        assert_eq!(merge_changed_paths(Some(&a), Some(&b)), b);
        assert_eq!(
            merge_changed_paths(Some(&a), Some(&AcpChangedPaths::Unknown)),
            AcpChangedPaths::Unknown
        );
        assert_eq!(
            merge_changed_paths(None, None),
            AcpChangedPaths::Known(vec![])
        );
        let many = AcpChangedPaths::Known((0..256).map(|n| n.to_string()).collect());
        assert_eq!(
            merge_changed_paths(Some(&a), Some(&many)),
            AcpChangedPaths::Unknown
        );
    }

    #[test]
    fn execute_grants() {
        let mut grants = AcpClientPolicyGrants::new();
        grants.record_approval("edit", ApprovalScope::Session, "t1");
        assert!(!grants.allows_execute(Some("t1")));
        grants.record_approval("execute", ApprovalScope::Turn, "t1");
        assert!(grants.allows_execute(Some("t1")));
        assert!(!grants.allows_execute(Some("t2")));
        assert!(!grants.allows_execute(None));
        grants.record_approval("execute", ApprovalScope::Session, "t1");
        assert!(grants.allows_execute(None));
    }

    #[test]
    fn mcp_elicitation_disposition() {
        let dir = tempfile::tempdir().unwrap();
        let request = json!({"mode": "form", "_meta": {"codex_approval_kind": "mcp_tool_call"}});
        assert_eq!(
            mcp_tool_approval_elicitation_disposition(
                &policy("approval-required", dir.path()),
                &request,
                None
            ),
            Some(Ask)
        );
        assert_eq!(
            mcp_tool_approval_elicitation_disposition(
                &policy("full-access", dir.path()),
                &request,
                None
            ),
            Some(Allow)
        );
        assert_eq!(
            mcp_tool_approval_elicitation_disposition(
                &policy("full-access", dir.path()),
                &json!({"mode": "form"}),
                Some("x")
            ),
            None
        );
        assert_eq!(
            mcp_tool_approval_elicitation_disposition(
                &policy("full-access", dir.path()),
                &json!({"mode": "form"}),
                Some("mcp_tool_call_approval_1")
            ),
            Some(Allow)
        );
    }
}
