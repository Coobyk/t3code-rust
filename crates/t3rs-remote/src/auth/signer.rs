//! HMAC-SHA256 signatures over UTF-8 payloads, as unpadded base64url.

use std::sync::Arc;

use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::sync::OnceCell;

use super::secret_store::{SecretStore, SecretStoreError};
use crate::encoding::{base64url_decode, base64url_encode};

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct PayloadSigner {
    secret: Arc<Vec<u8>>,
}

impl std::fmt::Debug for PayloadSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PayloadSigner(..)")
    }
}

impl PayloadSigner {
    /// A signer for secret bytes the caller already holds.
    pub fn from_secret(secret: impl Into<Vec<u8>>) -> Self {
        Self {
            secret: Arc::new(secret.into()),
        }
    }

    fn mac(&self) -> HmacSha256 {
        HmacSha256::new_from_slice(&self.secret).expect("HMAC accepts any key length")
    }

    pub fn sign(&self, payload: &str) -> String {
        let mut mac = self.mac();
        mac.update(payload.as_bytes());
        base64url_encode(mac.finalize().into_bytes())
    }

    /// Constant-time verification. A signature that is not base64url is simply wrong.
    pub fn verify(&self, payload: &str, signature: &str) -> bool {
        let Some(tag) = base64url_decode(signature) else {
            return false;
        };
        let mut mac = self.mac();
        mac.update(payload.as_bytes());
        mac.verify_slice(&tag).is_ok()
    }
}

/// A signer keyed by a named server secret, loaded on first use so store failures reach callers.
pub struct NamedPayloadSigner {
    secrets: Arc<dyn SecretStore>,
    name: String,
    signer: OnceCell<PayloadSigner>,
}

impl NamedPayloadSigner {
    pub fn new(secrets: Arc<dyn SecretStore>, name: impl Into<String>) -> Self {
        Self {
            secrets,
            name: name.into(),
            signer: OnceCell::new(),
        }
    }

    pub async fn get(&self) -> Result<&PayloadSigner, SecretStoreError> {
        self.signer
            .get_or_try_init(|| async {
                let secret = self.secrets.get_or_create_random(&self.name, 32).await?;
                Ok(PayloadSigner::from_secret(secret))
            })
            .await
    }

    pub async fn sign(&self, payload: &str) -> Result<String, SecretStoreError> {
        Ok(self.get().await?.sign(payload))
    }

    pub async fn verify(&self, payload: &str, signature: &str) -> Result<bool, SecretStoreError> {
        Ok(self.get().await?.verify(payload, signature))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::secret_store::MemorySecretStore;

    #[test]
    fn signs_and_verifies() {
        let signer = PayloadSigner::from_secret(b"key".to_vec());
        // RFC 4231-style known answer for HMAC-SHA256("key", "The quick brown fox jumps over the lazy dog").
        let signature = signer.sign("The quick brown fox jumps over the lazy dog");
        assert_eq!(signature, "97yD9DBThCSxMpjmqm-xQ-9NWaFJRhdZl0edvC0aPNg");
        assert!(signer.verify("The quick brown fox jumps over the lazy dog", &signature));
        assert!(!signer.verify("tampered", &signature));
        assert!(!signer.verify("The quick brown fox jumps over the lazy dog", "***"));
        assert!(!PayloadSigner::from_secret(b"other".to_vec())
            .verify("The quick brown fox jumps over the lazy dog", &signature));
    }

    #[tokio::test]
    async fn named_signer_persists_its_key() {
        let secrets: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let first = NamedPayloadSigner::new(secrets.clone(), "k");
        let signature = first.sign("payload").await.unwrap();
        let second = NamedPayloadSigner::new(secrets, "k");
        assert!(second.verify("payload", &signature).await.unwrap());
    }
}
