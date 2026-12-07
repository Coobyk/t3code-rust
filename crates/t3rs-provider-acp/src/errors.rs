//! ACP error taxonomy and JSON-RPC error conversion.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// JSON-RPC request identifier: a string or a number.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(serde_json::Number),
    String(String),
}

impl RequestId {
    pub fn from_value(value: &Value) -> Option<Self> {
        match value {
            Value::Number(number) => Some(Self::Number(number.clone())),
            Value::String(text) => Some(Self::String(text.clone())),
            _ => None,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Number(number) => Value::Number(number.clone()),
            Self::String(text) => Value::String(text.clone()),
        }
    }

    /// Collision-free identity: `1` and `"1"` are different requests, and a
    /// string that looks like an encoded identity is escaped.
    pub fn identity(&self) -> String {
        const PREFIX: &str = "$t3:jsonrpc:";
        match self {
            Self::Number(number) => format!("{PREFIX}number:{number}"),
            Self::String(text) if text.starts_with(PREFIX) => format!("{PREFIX}string:{text}"),
            Self::String(text) => text.clone(),
        }
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(number) => write!(f, "{number}"),
            Self::String(text) => f.write_str(text),
        }
    }
}

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
pub const AUTH_REQUIRED: i64 = -32000;
pub const RESOURCE_NOT_FOUND: i64 = -32002;

/// A JSON-RPC error object, received from or sent to the peer.
#[derive(Debug, Clone, PartialEq)]
pub struct AcpRequestError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
    /// Method of the request that failed, when known. Never sent on the wire.
    pub method: Option<String>,
}

impl AcpRequestError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
            method: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn parse_error(message: Option<&str>) -> Self {
        Self::new(PARSE_ERROR, message.unwrap_or("Parse error"))
    }

    pub fn invalid_request(message: Option<&str>) -> Self {
        Self::new(INVALID_REQUEST, message.unwrap_or("Invalid request"))
    }

    pub fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("Method not found: {method}"))
    }

    pub fn invalid_params(message: Option<&str>) -> Self {
        Self::new(INVALID_PARAMS, message.unwrap_or("Invalid params"))
    }

    pub fn internal_error(message: Option<&str>) -> Self {
        Self::new(INTERNAL_ERROR, message.unwrap_or("Internal error"))
    }

    pub fn auth_required(message: Option<&str>) -> Self {
        Self::new(AUTH_REQUIRED, message.unwrap_or("Authentication required"))
    }

    pub fn resource_not_found(message: Option<&str>) -> Self {
        Self::new(RESOURCE_NOT_FOUND, message.unwrap_or("Resource not found"))
    }

    /// Decodes a wire error object; a malformed one becomes an internal error
    /// that keeps the original value as data.
    pub fn from_wire(value: &Value) -> Self {
        let code = value.get("code").and_then(Value::as_i64);
        let message = value.get("message").and_then(Value::as_str);
        match (code, message) {
            (Some(code), Some(message)) => Self {
                code,
                message: message.to_owned(),
                data: value.get("data").cloned(),
                method: None,
            },
            _ => Self {
                code: INTERNAL_ERROR,
                message: "Malformed JSON-RPC error".to_owned(),
                data: Some(value.clone()),
                method: None,
            },
        }
    }

    pub fn to_wire(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }
}

/// Every way an ACP connection or request can fail.
#[derive(Debug, Clone, thiserror::Error)]
pub enum AcpError {
    #[error("Failed to spawn ACP process{}: {cause}", command.as_ref().map(|c| format!(" '{c}'")).unwrap_or_default())]
    Spawn {
        command: Option<String>,
        cause: String,
    },
    #[error("{}", process_exited_message(*code, signal.as_deref(), stderr.as_deref()))]
    ProcessExited {
        code: Option<i32>,
        signal: Option<String>,
        pid: Option<u32>,
        stderr: Option<String>,
    },
    #[error("Failed to parse ACP protocol message: {detail}")]
    ProtocolParse { detail: String },
    #[error("{detail}")]
    Transport {
        operation: Option<String>,
        method: Option<String>,
        detail: String,
    },
    #[error("ACP input stream ended")]
    InputStreamEnded,
    #[error("{}", .0.message)]
    Request(AcpRequestError),
}

fn process_exited_message(code: Option<i32>, signal: Option<&str>, stderr: Option<&str>) -> String {
    let base = match (code, signal) {
        (Some(code), _) => format!("ACP process exited with code {code}"),
        (None, Some(signal)) => format!("ACP process exited from signal {signal}"),
        (None, None) => "ACP process exited".to_owned(),
    };
    match stderr.map(str::trim).filter(|text| !text.is_empty()) {
        Some(stderr) => format!("{base}: {stderr}"),
        None => base,
    }
}

impl AcpError {
    pub fn transport(detail: impl Into<String>) -> Self {
        Self::Transport {
            operation: None,
            method: None,
            detail: detail.into(),
        }
    }

    pub fn call_rpc(method: &str, detail: impl Into<String>) -> Self {
        Self::Transport {
            operation: Some("call-rpc".to_owned()),
            method: Some(method.to_owned()),
            detail: detail.into(),
        }
    }

    pub fn request(code: i64, message: impl Into<String>) -> Self {
        Self::Request(AcpRequestError::new(code, message))
    }

    pub fn as_request(&self) -> Option<&AcpRequestError> {
        match self {
            Self::Request(error) => Some(error),
            _ => None,
        }
    }

    pub fn is_auth_required(&self) -> bool {
        self.as_request()
            .is_some_and(|error| error.code == AUTH_REQUIRED)
    }

    pub fn is_method_not_found(&self) -> bool {
        self.as_request()
            .is_some_and(|error| error.code == METHOD_NOT_FOUND)
    }

    /// The error a handler failure is reported as to the peer. Only request
    /// errors keep their code; everything else is an internal error without
    /// local detail.
    pub fn to_request_error(&self) -> AcpRequestError {
        match self {
            Self::Request(error) => error.clone(),
            _ => AcpRequestError::internal_error(None),
        }
    }
}

impl From<AcpRequestError> for AcpError {
    fn from(error: AcpRequestError) -> Self {
        Self::Request(error)
    }
}

pub type AcpResult<T> = Result<T, AcpError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_identity_separates_numbers_and_strings() {
        let number = RequestId::Number(1.into());
        let string = RequestId::String("1".into());
        assert_eq!(number.identity(), "$t3:jsonrpc:number:1");
        assert_eq!(string.identity(), "1");
        let spoof = RequestId::String("$t3:jsonrpc:number:1".into());
        assert_eq!(spoof.identity(), "$t3:jsonrpc:string:$t3:jsonrpc:number:1");
    }

    #[test]
    fn wire_round_trip_and_malformed() {
        let error = AcpRequestError::method_not_found("x/y").with_data(json!({"a": 1}));
        assert_eq!(AcpRequestError::from_wire(&error.to_wire()), error);
        let malformed = AcpRequestError::from_wire(&json!("boom"));
        assert_eq!(malformed.code, INTERNAL_ERROR);
        assert_eq!(malformed.data, Some(json!("boom")));
    }

    #[test]
    fn non_request_errors_do_not_leak() {
        let error = AcpError::transport("secret path /home/me");
        assert_eq!(error.to_request_error().message, "Internal error");
    }
}
