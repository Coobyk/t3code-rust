//! Injected time source so adapters stay deterministic under test.

use std::sync::atomic::{AtomicI64, Ordering};

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};
use t3rs_contracts::DateTimeUtc;

pub trait Clock: Send + Sync {
    fn now_millis(&self) -> i64;

    /// ISO-8601 UTC with millisecond precision, as upstream `DateTime.formatIso`.
    fn now(&self) -> DateTimeUtc {
        format_iso_millis(self.now_millis())
    }
}

pub fn format_iso_millis(millis: i64) -> DateTimeUtc {
    Utc.timestamp_millis_opt(millis)
        .single()
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Parses any RFC 3339 timestamp and re-renders it in the canonical form.
pub fn normalize_iso(value: &str) -> Option<DateTimeUtc> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| format_iso_millis(parsed.timestamp_millis()))
}

pub fn parse_iso_millis(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_millis(&self) -> i64 {
        // The workspace builds chrono without its `clock` feature.
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64)
    }
}

/// Advances one millisecond per read so event order is visible in timestamps.
#[derive(Debug)]
pub struct ManualClock(AtomicI64);

impl ManualClock {
    pub fn new(start_millis: i64) -> Self {
        Self(AtomicI64::new(start_millis))
    }

    pub fn advance(&self, millis: i64) {
        self.0.fetch_add(millis, Ordering::SeqCst);
    }
}

impl Default for ManualClock {
    fn default() -> Self {
        // 2026-01-01T00:00:00.000Z
        Self::new(1_767_225_600_000)
    }
}

impl Clock for ManualClock {
    fn now_millis(&self) -> i64 {
        self.0.fetch_add(1, Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_normalizes_iso() {
        assert_eq!(format_iso_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            normalize_iso("2026-01-01T01:00:00+01:00").as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
        assert_eq!(normalize_iso("soon"), None);
        let clock = ManualClock::default();
        assert_eq!(clock.now(), "2026-01-01T00:00:00.000Z");
        assert_eq!(clock.now(), "2026-01-01T00:00:00.001Z");
    }
}
