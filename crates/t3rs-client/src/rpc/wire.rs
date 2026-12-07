//! JSON wire messages of the websocket RPC protocol.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A message the client sends.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "_tag")]
pub enum FromClient {
    Request {
        id: String,
        tag: String,
        payload: Value,
        headers: Vec<(String, String)>,
    },
    /// Grants the server another chunk of a stream.
    Ack {
        #[serde(rename = "requestId")]
        request_id: String,
    },
    Interrupt {
        #[serde(rename = "requestId")]
        request_id: String,
    },
    Ping,
}

pub const CLIENT_PING_FRAME: &str = r#"{"_tag":"Ping"}"#;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "_tag")]
pub enum Cause {
    Fail {
        error: Value,
    },
    Die {
        #[serde(default)]
        defect: Value,
    },
    Interrupt {},
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "_tag")]
pub enum ExitEncoded {
    Success {
        #[serde(default)]
        value: Value,
    },
    Failure {
        cause: Vec<Cause>,
    },
}

/// A message the server sends.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "_tag")]
pub enum FromServer {
    Chunk {
        #[serde(rename = "requestId")]
        request_id: String,
        values: Vec<Value>,
    },
    Exit {
        #[serde(rename = "requestId")]
        request_id: String,
        exit: ExitEncoded,
    },
    /// The server failed outside any one request.
    Defect {
        #[serde(default)]
        defect: Value,
    },
    ClientProtocolError {
        #[serde(default)]
        error: Value,
    },
    Pong,
}

/// How a request ended, before its payload is decoded.
#[derive(Debug, Clone, PartialEq)]
pub enum RawExit {
    Success(Value),
    Fail(Value),
    Die(Value),
    Interrupted,
}

impl From<ExitEncoded> for RawExit {
    fn from(exit: ExitEncoded) -> Self {
        match exit {
            ExitEncoded::Success { value } => Self::Success(value),
            ExitEncoded::Failure { cause } => {
                // A typed failure explains the exit better than a defect or interrupt beside it.
                let mut die = None;
                for reason in cause {
                    match reason {
                        Cause::Fail { error } => return Self::Fail(error),
                        Cause::Die { defect } => die = die.or(Some(defect)),
                        Cause::Interrupt {} => {}
                    }
                }
                die.map_or(Self::Interrupted, Self::Die)
            }
        }
    }
}

/// A frame holds one message or an array of them.
pub fn decode_frame(frame: &str) -> Result<Vec<FromServer>, serde_json::Error> {
    let value: Value = serde_json::from_str(frame)?;
    match value {
        Value::Array(items) => items.into_iter().map(serde_json::from_value).collect(),
        single => Ok(vec![serde_json::from_value(single)?]),
    }
}

pub fn encode(message: &FromClient) -> String {
    serde_json::to_string(message).expect("client messages always serialize")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encodes_client_messages() {
        let request = FromClient::Request {
            id: "7".into(),
            tag: "server.probe".into(),
            payload: json!({}),
            headers: Vec::new(),
        };
        assert_eq!(
            serde_json::from_str::<Value>(&encode(&request)).unwrap(),
            json!({"_tag": "Request", "id": "7", "tag": "server.probe", "payload": {}, "headers": []})
        );
        assert_eq!(
            encode(&FromClient::Ack {
                request_id: "7".into()
            }),
            r#"{"_tag":"Ack","requestId":"7"}"#
        );
        assert_eq!(encode(&FromClient::Ping), CLIENT_PING_FRAME);
    }

    #[test]
    fn decodes_single_and_batched_frames() {
        assert_eq!(
            decode_frame(r#"{"_tag":"Pong"}"#).unwrap(),
            vec![FromServer::Pong]
        );
        let batch = decode_frame(
            r#"[{"_tag":"Chunk","requestId":"1","values":[1,2]},{"_tag":"Exit","requestId":"1","exit":{"_tag":"Success"}}]"#,
        )
        .unwrap();
        assert_eq!(batch.len(), 2);
        assert!(decode_frame("not json").is_err());
        assert!(decode_frame(r#"{"_tag":"Nope"}"#).is_err());
    }

    #[test]
    fn typed_failure_wins_over_other_causes() {
        let exit: ExitEncoded = serde_json::from_value(json!({
            "_tag": "Failure",
            "cause": [{"_tag": "Interrupt", "fiberId": 1}, {"_tag": "Die", "defect": "boom"}, {"_tag": "Fail", "error": {"_tag": "E"}}]
        }))
        .unwrap();
        assert_eq!(RawExit::from(exit), RawExit::Fail(json!({"_tag": "E"})));
        let exit: ExitEncoded =
            serde_json::from_value(json!({"_tag": "Failure", "cause": [{"_tag": "Interrupt"}]}))
                .unwrap();
        assert_eq!(RawExit::from(exit), RawExit::Interrupted);
        let exit: ExitEncoded =
            serde_json::from_value(json!({"_tag": "Failure", "cause": []})).unwrap();
        assert_eq!(RawExit::from(exit), RawExit::Interrupted);
    }
}
