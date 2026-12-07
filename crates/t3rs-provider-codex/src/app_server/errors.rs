//! Errors raised by the Codex app-server transport and JSON-RPC protocol.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const INVALID_REQUEST: i64 = -32600;
pub const OVERLOADED: i64 = -32001;

/// The `error` member of a JSON-RPC response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProtocolErrorShape {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOperation {
    DecodePayload,
    EncodePayload,
    HandleRequest,
    ReceiveResponse,
}

impl RequestOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DecodePayload => "decode-payload",
            Self::EncodePayload => "encode-payload",
            Self::HandleRequest => "handle-request",
            Self::ReceiveResponse => "receive-response",
        }
    }
}

/// A JSON-RPC error, either received from Codex or produced by a local handler.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{error_message}")]
pub struct RequestError {
    pub code: i64,
    pub error_message: String,
    pub data: Option<Value>,
    pub method: Option<String>,
    pub request_id: Option<String>,
    pub operation: Option<RequestOperation>,
    pub cause: Option<Arc<AppServerError>>,
}

impl RequestError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            error_message: message.into(),
            data: None,
            method: None,
            request_id: None,
            operation: None,
            cause: None,
        }
    }

    pub fn from_protocol_error(error: ProtocolErrorShape, method: &str, request_id: &str) -> Self {
        Self {
            code: error.code,
            error_message: error.message,
            data: error.data,
            method: Some(method.to_owned()),
            request_id: Some(request_id.to_owned()),
            operation: Some(RequestOperation::ReceiveResponse),
            cause: None,
        }
    }

    pub fn from_app_server_error(error: AppServerError, method: &str) -> Self {
        match error {
            AppServerError::Request(error) => error,
            other => Self {
                method: Some(method.to_owned()),
                operation: Some(RequestOperation::HandleRequest),
                cause: Some(Arc::new(other)),
                ..Self::internal_error(format!(
                    "Codex App Server request handler failed for method '{method}'"
                ))
            },
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("Method not found: {method}"))
    }

    pub fn invalid_payload(method: &str, operation: RequestOperation, detail: &str) -> Self {
        Self {
            method: Some(method.to_owned()),
            operation: Some(operation),
            data: Some(Value::String(detail.to_owned())),
            ..Self::new(
                INVALID_PARAMS,
                format!(
                    "Invalid payload for method '{method}' during '{}'",
                    operation.as_str()
                ),
            )
        }
    }

    pub fn internal_error(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }

    pub fn overloaded(message: impl Into<String>) -> Self {
        Self::new(OVERLOADED, message)
    }

    pub fn to_protocol_error(&self) -> ProtocolErrorShape {
        ProtocolErrorShape {
            code: self.code,
            message: self.error_message.clone(),
            data: self.data.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseOperation {
    EncodeWireMessage,
    DecodeWireMessage,
    RouteWireMessage,
    DecodeNotificationPayload,
    DecodeRequestPayload,
    DecodeResponsePayload,
}

impl ParseOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EncodeWireMessage => "encode-wire-message",
            Self::DecodeWireMessage => "decode-wire-message",
            Self::RouteWireMessage => "route-wire-message",
            Self::DecodeNotificationPayload => "decode-notification-payload",
            Self::DecodeRequestPayload => "decode-request-payload",
            Self::DecodeResponsePayload => "decode-response-payload",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportOperation {
    ReadInputStream,
    WriteOutputStream,
    ReadProcessExitStatus,
}

impl TransportOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadInputStream => "read-input-stream",
            Self::WriteOutputStream => "write-output-stream",
            Self::ReadProcessExitStatus => "read-process-exit-status",
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub struct ProtocolParseError {
    pub operation: ParseOperation,
    pub method: Option<String>,
    pub request_id: Option<String>,
    /// JSON kind of an unroutable message (`null`, `array`, `object`, ...).
    pub payload_kind: Option<&'static str>,
    /// Which of `id`, `method`, `params`, `result`, `error` an unroutable object carried.
    pub present_fields: Vec<&'static str>,
    pub detail: Option<String>,
}

impl std::fmt::Display for ProtocolParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Codex App Server protocol operation '{}' failed",
            self.operation.as_str()
        )?;
        if let Some(method) = &self.method {
            write!(f, " for method '{method}'")?;
        }
        f.write_str(".")
    }
}

