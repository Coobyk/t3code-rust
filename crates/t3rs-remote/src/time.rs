//! Injected time: every store takes a [`Clock`] so expiry rules are testable.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, TimeZone, Utc};

/// Milliseconds since the Unix epoch.
pub type EpochMillis = i64;

pub const SECOND_MS: i64 = 1_000;
pub const MINUTE_MS: i64 = 60 * SECOND_MS;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;

pub trait Clock: Send + Sync + 'static {
    fn now_millis(&self) -> EpochMillis;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_millis(&self) -> EpochMillis {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// A clock that only moves when told to. Used by tests and deterministic fakes.
#[derive(Debug, Clone)]
pub struct ManualClock(Arc<AtomicI64>);

impl ManualClock {
    pub fn new(now: EpochMillis) -> Self {
        Self(Arc::new(AtomicI64::new(now)))
    }

    pub fn set(&self, now: EpochMillis) {
        self.0.store(now, Ordering::SeqCst);
    }

    pub fn advance(&self, millis: i64) {
        self.0.fetch_add(millis, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_millis(&self) -> EpochMillis {
        self.0.load(Ordering::SeqCst)
    }
}

/// A clock that follows the tokio timer, so paused-time tests move the clock and sleeps together.
#[derive(Debug, Clone)]
pub struct TokioClock {
    base: EpochMillis,
    start: tokio::time::Instant,
}

impl TokioClock {
    pub fn starting_at(base: EpochMillis) -> Self {
        Self {
            base,
            start: tokio::time::Instant::now(),
        }
    }
}

impl Clock for TokioClock {
    fn now_millis(&self) -> EpochMillis {
        self.base + self.start.elapsed().as_millis() as i64
    }
}

pub type SharedClock = Arc<dyn Clock>;

pub fn system_clock() -> SharedClock {
    Arc::new(SystemClock)
}

/// The wire form of a timestamp: ISO-8601 UTC with millisecond precision.
pub fn format_iso(millis: EpochMillis) -> String {
    match Utc.timestamp_millis_opt(millis).single() {
        Some(value) => value.to_rfc3339_opts(SecondsFormat::Millis, true),
        None => String::from("1970-01-01T00:00:00.000Z"),
    }
}

pub fn parse_iso(value: &str) -> Option<EpochMillis> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc).timestamp_millis())
}

/// Upstream `DateTime.make(number)`: only finite instants inside the JS date range are valid.
pub fn is_valid_epoch_millis(value: f64) -> bool {
    value.is_finite() && value.abs() <= 8.64e15
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_round_trips_with_millis() {
        let iso = format_iso(1_700_000_000_123);
        assert_eq!(iso, "2023-11-14T22:13:20.123Z");
        assert_eq!(parse_iso(&iso), Some(1_700_000_000_123));
        assert_eq!(parse_iso("nope"), None);
    }
}
