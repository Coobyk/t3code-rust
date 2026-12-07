//! Timestamp columns: ISO-8601 UTC text with millisecond precision.
//!
//! SQL compares these columns as text (`expires_at > ?`), so every writer must produce exactly
//! this form.

use chrono::{DateTime, SecondsFormat, Utc};

use crate::error::{StoreError, StoreResult};

/// `2026-01-02T03:04:05.678Z`.
pub fn format_iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn parse_iso(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

pub(crate) fn decode_iso(value: &str, operation: &str, field: &str) -> StoreResult<DateTime<Utc>> {
    parse_iso(value)
        .ok_or_else(|| StoreError::decode(operation, format!("{field} is not a UTC timestamp")))
}

pub(crate) fn decode_optional_iso(
    value: Option<&str>,
    operation: &str,
    field: &str,
) -> StoreResult<Option<DateTime<Utc>>> {
    value
        .map(|value| decode_iso(value, operation, field))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_with_millisecond_precision_and_z() {
        let value = parse_iso("2026-01-02T03:04:05.678901+00:00").unwrap();
        assert_eq!(format_iso(value), "2026-01-02T03:04:05.678Z");
        assert_eq!(parse_iso("not a date"), None);
    }
}
