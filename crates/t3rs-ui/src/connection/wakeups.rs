//! Signals from the host app that may shorten a wait.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wakeup {
    ApplicationActive,
    ApplicationActiveProbe,
    ApplicationActiveLong,
    ApplicationFocused,
    CredentialsChanged,
    NetworkChanged,
}

impl Wakeup {
    pub fn is_application_active(self) -> bool {
        matches!(
            self,
            Wakeup::ApplicationActive
                | Wakeup::ApplicationActiveProbe
                | Wakeup::ApplicationActiveLong
        )
    }

    pub fn resets_retry_backoff(self) -> bool {
        self.is_application_active() || self == Wakeup::NetworkChanged
    }

    /// A resume leaves freshness to the probe; only a plain activation resubscribes.
    pub fn should_resubscribe(self) -> bool {
        self == Wakeup::ApplicationActive
    }

    pub fn should_relist_account(self) -> bool {
        matches!(
            self,
            Wakeup::ApplicationActive | Wakeup::ApplicationActiveLong | Wakeup::ApplicationFocused
        )
    }

    /// Focus fires on every window switch and must not arm a probe.
    pub fn reaches_supervisor(self) -> bool {
        self != Wakeup::ApplicationFocused
    }
}
