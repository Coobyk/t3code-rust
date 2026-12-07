//! How T3 Code runtime modes map onto Codex approval and sandbox settings.

use serde_json::{json, Value};
use t3rs_contracts::RuntimeMode;

#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeModeDefaults {
    pub approval_policy: Value,
    /// `user` or `auto_review`.
    pub approvals_reviewer: &'static str,
    /// The `turn/start` form (`{"type": "workspaceWrite"}`).
    pub sandbox_policy: Value,
    /// The `thread/start` form (`workspace-write`).
    pub sandbox_mode: &'static str,
}

pub fn codex_runtime_mode_defaults(runtime_mode: &RuntimeMode) -> RuntimeModeDefaults {
    match runtime_mode {
        RuntimeMode::AutoAcceptEdits => RuntimeModeDefaults {
            approval_policy: json!("on-request"),
            approvals_reviewer: "user",
            sandbox_policy: json!({ "type": "workspaceWrite" }),
            sandbox_mode: "workspace-write",
        },
        RuntimeMode::Auto => RuntimeModeDefaults {
            approval_policy: json!("on-request"),
            approvals_reviewer: "auto_review",
            sandbox_policy: json!({ "type": "workspaceWrite" }),
            sandbox_mode: "workspace-write",
        },
        RuntimeMode::FullAccess => RuntimeModeDefaults {
            // `never` also rejects browser and app access prompts before the client sees them.
            approval_policy: json!({
                "granular": {
                    "mcp_elicitations": true,
                    "request_permissions": false,
                    "rules": false,
                    "sandbox_approval": false,
                    "skill_approval": false,
                }
            }),
            approvals_reviewer: "user",
            sandbox_policy: json!({ "type": "dangerFullAccess" }),
            sandbox_mode: "danger-full-access",
        },
        // An unknown mode gets the most restrictive settings.
        _ => RuntimeModeDefaults {
            approval_policy: json!("untrusted"),
            approvals_reviewer: "user",
            sandbox_policy: json!({ "type": "readOnly" }),
            sandbox_mode: "read-only",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_map_to_codex_settings() {
        let ask = codex_runtime_mode_defaults(&RuntimeMode::ApprovalRequired);
        assert_eq!(ask.approval_policy, json!("untrusted"));
        assert_eq!(ask.sandbox_mode, "read-only");
        let auto = codex_runtime_mode_defaults(&RuntimeMode::Auto);
        assert_eq!(auto.approvals_reviewer, "auto_review");
        let full = codex_runtime_mode_defaults(&RuntimeMode::FullAccess);
        assert_eq!(full.approval_policy["granular"]["mcp_elicitations"], true);
        assert_eq!(full.sandbox_policy, json!({ "type": "dangerFullAccess" }));
    }
}
