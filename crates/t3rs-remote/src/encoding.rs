//! Unpadded base64url, SHA-256 and the canonical JSON form used for signatures and thumbprints.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

pub fn base64url_encode(input: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(input)
}

/// Accepts padded input too, as the upstream decoder does.
pub fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(input.trim_end_matches('=')).ok()
}

pub fn base64url_decode_utf8(input: &str) -> Option<String> {
    String::from_utf8(base64url_decode(input)?).ok()
}

pub fn sha256(input: impl AsRef<[u8]>) -> [u8; 32] {
    Sha256::digest(input.as_ref()).into()
}

pub fn sha256_hex(input: impl AsRef<[u8]>) -> String {
    hex(&sha256(input))
}

pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn timing_safe_eq(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && bool::from(left.ct_eq(right))
}

/// Compares two base64url strings by their decoded bytes in constant time.
pub fn timing_safe_eq_base64url(left: &str, right: &str) -> bool {
    match (base64url_decode(left), base64url_decode(right)) {
        (Some(left), Some(right)) => timing_safe_eq(&left, &right),
        _ => false,
    }
}

/// JSON with object keys in UTF-16 code-unit order and no whitespace. Signatures and RFC 7638
/// thumbprints are computed over this form, so it must not depend on locale or map order.
pub fn stable_stringify(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(stable_stringify).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|(left, _), (right, _)| left.encode_utf16().cmp(right.encode_utf16()));
            let parts: Vec<String> = entries
                .into_iter()
                .map(|(key, value)| {
                    format!("{}:{}", Value::String(key.clone()), stable_stringify(value))
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => other.to_string(),
    }
}

pub fn random_bytes(length: usize) -> Vec<u8> {
    use rand::RngCore;
    let mut bytes = vec![0u8; length];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes
}

pub fn random_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stable_stringify_sorts_keys_and_drops_whitespace() {
        let value = json!({"b": [1, {"z": null, "a": "x"}], "a": true});
        assert_eq!(
            stable_stringify(&value),
            r#"{"a":true,"b":[1,{"a":"x","z":null}]}"#
        );
    }

    #[test]
    fn base64url_round_trip_and_compare() {
        let encoded = base64url_encode([0xfb, 0xff, 0x00]);
        assert_eq!(encoded, "-_8A");
        assert_eq!(base64url_decode(&encoded).unwrap(), vec![0xfb, 0xff, 0x00]);
        assert!(timing_safe_eq_base64url(&encoded, "-_8A"));
        assert!(!timing_safe_eq_base64url(&encoded, "-_8B"));
        assert!(!timing_safe_eq_base64url(&encoded, "!!"));
    }
}
