//! Prompts, request kinds and wire responses for Codex approval requests.

use std::collections::BTreeMap;

use serde_json::{json, Value};
use t3rs_contracts::{ProviderApprovalDecision, ProviderRequestKind};

use crate::schema::{
    ApprovalDecisionResponse, CommandExecutionRequestApprovalParams, FileSystemPath,
    FileSystemSpecialPath, PermissionsRequestApprovalResponse, RequestPermissionProfile,
    ReviewDecisionResponse, ToolRequestUserInputAnswer, ToolRequestUserInputResponse,
};

pub fn command_approval_prompt(params: &CommandExecutionRequestApprovalParams) -> Option<String> {
    let non_blank = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
    let lines: Vec<String> = [
        non_blank(&params.command),
        non_blank(&params.cwd).map(|cwd| format!("cwd {cwd}")),
        params
            .network_approval_context
            .as_ref()
            .map(|network| format!("network {} {}", network.protocol, network.host)),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn file_system_path_label(path: &FileSystemPath) -> String {
    let with_subpath = |label: &str, subpath: &Option<String>| match subpath {
        Some(subpath) if !subpath.is_empty() => format!("{label}/{subpath}"),
        _ => label.to_owned(),
    };
    match path {
        FileSystemPath::Path { path } => path.clone(),
        FileSystemPath::GlobPattern { pattern } => pattern.clone(),
        FileSystemPath::Special { value } => match value {
            FileSystemSpecialPath::Root => "/ (entire filesystem)".to_owned(),
            FileSystemSpecialPath::SlashTmp => "/tmp".to_owned(),
            FileSystemSpecialPath::Tmpdir => "temporary directory".to_owned(),
            FileSystemSpecialPath::Minimal => "minimal system paths".to_owned(),
            FileSystemSpecialPath::ProjectRoots { subpath } => {
                with_subpath("project roots", subpath)
            }
            FileSystemSpecialPath::Unknown { path, subpath } => {
                let parts: Vec<&str> = [path.as_deref(), subpath.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|part| !part.is_empty())
                    .collect();
                if parts.is_empty() {
                    "unknown path".to_owned()
                } else {
                    parts.join("/")
                }
            }
        },
    }
}

pub fn permissions_approval_prompt(permissions: &RequestPermissionProfile) -> Option<String> {
    // Codex may list a path both in the legacy `read`/`write` lists and in `entries`.
    let mut lines: Vec<String> = Vec::new();
    let mut add = |line: String| {
        if !lines.contains(&line) {
            lines.push(line);
        }
    };
    if let Some(file_system) = &permissions.file_system {
        for path in file_system.read.iter().flatten() {
            add(format!("read {path}"));
        }
        for path in file_system.write.iter().flatten() {
            add(format!("write {path}"));
        }
        for entry in file_system.entries.iter().flatten() {
            add(format!(
                "{} {}",
                entry.access,
                file_system_path_label(&entry.path)
            ));
        }
    }
    if permissions
        .network
        .as_ref()
        .and_then(|network| network.enabled)
        == Some(true)
    {
        add("network".to_owned());
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

pub fn request_kind_from_permissions(
    permissions: &RequestPermissionProfile,
) -> ProviderRequestKind {
    // Codex leaves the legacy `read`/`write` lists out when a path is a glob or
    // special path, and is replacing them with `entries`.
    let requests = |access: &str| {
        let Some(file_system) = &permissions.file_system else {
            return false;
        };
        let legacy = if access == "read" {
            &file_system.read
        } else {
            &file_system.write
        };
        legacy.as_ref().is_some_and(|paths| !paths.is_empty())
            || file_system
                .entries
                .iter()
                .flatten()
                .any(|entry| entry.access == access)
    };
    if requests("write") {
        ProviderRequestKind::FileChange
    } else if requests("read") {
        ProviderRequestKind::FileRead
    } else {
        ProviderRequestKind::Command
    }
}

/// Command and file-change approvals. Codex has no "always" scope here.
pub fn approval_response(decision: &ProviderApprovalDecision) -> ApprovalDecisionResponse {
    let decision = match decision {
        ProviderApprovalDecision::AcceptAlways => "acceptForSession",
        other => other.as_str(),
    };
    ApprovalDecisionResponse {
        decision: decision.to_owned(),
    }
}

pub fn legacy_review_response(decision: &ProviderApprovalDecision) -> ReviewDecisionResponse {
    let decision = match decision {
        ProviderApprovalDecision::Accept => json!("approved"),
        ProviderApprovalDecision::AcceptForSession | ProviderApprovalDecision::AcceptAlways => {
            json!("approved_for_session")
        }
        ProviderApprovalDecision::Decline => {
            json!({ "denied": { "rejection": "User declined the request." } })
        }
        _ => json!("abort"),
    };
    ReviewDecisionResponse { decision }
}

pub fn permissions_response(
    decision: &ProviderApprovalDecision,
    permissions: RequestPermissionProfile,
) -> PermissionsRequestApprovalResponse {
    match decision {
        ProviderApprovalDecision::Accept => PermissionsRequestApprovalResponse {
            permissions,
            scope: "turn".to_owned(),
        },
        ProviderApprovalDecision::AcceptForSession => PermissionsRequestApprovalResponse {
            permissions,
            scope: "session".to_owned(),
        },
        _ => PermissionsRequestApprovalResponse {
            permissions: RequestPermissionProfile::default(),
            scope: "turn".to_owned(),
        },
    }
}

fn answer_value_to_strings(value: &Value) -> Vec<String> {
    let scalar = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    match value {
        Value::Array(items) => items.iter().map(scalar).collect(),
        Value::Null => Vec::new(),
        other => vec![scalar(other)],
    }
}

/// Answers keyed by Codex's question ids; unknown ids are dropped.
pub fn user_input_response(
    answers: &BTreeMap<String, Value>,
    native_question_ids: &[String],
) -> ToolRequestUserInputResponse {
    ToolRequestUserInputResponse {
        answers: answers
            .iter()
            .filter(|(id, _)| native_question_ids.contains(id))
            .map(|(id, value)| {
                (
                    id.clone(),
                    ToolRequestUserInputAnswer {
                        answers: answer_value_to_strings(value),
                    },
                )
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_and_kinds() {
        let params: CommandExecutionRequestApprovalParams = serde_json::from_value(json!({
            "threadId": "t", "turnId": "u", "itemId": "i", "command": "curl x", "cwd": " ",
            "networkApprovalContext": {"host": "example.com", "protocol": "https"}
        }))
        .unwrap();
        assert_eq!(
            command_approval_prompt(&params).as_deref(),
            Some("curl x\nnetwork https example.com")
        );
        let permissions: RequestPermissionProfile = serde_json::from_value(json!({
            "fileSystem": {
                "read": ["/a"],
                "entries": [
                    {"access": "read", "path": {"type": "path", "path": "/a"}},
                    {"access": "write", "path": {"type": "special", "value": {"kind": "slash_tmp"}}}
                ]
            },
            "network": {"enabled": true}
        }))
        .unwrap();
        assert_eq!(
            permissions_approval_prompt(&permissions).as_deref(),
            Some("read /a\nwrite /tmp\nnetwork")
        );
        assert_eq!(
            request_kind_from_permissions(&permissions),
            ProviderRequestKind::FileChange
        );
        assert_eq!(
            request_kind_from_permissions(&RequestPermissionProfile::default()),
            ProviderRequestKind::Command
        );
    }

    #[test]
    fn responses() {
        assert_eq!(
            approval_response(&ProviderApprovalDecision::AcceptAlways).decision,
            "acceptForSession"
        );
        assert_eq!(
            approval_response(&ProviderApprovalDecision::Cancel).decision,
            "cancel"
        );
        assert_eq!(
            legacy_review_response(&ProviderApprovalDecision::Decline).decision["denied"]
                ["rejection"],
            "User declined the request."
        );
        let granted = RequestPermissionProfile {
            network: Some(crate::schema::AdditionalNetworkPermissions {
                enabled: Some(true),
            }),
            ..Default::default()
        };
        let always = permissions_response(&ProviderApprovalDecision::AcceptAlways, granted.clone());
        assert_eq!(always.permissions, RequestPermissionProfile::default());
        let session =
            permissions_response(&ProviderApprovalDecision::AcceptForSession, granted.clone());
        assert_eq!(
            (session.permissions, session.scope.as_str()),
            (granted, "session")
        );

        let answers = BTreeMap::from([
            ("q1".to_owned(), json!(["a", 2])),
            ("q2".to_owned(), json!(true)),
            ("stale".to_owned(), json!("x")),
        ]);
        let response = user_input_response(&answers, &["q1".to_owned(), "q2".to_owned()]);
        assert_eq!(response.answers["q1"].answers, ["a", "2"]);
        assert_eq!(response.answers["q2"].answers, ["true"]);
        assert!(!response.answers.contains_key("stale"));
    }
}
