//! ISO timestamps and an injectable clock.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};

/// Milliseconds since the Unix epoch, or `None` when `value` is not an RFC 3339 time.
pub fn parse_iso_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|time| time.timestamp_millis())
}

/// `YYYY-MM-DDTHH:MM:SS.mmmZ`, the form upstream `DateTime.formatIso` writes.
pub fn format_iso_ms(ms: i64) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Rewrites an RFC 3339 time into the canonical UTC millisecond form.
pub fn normalize_iso(value: &str) -> Option<String> {
    parse_iso_ms(value).map(format_iso_ms)
}

/// Wall-clock time source. Services take one so tests control time.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;

    fn now_iso(&self) -> String {
        format_iso_ms(self.now_ms())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        Utc::now().timestamp_millis()
    }
}

/// A clock tests move by hand.
#[derive(Debug, Default)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn at_ms(ms: i64) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(ms)))
    }

    pub fn at_iso(iso: &str) -> Arc<Self> {
        Self::at_ms(parse_iso_ms(iso).expect("valid ISO time"))
    }

    pub fn set_ms(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst);
    }

    pub fn advance_ms(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub type SharedClock = Arc<dyn Clock>;

pub fn system_clock() -> SharedClock {
    Arc::new(SystemClock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_offsets_to_utc_millis() {
        assert_eq!(
            normalize_iso("2026-06-22T14:00:00+02:00").as_deref(),
            Some("2026-06-22T12:00:00.000Z")
        );
        assert_eq!(normalize_iso("soon"), None);
        let clock = ManualClock::at_iso("2026-06-22T12:00:00.000Z");
        clock.advance_ms(1_500);
        assert_eq!(clock.now_iso(), "2026-06-22T12:00:01.500Z");
    }
}
