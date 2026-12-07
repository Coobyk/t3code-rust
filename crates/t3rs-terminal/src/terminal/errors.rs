//! Terminal failures. Messages and `_tag` names match the upstream wire errors.

use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryOperation {
    Read,
    Truncate,
    Migrate,
}

impl HistoryOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Truncate => "truncate",
            Self::Migrate => "migrate",
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TerminalError {
    #[error(
        "Terminal folder does not exist: {cwd}. Restore the folder at this path before retrying."
    )]
    CwdNotFound { cwd: String },
    #[error("Terminal cwd is not a directory: {cwd}")]
    CwdNotDirectory { cwd: String },
    #[error("Failed to access terminal cwd: {cwd}")]
    CwdStat { cwd: String, cause: String },
    #[error("Failed to {} terminal history for thread: {thread_id}, terminal: {terminal_id}", operation.as_str())]
    History {
        operation: HistoryOperation,
        thread_id: String,
        terminal_id: String,
        cause: String,
    },
    #[error("Unknown terminal thread: {thread_id}, terminal: {terminal_id}")]
    SessionLookup {
        thread_id: String,
        terminal_id: String,
    },
    #[error("Provider instance is not available: {provider_instance_id}")]
    ProviderInstanceNotFound { provider_instance_id: String },
    #[error(
        "Could not prepare the terminal environment for provider instance: {provider_instance_id}"
    )]
    ProviderEnvironment {
        provider_instance_id: String,
        cause: String,
    },
    #[error("Terminal is not running for thread: {thread_id}, terminal: {terminal_id}")]
    NotRunning {
        thread_id: String,
        terminal_id: String,
    },
    #[error("TerminalProcessChangedError")]
    ProcessChanged,
    #[error("Failed to write to terminal for thread: {thread_id}, terminal: {terminal_id}, PID: {terminal_pid}")]
    Write {
        thread_id: String,
        terminal_id: String,
        terminal_pid: u32,
        cause: String,
    },
    #[error("Failed to resize terminal for thread: {thread_id}, terminal: {terminal_id}, PID: {terminal_pid} to {cols}x{rows}")]
    Resize {
        thread_id: String,
        terminal_id: String,
        terminal_pid: u32,
        cols: u16,
        rows: u16,
        cause: String,
    },
}

impl TerminalError {
    pub fn tag(&self) -> &'static str {
        match self {
            Self::CwdNotFound { .. } => "TerminalCwdNotFoundError",
            Self::CwdNotDirectory { .. } => "TerminalCwdNotDirectoryError",
            Self::CwdStat { .. } => "TerminalCwdStatError",
            Self::History { .. } => "TerminalHistoryError",
            Self::SessionLookup { .. } => "TerminalSessionLookupError",
            Self::ProviderInstanceNotFound { .. } => "TerminalProviderInstanceNotFoundError",
            Self::ProviderEnvironment { .. } => "TerminalProviderEnvironmentError",
            Self::NotRunning { .. } => "TerminalNotRunningError",
            Self::ProcessChanged => "TerminalProcessChangedError",
            Self::Write { .. } => "TerminalWriteError",
            Self::Resize { .. } => "TerminalResizeError",
        }
    }

    /// The upstream wire encoding (`_tag` plus the error's fields).
    pub fn to_wire(&self) -> Value {
        let tag = self.tag();
        match self {
            Self::CwdNotFound { cwd } | Self::CwdNotDirectory { cwd } => {
                json!({ "_tag": tag, "cwd": cwd })
            }
            Self::CwdStat { cwd, cause } => json!({ "_tag": tag, "cwd": cwd, "cause": cause }),
            Self::History {
                operation,
                thread_id,
                terminal_id,
                cause,
            } => json!({
                "_tag": tag, "operation": operation.as_str(),
                "threadId": thread_id, "terminalId": terminal_id, "cause": cause,
            }),
            Self::SessionLookup {
                thread_id,
                terminal_id,
            }
            | Self::NotRunning {
                thread_id,
                terminal_id,
            } => {
                json!({ "_tag": tag, "threadId": thread_id, "terminalId": terminal_id })
            }
            Self::ProviderInstanceNotFound {
                provider_instance_id,
            } => {
                json!({ "_tag": tag, "providerInstanceId": provider_instance_id })
            }
            Self::ProviderEnvironment {
                provider_instance_id,
                cause,
            } => {
                json!({ "_tag": tag, "providerInstanceId": provider_instance_id, "cause": cause })
            }
            Self::ProcessChanged => json!({ "_tag": tag }),
            Self::Write {
                thread_id,
                terminal_id,
                terminal_pid,
                cause,
            } => json!({
                "_tag": tag, "threadId": thread_id, "terminalId": terminal_id,
                "terminalPid": terminal_pid, "cause": cause,
            }),
            Self::Resize {
                thread_id,
                terminal_id,
                terminal_pid,
                cols,
                rows,
                cause,
            } => json!({
                "_tag": tag, "threadId": thread_id, "terminalId": terminal_id,
                "terminalPid": terminal_pid, "cols": cols, "rows": rows, "cause": cause,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_errors_decode_as_contract_errors() {
        let errors = [
            TerminalError::CwdNotFound { cwd: "/x".into() },
            TerminalError::CwdStat {
                cwd: "/x".into(),
                cause: "EACCES".into(),
            },
            TerminalError::History {
                operation: HistoryOperation::Migrate,
                thread_id: "t".into(),
                terminal_id: "term-1".into(),
                cause: "io".into(),
            },
            TerminalError::NotRunning {
                thread_id: "t".into(),
                terminal_id: "term-1".into(),
            },
            TerminalError::ProcessChanged,
            TerminalError::Write {
                thread_id: "t".into(),
                terminal_id: "term-1".into(),
                terminal_pid: 7,
                cause: "EIO".into(),
            },
            TerminalError::Resize {
                thread_id: "t".into(),
                terminal_id: "term-1".into(),
                terminal_pid: 7,
                cols: 80,
                rows: 24,
                cause: "EIO".into(),
            },
        ];
        for error in errors {
            let decoded: Result<t3rs_contracts::TerminalError, _> =
                serde_json::from_value(error.to_wire());
            assert!(decoded.is_ok(), "{error:?}: {decoded:?}");
        }
        assert_eq!(
            TerminalError::Resize {
                thread_id: "t".into(),
                terminal_id: "a".into(),
                terminal_pid: 7,
                cols: 80,
                rows: 24,
                cause: String::new()
            }
            .to_string(),
            "Failed to resize terminal for thread: t, terminal: a, PID: 7 to 80x24"
        );
    }
}
