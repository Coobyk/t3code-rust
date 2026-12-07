//! Signed session and WebSocket-ticket claims: `<base64url(json)>.<base64url(hmac)>`.

use serde::{Deserialize, Serialize};
use t3rs_contracts::{
    AuthEnvironmentScope, AuthSessionId, AuthWebSocketTicketUse, RuntimeMode,
    ServerAuthSessionMethod,
};

use crate::auth::signer::PayloadSigner;
use crate::encoding::{base64url_decode_utf8, base64url_encode};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionClaims {
    pub v: u8,
    pub kind: String,
    pub sid: AuthSessionId,
    pub sub: String,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub method: ServerAuthSessionMethod,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jkt: Option<String>,
    /// Runtime-mode ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtc: Option<RuntimeMode>,
    /// Signed, so a client cannot shed its peer link's limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plk: Option<u8>,
    /// Signed, so only sessions issued as renewable can renew.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rnw: Option<u8>,
    pub iat: f64,
    pub exp: f64,
}

impl SessionClaims {
    fn is_well_formed(&self) -> bool {
        matches!(self.v, 1 | 2)
            && self.kind == "session"
            && self.scopes.iter().all(AuthEnvironmentScope::is_known)
            && self.method.is_known()
            && self.rtc.as_ref().is_none_or(RuntimeMode::is_known)
            && self.plk.is_none_or(|flag| flag == 1)
            && self.rnw.is_none_or(|flag| flag == 1)
    }

    pub fn is_peer_link(&self) -> bool {
        self.plk == Some(1)
    }

    pub fn is_renewable(&self) -> bool {
        self.rnw == Some(1)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebSocketClaims {
    pub v: u8,
    pub kind: String,
    pub sid: AuthSessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aud: Option<AuthWebSocketTicketUse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jkt: Option<String>,
    pub iat: f64,
    pub exp: f64,
}

impl WebSocketClaims {
    fn is_well_formed(&self) -> bool {
        self.v == 1
            && self.kind == "websocket"
            && self
                .aud
                .as_ref()
                .is_none_or(AuthWebSocketTicketUse::is_known)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenDecodeError {
    Malformed,
    InvalidSignature,
    InvalidPayload,
}

pub fn sign_claims<T: Serialize>(
    signer: &PayloadSigner,
    claims: &T,
) -> Result<String, serde_json::Error> {
    let payload = base64url_encode(serde_json::to_string(claims)?);
    let signature = signer.sign(&payload);
    Ok(format!("{payload}.{signature}"))
}

/// Splits a token and checks its signature. Nothing in the payload is trusted before this.
fn verified_payload(signer: &PayloadSigner, token: &str) -> Result<String, TokenDecodeError> {
    let mut parts = token.split('.');
    let (Some(payload), Some(signature)) = (parts.next(), parts.next()) else {
        return Err(TokenDecodeError::Malformed);
    };
    if payload.is_empty() || signature.is_empty() {
        return Err(TokenDecodeError::Malformed);
    }
    if !signer.verify(payload, signature) {
        return Err(TokenDecodeError::InvalidSignature);
    }
    base64url_decode_utf8(payload).ok_or(TokenDecodeError::InvalidPayload)
}

pub fn decode_session_token(
    signer: &PayloadSigner,
    token: &str,
) -> Result<SessionClaims, TokenDecodeError> {
    let json = verified_payload(signer, token)?;
    match serde_json::from_str::<SessionClaims>(&json) {
        Ok(claims) if claims.is_well_formed() => Ok(claims),
        _ => Err(TokenDecodeError::InvalidPayload),
    }
}

pub fn decode_websocket_token(
    signer: &PayloadSigner,
    token: &str,
) -> Result<WebSocketClaims, TokenDecodeError> {
    let json = verified_payload(signer, token)?;
    match serde_json::from_str::<WebSocketClaims>(&json) {
        Ok(claims) if claims.is_well_formed() => Ok(claims),
        _ => Err(TokenDecodeError::InvalidPayload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn signer() -> PayloadSigner {
        PayloadSigner::from_secret(b"secret".to_vec())
    }

    fn token(value: serde_json::Value) -> String {
        let payload = base64url_encode(value.to_string());
        format!("{payload}.{}", signer().sign(&payload))
    }

    fn base() -> serde_json::Value {
        json!({"v":1,"kind":"session","sid":"s1","sub":"browser","scopes":["orchestration:read"],
               "method":"bearer-access-token","iat":1,"exp":2})
    }

    #[test]
    fn decodes_valid_claims_and_omits_absent_optionals() {
        let claims = decode_session_token(&signer(), &token(base())).unwrap();
        assert_eq!(claims.sid.as_str(), "s1");
        assert!(!claims.is_peer_link() && !claims.is_renewable());
        let encoded = serde_json::to_value(&claims).unwrap();
        for key in ["jkt", "rtc", "plk", "rnw"] {
            assert!(encoded.get(key).is_none());
        }
    }

    #[test]
    fn rejects_bad_structure_signature_and_payload() {
        use TokenDecodeError::*;
        let good = token(base());
        assert_eq!(decode_session_token(&signer(), "nodot"), Err(Malformed));
        assert_eq!(decode_session_token(&signer(), ".sig"), Err(Malformed));
        let (payload, _) = good.split_once('.').unwrap();
        assert_eq!(
            decode_session_token(&signer(), &format!("{payload}.AAAA")),
            Err(InvalidSignature)
        );
        let other = PayloadSigner::from_secret(b"other".to_vec());
        assert_eq!(decode_session_token(&other, &good), Err(InvalidSignature));
        for (key, value) in [
            ("v", json!(3)),
            ("kind", json!("websocket")),
            ("scopes", json!(["everything"])),
            ("method", json!("magic")),
            ("rtc", json!("root")),
            ("plk", json!(2)),
            ("rnw", json!(0)),
            ("sid", json!("  ")),
            ("exp", json!("soon")),
        ] {
            let mut value_json = base();
            value_json[key] = value;
            assert_eq!(
                decode_session_token(&signer(), &token(value_json)),
                Err(InvalidPayload),
                "{key}"
            );
        }
        // A websocket ticket is not a session token and the reverse.
        let ticket = token(json!({"v":1,"kind":"websocket","sid":"s1","iat":1,"exp":2}));
        assert_eq!(
            decode_session_token(&signer(), &ticket),
            Err(InvalidPayload)
        );
        assert!(decode_websocket_token(&signer(), &ticket).is_ok());
        assert_eq!(
            decode_websocket_token(&signer(), &good),
            Err(InvalidPayload)
        );
    }
}
