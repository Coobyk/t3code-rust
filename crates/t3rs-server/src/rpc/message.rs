//! Wire envelopes of the websocket RPC protocol.
//!
//! The upstream server speaks the Effect RPC JSON protocol; clients decode
//! these exact shapes, so field names and tags are part of the contract.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A request id as sent by the client: a JSON string or number.
///
/// Ids are compared by their string form, as upstream keys its per-request
/// maps by `String(id)`; the original JSON form is echoed back.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(serde_json::Number),
    String(String),
}

impl RequestId {
    pub fn key(&self) -> String {
        match self {
            Self::Number(n) => n.to_string(),
            Self::String(s) => s.clone(),
        }
    }
}

impl PartialEq for RequestId {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}
impl Eq for RequestId {}
impl std::hash::Hash for RequestId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key().hash(state)
    }
}

impl From<&str> for RequestId {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}
impl From<u64> for RequestId {
    fn from(value: u64) -> Self {
        Self::Number(value.into())
    }
}

/// A decoded client request envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub id: RequestId,
    pub tag: String,
    pub payload: Value,
    pub headers: Vec<(String, String)>,
    /// No reply of any kind is sent.
    pub is_notification: bool,
    /// The call is acknowledged with a void success once started; its
    /// result is discarded.
    pub discard: bool,
}

/// Messages a client may send.
#[derive(Debug, Clone, PartialEq)]
pub enum FromClient {
    Request(Request),
    Ack { request_id: RequestId },
    Interrupt { request_id: RequestId },
    Ping,
    Eof,
}

/// Why a client frame could not be turned into a [`FromClient`].
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum DecodeError {
    #[error("{0}")]
    InvalidJson(String),
    /// The envelope was readable but is not a known message; reported to the
    /// client as a connection-level defect.
    #[error("{0}")]
    Defect(String),
}

fn request_id(value: Option<&Value>) -> Option<RequestId> {
    match value? {
        Value::String(s) => Some(RequestId::String(s.clone())),
        Value::Number(n) => Some(RequestId::Number(n.clone())),
        _ => None,
    }
}

fn display(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

impl FromClient {
    /// Decodes one envelope. `notification_id` supplies the id of a
    /// notification, which carries none a reply could name.
    pub fn from_value(
        mut value: Value,
        notification_id: impl FnOnce() -> RequestId,
    ) -> Result<Self, DecodeError> {
        let tag = value.get("_tag").and_then(Value::as_str).map(str::to_owned);
        let unknown = |value: &Value| {
            DecodeError::Defect(format!(
                "Unknown request tag: {}",
                display(value.get("_tag"))
            ))
        };
        match tag.as_deref() {
            Some("Request") => {
                let is_notification = value.get("isNotification") == Some(&Value::Bool(true));
                let id = if is_notification {
                    notification_id()
                } else {
                    request_id(value.get("id")).ok_or_else(|| {
                        DecodeError::Defect(format!(
                            "Invalid request id: {}",
                            display(value.get("id"))
                        ))
                    })?
                };
                let discard = !is_notification && value.get("discard") == Some(&Value::Bool(true));
                let rpc_tag = value
                    .get("tag")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let headers = match value.get("headers") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(entries)) => entries
                        .iter()
                        .filter_map(|entry| {
                            let pair = entry.as_array()?;
                            Some((
                                pair.first()?.as_str()?.to_owned(),
                                pair.get(1)?.as_str()?.to_owned(),
                            ))
                        })
                        .collect(),
                    Some(Value::Object(map)) => map
                        .iter()
                        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                        .collect(),
                    Some(_) => Vec::new(),
                };
                let payload = value
                    .get_mut("payload")
                    .map(Value::take)
                    .unwrap_or(Value::Null);
                Ok(Self::Request(Request {
                    id,
                    tag: rpc_tag,
                    payload,
                    headers,
                    is_notification,
                    discard,
                }))
            }
            Some("Ack") => request_id(value.get("requestId"))
                .map(|request_id| Self::Ack { request_id })
                .ok_or_else(|| unknown(&value)),
            Some("Interrupt") => request_id(value.get("requestId"))
                .map(|request_id| Self::Interrupt { request_id })
                .ok_or_else(|| unknown(&value)),
            Some("Ping") => Ok(Self::Ping),
            Some("Eof") => Ok(Self::Eof),
            _ => Err(unknown(&value)),
        }
    }

    /// Decodes a text frame, which holds one envelope or an array of them.
    pub fn decode_frame(
        text: &str,
        mut notification_id: impl FnMut() -> RequestId,
    ) -> Result<Vec<Result<Self, DecodeError>>, DecodeError> {
        let decoded: Value = serde_json::from_str(text)
            .map_err(|error| DecodeError::InvalidJson(error.to_string()))?;
        let items = match decoded {
            Value::Array(items) => items,
            other => vec![other],
        };
        Ok(items
            .into_iter()
            .map(|item| Self::from_value(item, &mut notification_id))
            .collect())
    }
}

