//! Per-host rate-limit pauses shared by every request to a forge.

use std::collections::HashMap;
use std::sync::Mutex;

use chrono::DateTime;
use t3rs_contracts::SourceControlProviderKind;

const FALLBACK_COOLDOWN_MS: u64 = 30_000;
const MAX_FALLBACK_COOLDOWN_MS: u64 = 15 * 60_000;
/// Keys are provider, host and credential scope, so this is far above real use; it only bounds a
/// caller that feeds unbounded hosts.
const MAX_ENTRIES: usize = 1024;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RateLimitKey {
    pub provider: SourceControlProviderKind,
    pub host: String,
    /// Separates quotas of different credentials on one host; empty for the default credential.
    pub credential_scope: String,
}

impl RateLimitKey {
    pub fn new(provider: SourceControlProviderKind, host: &str) -> Self {
        Self {
            provider,
            host: host.to_owned(),
            credential_scope: String::new(),
        }
    }

    fn normalized(&self) -> (String, String, String) {
        (
            self.provider.as_str().to_owned(),
            self.host.trim().to_lowercase(),
            self.credential_scope.clone(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{provider} requests to {host} are paused until the rate limit resets.")]
pub struct SourceControlRateLimitPausedError {
    pub provider: String,
    pub host: String,
    /// Milliseconds since the epoch.
    pub retry_at: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Entry {
    attempt: u32,
    generation: u64,
    retry_at: u64,
}

/// Time is passed in so callers own the clock. A `check` returns a lease: the generation the
/// request was made under, which later reports carry so a stale answer cannot undo a newer pause.
#[derive(Debug, Default)]
pub struct SourceControlRateLimit {
    entries: Mutex<HashMap<(String, String, String), Entry>>,
}

fn fallback_cooldown_ms(attempt: u32) -> u64 {
    FALLBACK_COOLDOWN_MS
        .saturating_mul(
            1u64.checked_shl(attempt.saturating_sub(1))
                .unwrap_or(u64::MAX),
        )
        .min(MAX_FALLBACK_COOLDOWN_MS)
}

/// `Retry-After` as seconds or an HTTP date, as milliseconds since the epoch.
pub fn retry_at_from_header(value: Option<&str>, now: u64) -> Option<u64> {
    let normalized = value?.trim();
    if !normalized.is_empty() && normalized.bytes().all(|byte| byte.is_ascii_digit()) {
        let seconds = normalized.parse::<u64>().ok()?;
        return now
            .checked_add(seconds.checked_mul(1_000)?)
            .filter(|retry_at| *retry_at <= MAX_SAFE_INTEGER);
    }
    let millis = httpdate::parse_http_date(normalized)
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .or_else(|| {
            DateTime::parse_from_rfc3339(normalized)
                .ok()
                .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
        })?;
    (millis > now).then_some(millis)
}

impl SourceControlRateLimit {
    pub fn new() -> Self {
        Self::default()
    }

    /// The lease to report back with. Interactive requests pass `allow_paused` to use reserved
    /// quota and bypass pauses caused by background reads.
    pub fn check(
        &self,
        key: &RateLimitKey,
        now: u64,
        allow_paused: bool,
    ) -> Result<u64, SourceControlRateLimitPausedError> {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = entries.get(&key.normalized()).copied();
        match entry {
            Some(entry) if entry.retry_at > now && !allow_paused => {
                Err(SourceControlRateLimitPausedError {
                    provider: key.provider.as_str().to_owned(),
                    host: key.host.trim().to_lowercase(),
                    retry_at: entry.retry_at,
                })
            }
            _ => Ok(entry.map_or(0, |entry| entry.generation)),
        }
    }

    pub fn record_rate_limit(
        &self,
        key: &RateLimitKey,
        lease: u64,
        retry_at: Option<u64>,
        now: u64,
    ) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let normalized = key.normalized();
        let previous = entries.get(&normalized).copied();
        if let Some(previous) = previous.filter(|previous| previous.generation > lease) {
            // A stale report never starts a pause, but a later reset time extends a live one.
            if previous.retry_at <= now && retry_at.is_none_or(|retry_at| retry_at <= now) {
                return;
            }
            if let Some(retry_at) = retry_at.filter(|retry_at| *retry_at > previous.retry_at) {
                entries.insert(
                    normalized,
                    Entry {
                        retry_at,
                        ..previous
                    },
                );
            }
            return;
        }
        let attempt = previous.map_or(0, |previous| previous.attempt) + 1;
        let proposed = retry_at
            .filter(|retry_at| *retry_at > now)
            .unwrap_or(now + fallback_cooldown_ms(attempt));
        let retry_at = match previous {
            Some(previous) if previous.retry_at > now => previous.retry_at.max(proposed),
            _ => proposed,
        };
        if entries.len() >= MAX_ENTRIES && !entries.contains_key(&normalized) {
            entries.retain(|_, entry| entry.retry_at > now);
            if entries.len() >= MAX_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(
            normalized,
            Entry {
                attempt,
                generation: previous
                    .map_or(0, |previous| previous.generation)
                    .max(lease)
                    + 1,
                retry_at,
            },
        );
    }

    pub fn record_success(&self, key: &RateLimitKey, lease: u64, now: u64) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = entries.get_mut(&key.normalized()) {
            if entry.generation == lease && entry.retry_at <= now {
                *entry = Entry {
                    attempt: 0,
                    generation: entry.generation,
                    retry_at: 0,
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::provider_kind;

    fn key() -> RateLimitKey {
        RateLimitKey::new(provider_kind("github"), " GitHub.com ")
    }

    #[test]
    fn reads_retry_after() {
        assert_eq!(retry_at_from_header(Some(" 120 "), 1_000), Some(121_000));
        assert_eq!(
            retry_at_from_header(Some("Wed, 21 Oct 2015 07:28:00 GMT"), 0),
            Some(1_445_412_480_000)
        );
        assert_eq!(
            retry_at_from_header(Some("Wed, 21 Oct 2015 07:28:00 GMT"), 1_445_412_480_000),
            None
        );
        assert_eq!(retry_at_from_header(Some("soon"), 0), None);
        assert_eq!(retry_at_from_header(Some("99999999999999999999"), 0), None);
        assert_eq!(retry_at_from_header(None, 0), None);
    }

    #[test]
    fn pauses_until_the_reset_and_lets_interactive_requests_through() {
        let limit = SourceControlRateLimit::new();
        assert_eq!(limit.check(&key(), 0, false), Ok(0));
        limit.record_rate_limit(&key(), 0, Some(5_000), 0);
        let paused = limit.check(&key(), 1_000, false).unwrap_err();
        assert_eq!(
            (paused.host.as_str(), paused.retry_at),
            ("github.com", 5_000)
        );
        assert_eq!(
            paused.to_string(),
            "github requests to github.com are paused until the rate limit resets."
        );
        assert_eq!(limit.check(&key(), 1_000, true), Ok(1));
        assert_eq!(limit.check(&key(), 5_000, false), Ok(1));
    }

    #[test]
    fn fallback_cooldown_doubles_and_caps() {
        let limit = SourceControlRateLimit::new();
        let mut now = 0;
        let mut waits = Vec::new();
        for _ in 0..7 {
            let lease = limit.check(&key(), now, true).unwrap();
            limit.record_rate_limit(&key(), lease, None, now);
            let retry_at = limit.check(&key(), now, false).unwrap_err().retry_at;
            waits.push(retry_at - now);
            now = retry_at;
        }
        assert_eq!(
            waits,
            [30_000, 60_000, 120_000, 240_000, 480_000, 900_000, 900_000]
        );
    }

    #[test]
    fn success_resets_only_under_the_current_lease() {
        let limit = SourceControlRateLimit::new();
        limit.record_rate_limit(&key(), 0, Some(1_000), 0);
        // A request leased before the pause finishing late does not clear the attempt count.
        limit.record_success(&key(), 0, 2_000);
        limit.record_rate_limit(&key(), 1, None, 2_000);
        assert_eq!(
            limit.check(&key(), 2_000, false).unwrap_err().retry_at,
            62_000
        );
        limit.record_success(&key(), 2, 62_000);
        limit.record_rate_limit(&key(), 2, None, 62_000);
        assert_eq!(
            limit.check(&key(), 62_000, false).unwrap_err().retry_at,
            92_000
        );
    }

    #[test]
    fn stale_reports_extend_but_never_start_a_pause() {
        let limit = SourceControlRateLimit::new();
        limit.record_rate_limit(&key(), 0, Some(1_000), 0);
        limit.record_rate_limit(&key(), 0, Some(3_000), 500);
        assert_eq!(limit.check(&key(), 500, false).unwrap_err().retry_at, 3_000);
        limit.record_rate_limit(&key(), 0, None, 4_000);
        assert_eq!(limit.check(&key(), 4_000, false), Ok(1));
    }

    #[test]
    fn credentials_have_separate_quotas() {
        let limit = SourceControlRateLimit::new();
        limit.record_rate_limit(&key(), 0, Some(1_000), 0);
        let other = RateLimitKey {
            credential_scope: "app".into(),
            ..key()
        };
        assert_eq!(limit.check(&other, 0, false), Ok(0));
    }
}
