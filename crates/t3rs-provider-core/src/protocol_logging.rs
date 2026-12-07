//! Structural summaries of native protocol traffic. Port of upstream
//! `nativeProtocolLogging.ts`.

use serde_json::{json, Value};

fn is_structural(value: &str) -> bool {
    let mut chars = value.chars();
    value.len() <= 128
        && chars
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
}

/// A method name safe to log, or `"unknown"` for anything that could carry content.
pub fn structural_protocol_method(value: &str) -> &str {
    if is_structural(value) {
        value
    } else {
        "unknown"
    }
}

/// A tag safe to log, or `"TaggedError"`.
pub fn structural_tag(value: &str) -> &str {
    if is_structural(value) {
        value
    } else {
        "TaggedError"
    }
}

/// Never log payload values: they may contain secrets, prompts, or unbounded output.
pub fn summarize_native_protocol_payload(payload: &Value) -> Value {
    match payload {
        Value::Null => json!({ "valueType": "null" }),
        Value::String(text) => json!({ "valueType": "string", "byteLength": text.len() }),
        Value::Array(items) => json!({ "valueType": "array", "itemCount": items.len() }),
        Value::Bool(_) => json!({ "valueType": "boolean" }),
        Value::Number(_) => json!({ "valueType": "number" }),
        Value::Object(record) => {
            let mut summary = json!({ "valueType": "object", "fieldCount": record.len() });
            if let Some(tag) = record.get("_tag").and_then(Value::as_str) {
                summary["messageTag"] = structural_tag(tag).into();
            }
            if let Some(tag) = record.get("tag").and_then(Value::as_str) {
                summary["method"] = structural_protocol_method(tag).into();
            }
            summary
        }
    }
}

/// Summary of raw bytes that were never decoded.
pub fn summarize_native_protocol_bytes(bytes: &[u8]) -> Value {
    json!({ "valueType": "bytes", "byteLength": bytes.len() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summaries_never_carry_values() {
        assert_eq!(structural_protocol_method("turn/start"), "turn/start");
        assert_eq!(structural_protocol_method("secret token value"), "unknown");
        assert_eq!(structural_protocol_method(&"a".repeat(129)), "unknown");
        let summary = summarize_native_protocol_payload(&json!({
            "_tag": "secret token value",
            "tag": "session/prompt",
            "prompt": "private text",
        }));
        assert_eq!(
            summary,
            json!({
                "valueType": "object",
                "fieldCount": 3,
                "messageTag": "TaggedError",
                "method": "session/prompt",
            })
        );
        assert_eq!(
            summarize_native_protocol_payload(&json!("héllo")),
            json!({ "valueType": "string", "byteLength": 6 })
        );
    }
}
