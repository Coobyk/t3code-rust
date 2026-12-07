//! A fixed development credential, so a dev server's sessions survive restarts.

use t3rs_contracts::AuthSessionId;

use super::utils::ServerMode;
use crate::encoding::{hex, sha256, timing_safe_eq};
use crate::time::EpochMillis;

pub const REUSABLE_DEV_SESSION_PREFIX: &str = "dev-auth-";
/// 9999-12-31T23:59:59.999Z: the row needs an expiry, and this credential has no session TTL.
pub const REUSABLE_DEV_SESSION_EXPIRES_AT: EpochMillis = 253_402_300_799_999;

#[derive(Clone)]
pub struct ReusableDevAuth {
    credential: String,
    hash: [u8; 32],
    pub session_id: AuthSessionId,
    pub cookie_name: String,
}

impl std::fmt::Debug for ReusableDevAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReusableDevAuth")
            .field("session_id", &self.session_id)
            .finish()
    }
}

impl ReusableDevAuth {
    pub fn credential(&self) -> &str {
        &self.credential
    }

    pub fn matches(&self, credential: &str) -> bool {
        timing_safe_eq(&self.hash, &sha256(credential))
    }
}

/// Only a web-mode development server with a non-empty token gets a reusable credential.
pub fn resolve_reusable_dev_auth(
    mode: ServerMode,
    development: bool,
    dev_auth_token: Option<&str>,
) -> Option<ReusableDevAuth> {
    let token = dev_auth_token.filter(|token| !token.is_empty())?;
    if mode != ServerMode::Web || !development {
        return None;
    }
    let hash = sha256(token);
    let token_id = hex(&hash);
    Some(ReusableDevAuth {
        credential: token.to_owned(),
        hash,
        session_id: AuthSessionId::new(format!("{REUSABLE_DEV_SESSION_PREFIX}{token_id}")),
        cookie_name: format!("t3_dev_session_{token_id}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_only_to_web_development_servers() {
        assert!(resolve_reusable_dev_auth(ServerMode::Desktop, true, Some("t")).is_none());
        assert!(resolve_reusable_dev_auth(ServerMode::Web, false, Some("t")).is_none());
        assert!(resolve_reusable_dev_auth(ServerMode::Web, true, Some("")).is_none());
        assert!(resolve_reusable_dev_auth(ServerMode::Web, true, None).is_none());
        let auth = resolve_reusable_dev_auth(ServerMode::Web, true, Some("t")).unwrap();
        assert!(auth.matches("t"));
        assert!(!auth.matches("T"));
        assert!(auth.session_id.as_str().starts_with("dev-auth-"));
        assert_eq!(auth.cookie_name.len(), "t3_dev_session_".len() + 64);
        assert_eq!(
            crate::time::format_iso(REUSABLE_DEV_SESSION_EXPIRES_AT),
            "9999-12-31T23:59:59.999Z"
        );
    }
}
