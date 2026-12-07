//! DPoP (RFC 9449) proofs: ES256 compact JWTs that bind a request to a P-256 key.

use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::EncodedPoint;
use serde::{Deserialize, Serialize};
use serde_json::json;
use t3rs_contracts::DpopFailureReason;
use url::Url;

use super::error::AuthError;
use super::request::AuthRequest;
use super::secret_store::SecretStore;
use crate::encoding::{
    base64url_decode, base64url_decode_utf8, base64url_encode, random_uuid, sha256,
    stable_stringify,
};
use crate::time::{format_iso, EpochMillis};

pub const DPOP_MAX_CLOCK_SKEW_SECONDS: i64 = 300;
pub const DPOP_REPLAY_MARKER_PREFIX: &str = "dpop-proof-";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpopPublicJwk {
    pub kty: String,
    pub crv: String,
    pub x: String,
    pub y: String,
}

#[derive(Debug, Deserialize)]
struct ProofHeader {
    typ: String,
    alg: String,
    jwk: DpopPublicJwk,
}

#[derive(Debug, Deserialize)]
struct ProofPayload {
    htm: String,
    htu: String,
    jti: String,
    iat: i64,
    #[serde(default)]
    ath: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DpopFailureCode {
    MissingProof,
    MalformedProof,
    KeyMismatch,
    MethodMismatch,
    UrlMismatch,
    AccessTokenHashMismatch,
    TimeWindow,
    InvalidSignature,
    InvalidProof,
}

impl DpopFailureCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MissingProof => "missing_proof",
            Self::MalformedProof => "malformed_proof",
            Self::KeyMismatch => "key_mismatch",
            Self::MethodMismatch => "method_mismatch",
            Self::UrlMismatch => "url_mismatch",
            Self::AccessTokenHashMismatch => "access_token_hash_mismatch",
            Self::TimeWindow => "time_window",
            Self::InvalidSignature => "invalid_signature",
            Self::InvalidProof => "invalid_proof",
        }
    }

    /// The coarser reason clients are told.
    pub fn wire_reason(self) -> DpopFailureReason {
        match self {
            Self::TimeWindow => DpopFailureReason::TimeWindow,
            Self::KeyMismatch => DpopFailureReason::KeyMismatch,
            Self::MethodMismatch | Self::UrlMismatch => DpopFailureReason::RequestMismatch,
            Self::AccessTokenHashMismatch => DpopFailureReason::TokenMismatch,
            Self::MissingProof
            | Self::MalformedProof
            | Self::InvalidSignature
            | Self::InvalidProof => DpopFailureReason::InvalidProof,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DpopFailure {
    pub code: DpopFailureCode,
    pub reason: &'static str,
}

fn fail<T>(code: DpopFailureCode, reason: &'static str) -> Result<T, DpopFailure> {
    Err(DpopFailure { code, reason })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedDpopProof {
    pub thumbprint: String,
    pub jti: String,
    pub iat: i64,
}

#[derive(Debug, Clone, Default)]
pub struct DpopVerifyInput<'a> {
    pub proof: Option<&'a str>,
    pub method: &'a str,
    pub url: &'a str,
    pub now_epoch_seconds: i64,
    pub expected_thumbprint: Option<&'a str>,
    pub expected_access_token: Option<&'a str>,
    pub max_age_seconds: Option<i64>,
}

/// RFC 7638 thumbprint of a P-256 public JWK.
pub fn compute_dpop_jwk_thumbprint(jwk: &DpopPublicJwk) -> String {
    let input = stable_stringify(&json!({"crv": jwk.crv, "kty": jwk.kty, "x": jwk.x, "y": jwk.y}));
    base64url_encode(sha256(input))
}

pub fn compute_dpop_access_token_hash(access_token: &str) -> String {
    base64url_encode(sha256(access_token))
}

/// The `htu` form of a URL: no query and no fragment.
pub fn normalize_dpop_htu(url: &str) -> Option<String> {
    let mut parsed = Url::parse(url).ok()?;
    parsed.set_fragment(None);
    parsed.set_query(None);
    Some(parsed.to_string())
}

fn verifying_key(jwk: &DpopPublicJwk) -> Option<VerifyingKey> {
    let x = base64url_decode(&jwk.x)?;
    let y = base64url_decode(&jwk.y)?;
    if x.len() != 32 || y.len() != 32 {
        return None;
    }
    let point = EncodedPoint::from_affine_coordinates(
        p256::FieldBytes::from_slice(&x),
        p256::FieldBytes::from_slice(&y),
        false,
    );
    VerifyingKey::from_encoded_point(&point).ok()
}

pub fn verify_dpop_proof(input: &DpopVerifyInput<'_>) -> Result<VerifiedDpopProof, DpopFailure> {
    use DpopFailureCode::*;
    let proof = match input.proof {
        Some(proof) if !proof.trim().is_empty() => proof,
        _ => return fail(MissingProof, "Missing DPoP proof."),
    };
    let parts: Vec<&str> = proof.split('.').collect();
    if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
        return fail(MalformedProof, "Invalid DPoP compact JWT.");
    }
    let Some(header_json) = base64url_decode_utf8(parts[0]) else {
        return fail(InvalidProof, "Invalid DPoP proof.");
    };
    let Some(payload_json) = base64url_decode_utf8(parts[1]) else {
        return fail(InvalidProof, "Invalid DPoP proof.");
    };
    let header = match serde_json::from_str::<ProofHeader>(&header_json) {
        Ok(header)
            if header.typ == "dpop+jwt"
                && header.alg == "ES256"
                && header.jwk.kty == "EC"
                && header.jwk.crv == "P-256"
                && !header.jwk.x.is_empty()
                && !header.jwk.y.is_empty() =>
        {
            header
        }
        _ => return fail(MalformedProof, "Invalid DPoP JWT header."),
    };
    let payload = match serde_json::from_str::<ProofPayload>(&payload_json) {
        Ok(payload)
            if !payload.htm.is_empty() && !payload.htu.is_empty() && !payload.jti.is_empty() =>
        {
            payload
        }
        _ => return fail(MalformedProof, "Invalid DPoP JWT payload."),
    };

    let thumbprint = compute_dpop_jwk_thumbprint(&header.jwk);
    if input
        .expected_thumbprint
        .is_some_and(|expected| !expected.is_empty() && expected != thumbprint)
    {
        return fail(KeyMismatch, "DPoP key thumbprint mismatch.");
    }
    if payload.htm.to_uppercase() != input.method.to_uppercase() {
        return fail(MethodMismatch, "DPoP method mismatch.");
    }
    match normalize_dpop_htu(input.url) {
        Some(normalized) if normalized == payload.htu => {}
        _ => return fail(UrlMismatch, "DPoP URL mismatch."),
    }
    if let Some(token) = input
        .expected_access_token
        .filter(|token| !token.is_empty())
    {
        if payload.ath.as_deref() != Some(compute_dpop_access_token_hash(token).as_str()) {
            return fail(AccessTokenHashMismatch, "DPoP access token hash mismatch.");
        }
    }

    let (Some(signature), Some(key)) = (base64url_decode(parts[2]), verifying_key(&header.jwk))
    else {
        return fail(InvalidProof, "Invalid DPoP proof.");
    };
    let Ok(signature) = Signature::from_slice(&signature) else {
        return fail(InvalidProof, "Invalid DPoP proof.");
    };
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    if key.verify(signing_input.as_bytes(), &signature).is_err() {
        return fail(InvalidSignature, "Invalid DPoP signature.");
    }

    let max_age = input.max_age_seconds.unwrap_or(DPOP_MAX_CLOCK_SKEW_SECONDS);
    if (input.now_epoch_seconds - payload.iat).abs() > max_age {
        return fail(TimeWindow, "DPoP proof is outside the allowed time window.");
    }
    Ok(VerifiedDpopProof {
        thumbprint,
        jti: payload.jti,
        iat: payload.iat,
    })
}

/// A proof that passed every check but has not been recorded yet. `consume` records its `jti`
/// so the same proof cannot be presented twice.
#[derive(Debug, Clone)]
pub struct CheckedDpopProof {
    pub thumbprint: String,
    jti: String,
    iat: i64,
    now: EpochMillis,
}

impl CheckedDpopProof {
    pub async fn consume(&self, secrets: &dyn SecretStore) -> Result<(), AuthError> {
        let replay_key = base64url_encode(sha256(format!("{}:{}", self.thumbprint, self.jti)));
        let marker = format!(
            "thumbprint={}\njti={}\niat={}\nconsumedAt={}",
            self.thumbprint,
            self.jti,
            self.iat,
            format_iso(self.now)
        );
        match secrets
            .create(
                &format!("{DPOP_REPLAY_MARKER_PREFIX}{replay_key}"),
                marker.as_bytes(),
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(error) if error.is_already_exists() => Err(AuthError::invalid_dpop(
                "DPoP proof replayed.",
                DpopFailureReason::Replay,
            )),
            Err(error) => Err(AuthError::Secret(error)),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RequestDpopInput<'a> {
    /// Overrides the `DPoP` header for requests that cannot carry one, such as a WebSocket upgrade.
    pub proof: Option<&'a str>,
    pub expected_thumbprint: Option<&'a str>,
    pub expected_access_token: Option<&'a str>,
}

/// Checks the proof on a request without recording it.
pub fn check_request_dpop_proof(
    request: &AuthRequest,
    input: &RequestDpopInput<'_>,
    now: EpochMillis,
) -> Result<CheckedDpopProof, AuthError> {
    let url = request
        .url
        .as_deref()
        .filter(|url| Url::parse(url).is_ok())
        .ok_or_else(|| AuthError::invalid("Invalid DPoP request URL."))?;
    let verified = verify_dpop_proof(&DpopVerifyInput {
        proof: input.proof.or_else(|| request.header("dpop")),
        method: &request.method,
        url,
        now_epoch_seconds: now.div_euclid(1_000),
        expected_thumbprint: input.expected_thumbprint,
        expected_access_token: input.expected_access_token,
        max_age_seconds: None,
    })
    .map_err(|failure| AuthError::invalid_dpop(failure.reason, failure.code.wire_reason()))?;
    Ok(CheckedDpopProof {
        thumbprint: verified.thumbprint,
        jti: verified.jti,
        iat: verified.iat,
        now,
    })
}

/// Checks and records the proof, returning the key thumbprint.
pub async fn verify_request_dpop_proof(
    request: &AuthRequest,
    input: &RequestDpopInput<'_>,
    now: EpochMillis,
    secrets: &dyn SecretStore,
) -> Result<String, AuthError> {
    let proof = check_request_dpop_proof(request, input, now)?;
    proof.consume(secrets).await?;
    Ok(proof.thumbprint)
}

/// A P-256 proof key held by this process. Outbound peer and relay requests sign with one.
#[derive(Clone)]
pub struct DpopKey {
    signing: SigningKey,
}

impl std::fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "DpopKey({})", self.thumbprint())
    }
}

