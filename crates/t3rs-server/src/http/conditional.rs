//! Conditional request matching (RFC 9110 §13.1) and weak file validators.

use chrono::{DateTime, Utc};

fn strip_weak(value: &str) -> &str {
    match value.get(..2) {
        Some(prefix) if prefix.eq_ignore_ascii_case("W/") => &value[2..],
        _ => value,
    }
}

/// Weak comparison of `If-None-Match` against the response's entity tag.
pub fn matches_if_none_match(if_none_match: Option<&str>, etag: Option<&str>) -> bool {
    let (Some(if_none_match), Some(etag)) = (if_none_match, etag) else {
        return false;
    };
    let target = strip_weak(etag.trim());
    if target.is_empty() {
        return false;
    }
    if_none_match.split(',').any(|value| {
        let candidate = value.trim();
        candidate == "*" || strip_weak(candidate) == target
    })
}

fn parse_http_date(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    DateTime::parse_from_rfc2822(value)
        .or_else(|_| DateTime::parse_from_rfc3339(value))
        .ok()
        .map(|date| date.with_timezone(&Utc))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ConditionalHeaders<'a> {
    pub if_none_match: Option<&'a str>,
    pub if_modified_since: Option<&'a str>,
    pub etag: Option<&'a str>,
    pub last_modified: Option<&'a str>,
}

/// Whether the request's validators match, so the response is 304.
pub fn matches_conditional_headers(input: ConditionalHeaders<'_>) -> bool {
    // If-None-Match takes precedence over If-Modified-Since.
    if input.if_none_match.is_some() {
        return matches_if_none_match(input.if_none_match, input.etag);
    }
    let (Some(since), Some(modified)) = (input.if_modified_since, input.last_modified) else {
        return false;
    };
    match (parse_http_date(modified), parse_http_date(since)) {
        (Some(modified), Some(since)) => modified <= since,
        _ => false,
    }
}

/// `W/"<prefix><size hex>-<mtime ms hex>"`.
pub fn weak_file_etag(size: u64, mtime_ms: u128, prefix: &str) -> String {
    format!("W/\"{prefix}{size:x}-{mtime_ms:x}\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_none_match_compares_weakly() {
        assert!(matches_if_none_match(Some("\"a\""), Some("W/\"a\"")));
        assert!(matches_if_none_match(Some("w/\"a\""), Some("\"a\"")));
        assert!(matches_if_none_match(Some("\"x\", \"a\""), Some("\"a\"")));
        assert!(matches_if_none_match(Some("*"), Some("\"a\"")));
        assert!(!matches_if_none_match(Some("\"b\""), Some("\"a\"")));
        assert!(!matches_if_none_match(None, Some("\"a\"")));
        assert!(!matches_if_none_match(Some("*"), None));
        assert!(!matches_if_none_match(Some("*"), Some("W/")));
    }

    #[test]
    fn if_none_match_wins_over_if_modified_since() {
        let date = "Tue, 01 Jan 2030 00:00:00 GMT";
        assert!(!matches_conditional_headers(ConditionalHeaders {
            if_none_match: Some("\"other\""),
            if_modified_since: Some(date),
            etag: Some("\"a\""),
            last_modified: Some(date),
        }));
    }

    #[test]
    fn if_modified_since_compares_dates() {
        let earlier = "Tue, 01 Jan 2030 00:00:00 GMT";
        let later = "Wed, 02 Jan 2030 00:00:00 GMT";
        let check = |since, modified| {
            matches_conditional_headers(ConditionalHeaders {
                if_modified_since: Some(since),
                last_modified: Some(modified),
                ..Default::default()
            })
        };
        assert!(check(later, earlier));
        assert!(check(earlier, earlier));
        assert!(!check(earlier, later));
        assert!(!check("garbage", earlier));
        assert!(!matches_conditional_headers(ConditionalHeaders {
            if_modified_since: Some(later),
            ..Default::default()
        }));
    }

    #[test]
    fn weak_etag_is_hex() {
        assert_eq!(weak_file_etag(255, 4096, "p-"), "W/\"p-ff-1000\"");
    }
}
