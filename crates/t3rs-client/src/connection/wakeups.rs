//! Platform events that wake the connection runtime.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConnectionWakeup {
    /// The app returned to the foreground (web and desktop).
    ApplicationActive,
    /// A mobile app returned after a brief suspension.
    ApplicationActiveProbe,
    /// A mobile app returned after a long suspension.
    ApplicationActiveLong,
    ApplicationFocused,
    CredentialsChanged,
    NetworkChanged,
}

impl ConnectionWakeup {
    pub fn resets_retry_backoff(self) -> bool {
        matches!(
            self,
            Self::ApplicationActive
                | Self::ApplicationActiveProbe
                | Self::ApplicationActiveLong
                | Self::NetworkChanged
        )
    }

    /// Only a plain foreground return resubscribes durable streams.
    pub fn resubscribes_after_wakeup(self) -> bool {
        self == Self::ApplicationActive
    }

    pub fn relists_account(self) -> bool {
        matches!(
            self,
            Self::ApplicationActive | Self::ApplicationActiveLong | Self::ApplicationFocused
        )
    }

    /// Focus alone never probes or reconnects.
    pub fn reaches_connection_supervisor(self) -> bool {
        self != Self::ApplicationFocused
    }
}

#[cfg(test)]
mod tests {
    use super::ConnectionWakeup::*;

    #[test]
    fn wakeup_routing() {
        for wakeup in [
            ApplicationActive,
            ApplicationActiveProbe,
            ApplicationActiveLong,
            NetworkChanged,
        ] {
            assert!(wakeup.resets_retry_backoff());
        }
        assert!(!CredentialsChanged.resets_retry_backoff());
        assert!(!ApplicationFocused.resets_retry_backoff());
        assert!(ApplicationActive.resubscribes_after_wakeup());
        assert!(!ApplicationActiveLong.resubscribes_after_wakeup());
        assert!(ApplicationFocused.relists_account());
        assert!(!ApplicationActiveProbe.relists_account());
        assert!(!ApplicationFocused.reaches_connection_supervisor());
        assert!(CredentialsChanged.reaches_connection_supervisor());
    }
}