impl DpopKey {
    pub fn generate() -> Self {
        Self {
            signing: SigningKey::random(&mut rand::rngs::OsRng),
        }
    }

    /// Restores a key from its 32-byte private scalar.
    pub fn from_secret_bytes(bytes: &[u8]) -> Option<Self> {
        SigningKey::from_slice(bytes)
            .ok()
            .map(|signing| Self { signing })
    }

    pub fn secret_bytes(&self) -> Vec<u8> {
        self.signing.to_bytes().to_vec()
    }

    pub fn public_jwk(&self) -> DpopPublicJwk {
        let point = self.signing.verifying_key().to_encoded_point(false);
        DpopPublicJwk {
            kty: "EC".to_owned(),
            crv: "P-256".to_owned(),
            x: base64url_encode(point.x().expect("uncompressed point has x")),
            y: base64url_encode(point.y().expect("uncompressed point has y")),
        }
    }

    pub fn thumbprint(&self) -> String {
        compute_dpop_jwk_thumbprint(&self.public_jwk())
    }

    /// Builds a proof for one request. Each proof gets a fresh `jti`.
    pub fn create_proof(
        &self,
        method: &str,
        url: &str,
        access_token: Option<&str>,
        now: EpochMillis,
    ) -> String {
        self.create_proof_with_jti(method, url, access_token, now, &random_uuid())
    }

