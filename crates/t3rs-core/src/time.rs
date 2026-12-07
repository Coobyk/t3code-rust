//! Pure ISO-8601 timestamp arithmetic.
//!
//! Contracts carry timestamps as ISO strings. Decisions compare instants, so
//! this module converts between those strings and epoch milliseconds without
//! reading a clock: callers pass "now" in.

/// Parses an ISO-8601 timestamp (`YYYY-MM-DDTHH:MM[:SS[.fff]]` followed by
/// `Z` or a `±HH:MM` offset; a bare date is midnight UTC) to epoch milliseconds.
pub fn parse_iso_millis(value: &str) -> Option<i64> {
    let bytes = value.trim().as_bytes();
    let digits = |from: usize, len: usize| -> Option<i64> {
        let slice = bytes.get(from..from + len)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse().ok()
    };
    let year = digits(0, 4)?;
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let month = digits(5, 2)?;
    let day = digits(8, 2)?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let date_millis = days_from_civil(year, month, day) * 86_400_000;
    if bytes.len() == 10 {
        return Some(date_millis);
    }
    if !matches!(bytes.get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let hour = digits(11, 2)?;
    if bytes.get(13) != Some(&b':') {
        return None;
    }
    let minute = digits(14, 2)?;
    let mut index = 16;
    let mut second = 0;
    let mut millis = 0;
    if bytes.get(index) == Some(&b':') {
        second = digits(index + 1, 2)?;
        index += 3;
        if bytes.get(index) == Some(&b'.') {
            index += 1;
            let start = index;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
            if index == start {
                return None;
            }
            let mut scale = 100;
            for digit in &bytes[start..index.min(start + 3)] {
                millis += i64::from(digit - b'0') * scale;
                scale /= 10;
            }
        }
    }
    if hour > 24
        || minute > 59
        || second > 59
        || (hour == 24 && (minute, second, millis) != (0, 0, 0))
    {
        return None;
    }
    let offset_minutes = match bytes.get(index) {
        Some(b'Z' | b'z') if index + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            let offset_hour = digits(index + 1, 2)?;
            let rest = index + 3;
            let offset_minute = match bytes.get(rest) {
                None => 0,
                Some(b':') if rest + 3 == bytes.len() => digits(rest + 1, 2)?,
                Some(_) if rest + 2 == bytes.len() => digits(rest, 2)?,
                _ => return None,
            };
            let total = offset_hour * 60 + offset_minute;
            if *sign == b'-' {
                -total
            } else {
                total
            }
        }
        _ => return None,
    };
    Some(
        date_millis + hour * 3_600_000 + minute * 60_000 + second * 1000 + millis
            - offset_minutes * 60_000,
    )
}

/// Formats epoch milliseconds the way upstream `DateTime.formatIso` does.
pub fn format_iso_millis(epoch_millis: i64) -> String {
    let days = epoch_millis.div_euclid(86_400_000);
    let rem = epoch_millis.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1000 % 60,
        rem % 1000
    )
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_round_trip() {
        assert_eq!(parse_iso_millis("1970-01-01T00:00:00.000Z"), Some(0));
        let millis = parse_iso_millis("2026-02-28T23:59:59.123Z").unwrap();
        assert_eq!(format_iso_millis(millis), "2026-02-28T23:59:59.123Z");
        assert_eq!(format_iso_millis(millis + 877), "2026-03-01T00:00:00.000Z");
        assert_eq!(format_iso_millis(-1), "1969-12-31T23:59:59.999Z");
    }

    #[test]
    fn applies_offsets_and_rejects_garbage() {
        assert_eq!(
            parse_iso_millis("2024-02-29T12:00:00+02:00"),
            parse_iso_millis("2024-02-29T10:00:00Z")
        );
        assert_eq!(
            parse_iso_millis("2024-02-29"),
            parse_iso_millis("2024-02-29T00:00Z")
        );
        for bad in [
            "",
            "tomorrow",
            "2023-02-29T00:00:00Z",
            "2024-01-01T00:00:00",
            "2024-13-01",
        ] {
            assert_eq!(parse_iso_millis(bad), None, "{bad}");
        }
    }
}
