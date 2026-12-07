//! Errors raised by the Claude query runner and session runtime.

use thiserror::Error;

/// Claude Code's refusal of bypassPermissions as root, which it explains only on stderr.
pub const CLAUDE_ROOT_REFUSAL: &str =
    "--dangerously-skip-permissions cannot be used with root/sudo privileges for security reasons";

/// The query exited before the turn attached, so the prompt was never offered.
pub const CLAUDE_QUERY_ENDED_BEFORE_TURN_DETAIL: &str =
    "Claude provider query ended before the turn could start.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupPhase {
    Initialize,
    SetMcpServers,
}

/// Every message here is curated: none carries Claude's stderr or request payloads.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClaudeError {
    #[error("Claude Agent SDK query failed.")]
    Query { method: String, detail: String },
    #[error("Claude Code exited before it started: {CLAUDE_ROOT_REFUSAL}")]
    RootRefusal,
    #[error("Claude Code could not find this conversation to resume. Send the message again to continue in a new Claude session with this thread's history.")]
    ConversationNotFound,
    #[error("{status} before it started. {guidance}")]
    StartupExit {
        status: String,
        guidance: String,
        code: String,
    },
    #[error("{}", match .phase {
        StartupPhase::Initialize => "Claude timed out while starting up. Retry the turn; if it keeps failing, check Claude and the server logs.",
        StartupPhase::SetMcpServers => "Claude timed out while registering its MCP tools. Retry the turn; if it keeps failing, check Claude and the server logs.",
    })]
    McpRegistrationTimeout { phase: StartupPhase },
    #[error("Claude is still running background agents or commands, and this model or setting change would end them. Wait for them to finish, or press Stop, then send the message again.")]
    BackgroundWorkBlocksQueryReplacement,
    #[error("Claude could not read the --append-system-prompt-file launch argument at {path}. Fix the path in the Claude launch arguments, then send the message again.")]
    AppendSystemPromptFile { path: String },
    #[error("The {flag} launch argument has no {}. Add it after the flag in the Claude launch arguments, then send the message again.", if *.flag == "--append-system-prompt" { "text" } else { "file path" })]
    AppendSystemPromptMissingValue { flag: &'static str },
    #[error("Claude could not read the --settings launch argument{} as a JSON object. Fix it in the Claude launch arguments, then send the message again.", .path.as_ref().map(|path| format!(" at {path}")).unwrap_or_default())]
    SettingsLaunchArg { path: Option<String> },
    #[error("The Claude session has stopped.")]
    SessionStopped,
    #[error("The provider thread already has a running turn.")]
    ThreadInUse,
    #[error("No turn is running on this Claude session.")]
    NoActiveTurn,
    #[error("Claude did not confirm the interrupt in time.")]
    InterruptTimeout,
    #[error("Claude declined the steering message.")]
    SteerDeclined,
    #[error("The runtime request is no longer pending.")]
    RuntimeRequestNotPending,
    #[error("Claude sent a frame the adapter could not read.")]
    Protocol { detail: String },
}

impl ClaudeError {
    pub fn query(method: &str, detail: impl Into<String>) -> Self {
        Self::Query {
            method: method.to_owned(),
            detail: detail.into(),
        }
    }

    /// The failure code recorded with a turn that ends on this error.
    pub fn code(&self) -> &str {
        match self {
            Self::StartupExit { code, .. } => code,
            Self::RootRefusal => "claude_root_refusal",
            Self::ConversationNotFound => "claude_conversation_not_found",
            Self::McpRegistrationTimeout { .. } => "claude_mcp_registration_timeout",
            Self::InterruptTimeout => "interrupt_timeout",
            Self::Protocol { .. } => "protocol_error",
            _ => "claude_query_error",
        }
    }
}

/// macOS privacy protection refuses a CLI the project folder with EPERM.
pub fn process_exit_guidance(stderr: &str) -> &'static str {
    if stderr.contains("Operation not permitted")
        || stderr
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .any(|word| word == "EPERM")
    {
        "It was denied access to a file or folder (EPERM). On macOS, allow T3 Code under System Settings > Privacy & Security > Files and Folders, or move the project out of a protected folder."
    } else {
        "Check the server logs for the provider's output, then retry the turn."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_curated() {
        assert_eq!(
            ClaudeError::query("setModel", "secret stderr").to_string(),
            "Claude Agent SDK query failed."
        );
        assert!(ClaudeError::SettingsLaunchArg {
            path: Some("/x.json".into())
        }
        .to_string()
        .contains("launch argument at /x.json as a JSON object"));
        assert!(ClaudeError::AppendSystemPromptMissingValue {
            flag: "--append-system-prompt-file"
        }
        .to_string()
        .contains("has no file path"));
        assert!(process_exit_guidance("open: EPERM").contains("macOS"));
        assert!(process_exit_guidance("segfault").starts_with("Check the server logs"));
    }
}