const PROTOCOL_MESSAGE_FIELDS: [&str; 5] = ["id", "method", "params", "result", "error"];

pub(crate) fn payload_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Array(_) => "array",
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Object(_) => "object",
    }
}

impl ProtocolParseError {
    pub fn new(operation: ParseOperation) -> Self {
        Self {
            operation,
            method: None,
            request_id: None,
            payload_kind: None,
            present_fields: Vec::new(),
            detail: None,
        }
    }

    pub fn from_serde(
        operation: ParseOperation,
        cause: &serde_json::Error,
        method: Option<&str>,
        request_id: Option<&str>,
    ) -> Self {
        Self {
            method: method.map(str::to_owned),
            request_id: request_id.map(str::to_owned),
            detail: Some(cause.to_string()),
            ..Self::new(operation)
        }
    }

    pub fn from_unroutable_message(message: &Value) -> Self {
        let mut error = Self::new(ParseOperation::RouteWireMessage);
        error.payload_kind = Some(payload_kind(message));
        let Value::Object(object) = message else {
            return error;
        };
        error.present_fields = PROTOCOL_MESSAGE_FIELDS
            .into_iter()
            .filter(|field| object.contains_key(*field))
            .collect();
        error.method = object
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        error.request_id = match object.get("id") {
            Some(Value::String(id)) => Some(id.clone()),
            Some(Value::Number(id)) => Some(id.to_string()),
            _ => None,
        };
        error
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum AppServerError {
    #[error("{}", spawn_message(.command.as_deref()))]
    Spawn {
        command: Option<String>,
        cause: String,
    },
    #[error("{}", exited_message(*.code, .stderr.as_deref()))]
    ProcessExited {
        code: Option<i32>,
        pid: Option<u32>,
        stderr: Option<String>,
    },
    #[error(transparent)]
    ProtocolParse(#[from] ProtocolParseError),
    #[error("Codex App Server transport operation '{}' failed.", .operation.as_str())]
    Transport {
        operation: TransportOperation,
        pid: Option<u32>,
        cause: String,
    },
    #[error(transparent)]
    Request(#[from] RequestError),
    #[error("Codex App Server input stream ended")]
    InputStreamEnded,
}

fn spawn_message(command: Option<&str>) -> String {
    match command {
        Some(command) if !command.is_empty() => {
            format!("Failed to spawn Codex App Server process for command: {command}")
        }
        _ => "Failed to spawn Codex App Server process".to_owned(),
    }
}

fn exited_message(code: Option<i32>, stderr: Option<&str>) -> String {
    let base = match code {
        Some(code) => format!("Codex App Server process exited with code {code}"),
        None => "Codex App Server process exited".to_owned(),
    };
    match stderr {
        Some(stderr) if !stderr.is_empty() => format!("{base}: {stderr}"),
        _ => base,
    }
}

impl AppServerError {
    pub fn as_request_error(&self) -> Option<&RequestError> {
        match self {
            Self::Request(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_match_upstream() {
        assert_eq!(
            AppServerError::ProcessExited {
                code: Some(2),
                pid: None,
                stderr: Some("boom".into())
            }
            .to_string(),
            "Codex App Server process exited with code 2: boom"
        );
        assert_eq!(
            RequestError::method_not_found("x/y").to_string(),
            "Method not found: x/y"
        );
        assert_eq!(
            RequestError::invalid_payload("a", RequestOperation::DecodePayload, "d").error_message,
            "Invalid payload for method 'a' during 'decode-payload'"
        );
    }

    #[test]
    fn unroutable_message_diagnostics() {
        let error = ProtocolParseError::from_unroutable_message(&json!({"id": 4, "params": {}}));
        assert_eq!(error.payload_kind, Some("object"));
        assert_eq!(error.present_fields, vec!["id", "params"]);
        assert_eq!(error.request_id.as_deref(), Some("4"));
        let error = ProtocolParseError::from_unroutable_message(&json!([1]));
        assert_eq!(error.payload_kind, Some("array"));
        assert!(error.present_fields.is_empty());
    }

    #[test]
    fn handler_errors_become_internal_errors() {
        let error = RequestError::from_app_server_error(AppServerError::InputStreamEnded, "m");
        assert_eq!(error.code, INTERNAL_ERROR);
        assert_eq!(
            error.error_message,
            "Codex App Server request handler failed for method 'm'"
        );
    }
}