    pub fn create_proof_with_jti(
        &self,
        method: &str,
        url: &str,
        access_token: Option<&str>,
        now: EpochMillis,
        jti: &str,
    ) -> String {
        let header = json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": self.public_jwk()});
        let mut payload = json!({
            "htm": method.to_uppercase(),
            "htu": normalize_dpop_htu(url).unwrap_or_else(|| url.to_owned()),
            "jti": jti,
            "iat": now.div_euclid(1_000),
        });
        if let Some(token) = access_token {
            payload["ath"] = json!(compute_dpop_access_token_hash(token));
        }
        let signing_input = format!(
            "{}.{}",
            base64url_encode(header.to_string()),
            base64url_encode(payload.to_string())
        );
        let signature: Signature = self.signing.sign(signing_input.as_bytes());
        format!("{signing_input}.{}", base64url_encode(signature.to_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::secret_store::MemorySecretStore;

    const NOW: EpochMillis = 1_700_000_000_000;
    const URL: &str = "https://env.example/api/auth/session?x=1#frag";

    fn input<'a>(proof: &'a str) -> DpopVerifyInput<'a> {
        DpopVerifyInput {
            proof: Some(proof),
            method: "post",
            url: URL,
            now_epoch_seconds: NOW / 1000,
            ..Default::default()
        }
    }

    fn code(result: Result<VerifiedDpopProof, DpopFailure>) -> DpopFailureCode {
        result.unwrap_err().code
    }

    #[test]
    fn accepts_a_valid_proof_and_ignores_query_and_fragment() {
        let key = DpopKey::generate();
        let proof = key.create_proof_with_jti("POST", URL, Some("tok"), NOW, "j1");
        let verified = verify_dpop_proof(&DpopVerifyInput {
            expected_thumbprint: Some(&key.thumbprint()),
            expected_access_token: Some("tok"),
            ..input(&proof)
        })
        .unwrap();
        assert_eq!(
            verified,
            VerifiedDpopProof {
                thumbprint: key.thumbprint(),
                jti: "j1".into(),
                iat: NOW / 1000
            }
        );
        assert_eq!(
            normalize_dpop_htu(URL).unwrap(),
            "https://env.example/api/auth/session"
        );
    }

    #[test]
    fn reports_each_failure_code() {
        use DpopFailureCode::*;
        let key = DpopKey::generate();
        let proof = key.create_proof("POST", URL, None, NOW);
        assert_eq!(
            code(verify_dpop_proof(&DpopVerifyInput {
                proof: None,
                ..input("")
            })),
            MissingProof
        );
        assert_eq!(code(verify_dpop_proof(&input("   "))), MissingProof);
        assert_eq!(code(verify_dpop_proof(&input("a.b"))), MalformedProof);
        assert_eq!(code(verify_dpop_proof(&input("a..c"))), MalformedProof);
        assert_eq!(code(verify_dpop_proof(&input("!!.!!.!!"))), InvalidProof);
        assert_eq!(
            code(verify_dpop_proof(&DpopVerifyInput {
                expected_thumbprint: Some("other"),
                ..input(&proof)
            })),
            KeyMismatch
        );
        assert_eq!(
            code(verify_dpop_proof(&DpopVerifyInput {
                method: "GET",
                ..input(&proof)
            })),
            MethodMismatch
        );
        assert_eq!(
            code(verify_dpop_proof(&DpopVerifyInput {
                url: "https://env.example/other",
                ..input(&proof)
            })),
            UrlMismatch
        );
        assert_eq!(
            code(verify_dpop_proof(&DpopVerifyInput {
                url: "not a url",
                ..input(&proof)
            })),
            UrlMismatch
        );
        // A proof without `ath` cannot be used with an access token.
        assert_eq!(
            code(verify_dpop_proof(&DpopVerifyInput {
                expected_access_token: Some("tok"),
                ..input(&proof)
            })),
            AccessTokenHashMismatch
        );
        assert_eq!(
            code(verify_dpop_proof(&DpopVerifyInput {
                now_epoch_seconds: NOW / 1000 + 301,
                ..input(&proof)
            })),
            TimeWindow
        );
        assert_eq!(
            code(verify_dpop_proof(&DpopVerifyInput {
                now_epoch_seconds: NOW / 1000 - 301,
                ..input(&proof)
            })),
            TimeWindow
        );
        assert!(verify_dpop_proof(&DpopVerifyInput {
            now_epoch_seconds: NOW / 1000 + 300,
            ..input(&proof)
        })
        .is_ok());
    }

    #[test]
    fn rejects_a_tampered_payload_or_foreign_signature() {
        let key = DpopKey::generate();
        let other = DpopKey::generate();
        let proof = key.create_proof("POST", URL, None, NOW);
        let foreign = other.create_proof("POST", URL, None, NOW);
        let parts: Vec<&str> = proof.split('.').collect();
        let foreign_parts: Vec<&str> = foreign.split('.').collect();
        let spliced = format!("{}.{}.{}", parts[0], parts[1], foreign_parts[2]);
        assert_eq!(
            code(verify_dpop_proof(&input(&spliced))),
            DpopFailureCode::InvalidSignature
        );
        let short = format!("{}.{}.{}", parts[0], parts[1], base64url_encode([1u8; 10]));
        assert_eq!(
            code(verify_dpop_proof(&input(&short))),
            DpopFailureCode::InvalidProof
        );
        let wrong_alg = format!(
            "{}.{}.{}",
            base64url_encode(
                json!({"typ":"dpop+jwt","alg":"none","jwk":key.public_jwk()}).to_string()
            ),
            parts[1],
            parts[2]
        );
        assert_eq!(
            code(verify_dpop_proof(&input(&wrong_alg))),
            DpopFailureCode::MalformedProof
        );
    }

    #[tokio::test]
    async fn a_proof_is_spent_once() {
        let secrets = MemorySecretStore::new();
        let key = DpopKey::generate();
        let request = AuthRequest::new("POST", URL)
            .with_header("DPoP", key.create_proof("POST", URL, None, NOW));
        let thumbprint =
            verify_request_dpop_proof(&request, &RequestDpopInput::default(), NOW, &secrets)
                .await
                .unwrap();
        assert_eq!(thumbprint, key.thumbprint());
        let replay =
            verify_request_dpop_proof(&request, &RequestDpopInput::default(), NOW, &secrets)
                .await
                .unwrap_err();
        assert_eq!(
            replay.dpop_failure_reason(),
            Some(&DpopFailureReason::Replay)
        );
        assert!(secrets.names()[0].starts_with(DPOP_REPLAY_MARKER_PREFIX));
        // Checking alone does not spend the proof.
        let fresh = AuthRequest::new("POST", URL)
            .with_header("DPoP", key.create_proof("POST", URL, None, NOW));
        check_request_dpop_proof(&fresh, &RequestDpopInput::default(), NOW).unwrap();
        check_request_dpop_proof(&fresh, &RequestDpopInput::default(), NOW).unwrap();
    }

    #[test]
    fn keys_round_trip_through_their_secret_bytes() {
        let key = DpopKey::generate();
        let restored = DpopKey::from_secret_bytes(&key.secret_bytes()).unwrap();
        assert_eq!(restored.thumbprint(), key.thumbprint());
        assert!(DpopKey::from_secret_bytes(&[0u8; 32]).is_none());
    }
}