/// One entry of an encoded failure cause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum CauseEntry {
    /// An expected, typed error of the RPC.
    Fail { error: Value },
    /// An unexpected failure.
    Die { defect: Value },
    /// The request was cancelled.
    Interrupt {
        #[serde(rename = "fiberId", default)]
        fiber_id: Option<i64>,
    },
}

/// The encoded outcome of a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum Exit {
    Success {
        /// Omitted for void successes, as `undefined` is in JSON.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Value>,
    },
    Failure {
        cause: Vec<CauseEntry>,
    },
}

impl Exit {
    pub fn success(value: Value) -> Self {
        Self::Success { value: Some(value) }
    }
    pub fn void() -> Self {
        Self::Success { value: None }
    }
    pub fn fail(error: Value) -> Self {
        Self::Failure {
            cause: vec![CauseEntry::Fail { error }],
        }
    }
    pub fn die(defect: impl Into<Value>) -> Self {
        Self::Failure {
            cause: vec![CauseEntry::Die {
                defect: defect.into(),
            }],
        }
    }
    pub fn interrupt() -> Self {
        Self::Failure {
            cause: vec![CauseEntry::Interrupt { fiber_id: None }],
        }
    }
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Success { .. })
    }
}

/// Messages the server sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum FromServer {
    Chunk {
        #[serde(rename = "requestId")]
        request_id: RequestId,
        /// Never empty.
        values: Vec<Value>,
    },
    Exit {
        #[serde(rename = "requestId")]
        request_id: RequestId,
        exit: Exit,
    },
    /// A connection-level failure not tied to one request.
    Defect {
        defect: Value,
    },
    Pong,
}

impl FromServer {
    pub fn encode(&self) -> String {
        serde_json::to_string(self).expect("RPC envelopes hold only JSON values")
    }

    /// Whether this ends the request it names.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Exit { .. } | Self::Defect { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn decode(value: Value) -> Result<FromClient, DecodeError> {
        FromClient::from_value(value, || RequestId::from("n"))
    }

    #[test]
    fn decodes_requests_with_string_and_number_ids() {
        let request = decode(json!({"_tag":"Request","id":"7","tag":"server.probe","payload":{"a":1},"headers":[["x","y"]]}))
            .unwrap();
        let FromClient::Request(request) = request else {
            panic!()
        };
        assert_eq!(request.id, RequestId::from(7));
        assert_eq!(request.tag, "server.probe");
        assert_eq!(request.payload, json!({"a":1}));
        assert_eq!(request.headers, vec![("x".to_owned(), "y".to_owned())]);
        assert!(!request.discard && !request.is_notification);
    }

    #[test]
    fn rejects_invalid_ids_and_unknown_tags_as_defects() {
        assert_eq!(
            decode(json!({"_tag":"Request","id":null,"tag":"x"})),
            Err(DecodeError::Defect("Invalid request id: null".into()))
        );
        assert_eq!(
            decode(json!({"_tag":"Nope"})),
            Err(DecodeError::Defect("Unknown request tag: Nope".into()))
        );
    }

    #[test]
    fn notifications_take_a_generated_id_and_never_discard() {
        let FromClient::Request(request) = decode(
            json!({"_tag":"Request","id":"","tag":"x","isNotification":true,"discard":true}),
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(request.id, RequestId::from("n"));
        assert!(request.is_notification && !request.discard);
    }

    #[test]
    fn frames_hold_one_message_or_an_array() {
        let frame = FromClient::decode_frame(r#"[{"_tag":"Ping"},{"_tag":"Eof"}]"#, || {
            RequestId::from("n")
        })
        .unwrap();
        assert_eq!(frame, vec![Ok(FromClient::Ping), Ok(FromClient::Eof)]);
        assert!(matches!(
            FromClient::decode_frame("{", || RequestId::from("n")),
            Err(DecodeError::InvalidJson(_))
        ));
    }

    #[test]
    fn encodes_server_messages_in_the_upstream_shape() {
        assert_eq!(FromServer::Pong.encode(), r#"{"_tag":"Pong"}"#);
        assert_eq!(
            FromServer::Chunk {
                request_id: RequestId::from("1"),
                values: vec![json!(1)]
            }
            .encode(),
            r#"{"_tag":"Chunk","requestId":"1","values":[1]}"#
        );
        assert_eq!(
            FromServer::Exit {
                request_id: RequestId::from(2),
                exit: Exit::void()
            }
            .encode(),
            r#"{"_tag":"Exit","requestId":2,"exit":{"_tag":"Success"}}"#
        );
        assert_eq!(
            serde_json::to_value(Exit::fail(json!({"_tag":"E"}))).unwrap(),
            json!({"_tag":"Failure","cause":[{"_tag":"Fail","error":{"_tag":"E"}}]})
        );
        assert_eq!(
            serde_json::to_value(Exit::interrupt()).unwrap(),
            json!({"_tag":"Failure","cause":[{"_tag":"Interrupt","fiberId":null}]})
        );
    }
}
