//! HMAC-SHA256 signatures over UTF-8 payloads, as unpadded base64url.

use std::sync::{Arc, OnceLock};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::Sha256;

/// The server secret that signs asset and attachment-upload URLs; both share one key.
pub const ASSET_ACCESS_SIGNING_KEY_NAME: &str = "asset-access-signing-key";
const SIGNING_KEY_BYTES: usize = 32;

#[derive(Debug, Clone, thiserror::Error)]
#[error("failed to load signing key: {message}")]
pub struct SignerError {
    pub message: String,
}

impl SignerError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

pub trait PayloadSigner: Send + Sync {
    fn sign(&self, payload: &str) -> Result<String, SignerError>;
    /// False for a wrong or malformed signature; an error only when the key cannot be loaded.
    fn verify(&self, payload: &str, signature: &str) -> Result<bool, SignerError>;
}

/// Where named server secrets live. The secret store itself belongs to the auth layer.
pub trait SecretSource: Send + Sync {
    /// The named secret, created from `byte_count` random bytes on first use.
    fn get_or_create_random(&self, name: &str, byte_count: usize) -> Result<Vec<u8>, SignerError>;
}

pub fn base64_url_encode(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn base64_url_decode_utf8(input: &str) -> Option<String> {
    String::from_utf8(URL_SAFE_NO_PAD.decode(input).ok()?).ok()
}

enum KeySource {
    Fixed(Vec<u8>),
    Named {
        secrets: Arc<dyn SecretSource>,
        name: String,
        loaded: OnceLock<Vec<u8>>,
    },
}

pub struct HmacPayloadSigner {
    key: KeySource,
}

impl HmacPayloadSigner {
    /// A signer for secret bytes the caller already holds.
    pub fn from_secret(secret: impl Into<Vec<u8>>) -> Self {
        Self {
            key: KeySource::Fixed(secret.into()),
        }
    }

    /// A signer keyed by a named server secret, loaded on first use so store failures reach
    /// callers and a later attempt can still succeed.
    pub fn named(secrets: Arc<dyn SecretSource>, name: impl Into<String>) -> Self {
        Self {
            key: KeySource::Named {
                secrets,
                name: name.into(),
                loaded: OnceLock::new(),
            },
        }
    }

    /// The signer every asset and upload URL uses.
    pub fn asset_access(secrets: Arc<dyn SecretSource>) -> Self {
        Self::named(secrets, ASSET_ACCESS_SIGNING_KEY_NAME)
    }

    fn mac(&self, payload: &str) -> Result<Hmac<Sha256>, SignerError> {
        let key: &[u8] = match &self.key {
            KeySource::Fixed(secret) => secret,
            KeySource::Named {
                secrets,
                name,
                loaded,
            } => match loaded.get() {
                Some(key) => key,
                None => {
                    let key = secrets.get_or_create_random(name, SIGNING_KEY_BYTES)?;
                    loaded.get_or_init(|| key)
                }
            },
        };
        let mut mac = Hmac::<Sha256>::new_from_slice(key)
            .map_err(|error| SignerError::new(error.to_string()))?;
        mac.update(payload.as_bytes());
        Ok(mac)
    }
}

impl PayloadSigner for HmacPayloadSigner {
    fn sign(&self, payload: &str) -> Result<String, SignerError> {
        Ok(base64_url_encode(
            self.mac(payload)?.finalize().into_bytes(),
        ))
    }

    fn verify(&self, payload: &str, signature: &str) -> Result<bool, SignerError> {
        let Ok(tag) = URL_SAFE_NO_PAD.decode(signature) else {
            return Ok(false);
        };
        // Constant-time comparison.
        Ok(self.mac(payload)?.verify_slice(&tag).is_ok())
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A secret source that can be made to fail, counting loads.
    #[derive(Default)]
    pub struct FakeSecrets {
        pub failing: AtomicBool,
        pub loads: AtomicUsize,
    }

    impl SecretSource for FakeSecrets {
        fn get_or_create_random(
            &self,
            name: &str,
            byte_count: usize,
        ) -> Result<Vec<u8>, SignerError> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            if self.failing.load(Ordering::SeqCst) {
                return Err(SignerError::new("secret store unavailable"));
            }
            Ok(name.bytes().cycle().take(byte_count).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::FakeSecrets;
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn signs_with_hmac_sha256_base64url() {
        // RFC 4231 test case 2.
        let signer = HmacPayloadSigner::from_secret(*b"Jefe");
        let signature = signer.sign("what do ya want for nothing?").unwrap();
        assert_eq!(signature, "W9zBRr9gdU5qBCQmCJV1x1oAPwidJzmDnexYuWTsOEM");
        assert!(signer
            .verify("what do ya want for nothing?", &signature)
            .unwrap());
    }

    #[test]
    fn rejects_wrong_and_malformed_signatures() {
        let signer = HmacPayloadSigner::from_secret(*b"key");
        let signature = signer.sign("payload").unwrap();
        assert!(!signer.verify("payload2", &signature).unwrap());
        assert!(!signer.verify("payload", "not base64 !!").unwrap());
        assert!(!signer.verify("payload", "").unwrap());
        assert!(!signer.verify("payload", &signature[..10]).unwrap());
        let other = HmacPayloadSigner::from_secret(*b"other");
        assert!(!other.verify("payload", &signature).unwrap());
    }

    #[test]
    fn named_keys_load_lazily_once_and_surface_failures() {
        let secrets = Arc::new(FakeSecrets::default());
        let signer = HmacPayloadSigner::asset_access(secrets.clone());
        assert_eq!(secrets.loads.load(Ordering::SeqCst), 0);

        secrets.failing.store(true, Ordering::SeqCst);
        assert!(signer.sign("x").is_err());
        assert!(signer.verify("x", "AAAA").is_err());

        secrets.failing.store(false, Ordering::SeqCst);
        let signature = signer.sign("x").unwrap();
        assert!(signer.verify("x", &signature).unwrap());
        // Two failed loads, then one success that is cached.
        assert_eq!(secrets.loads.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn base64url_round_trips_utf8() {
        let encoded = base64_url_encode("{\"a\":\"é?>\"}");
        assert!(!encoded.contains(['+', '/', '=']));
        assert_eq!(
            base64_url_decode_utf8(&encoded).as_deref(),
            Some("{\"a\":\"é?>\"}")
        );
        assert_eq!(base64_url_decode_utf8("***"), None);
    }
}
