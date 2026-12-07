//! Decides when Claude Code's deferred tool search must be forced on.

/// Claude Code's integer parsing for `auto:N`: scientific notation counts only when it is an
/// integer, grouped digits are joined, and anything else is read like `parseInt`.
fn parse_claude_integer(text: &str) -> Option<i64> {
    let value = text.trim();
    if value.chars().count() <= 32 {
        if let Some(number) = scientific_integer(value) {
            return number;
        }
        if let Some(number) = grouped_integer(value) {
            return Some(number);
        }
    }
    parse_int_prefix(value)
}

/// `Some(result)` when the text is scientific notation; the result is `None` for non-integers.
fn scientific_integer(value: &str) -> Option<Option<i64>> {
    let (mantissa, exponent) = value.split_once(['e', 'E'])?;
    let digits = mantissa.strip_prefix(['+', '-']).unwrap_or(mantissa);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let all_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty()) || !all_digits(whole) || !all_digits(fraction) {
        return None;
    }
    let exponent_digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    if exponent_digits.is_empty() || !all_digits(exponent_digits) {
        return None;
    }
    let number: f64 = value.parse().ok()?;
    Some((number.is_finite() && number.fract() == 0.0).then_some(number as i64))
}

fn grouped_integer(value: &str) -> Option<i64> {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    let separator = digits.chars().find(|ch| !ch.is_ascii_digit())?;
    if !['_', ',', '\u{a0}', '\u{202f}', ' '].contains(&separator) {
        return None;
    }
    let groups: Vec<&str> = digits.split(separator).collect();
    let valid = groups.len() >= 2
        && (1..=3).contains(&groups[0].len())
        && groups
            .iter()
            .all(|group| group.bytes().all(|byte| byte.is_ascii_digit()))
        && groups[1..].iter().all(|group| group.len() == 3);
    if !valid {
        return None;
    }
    let magnitude: i64 = groups.concat().parse().ok()?;
    Some(if value.starts_with('-') {
        -magnitude
    } else {
        magnitude
    })
}

fn parse_int_prefix(value: &str) -> Option<i64> {
    let (sign, digits) = match value.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, value.strip_prefix('+').unwrap_or(value)),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    let magnitude: i64 = digits[..end].parse().ok()?;
    Some(sign * magnitude)
}

/// Whether `ENABLE_TOOL_SEARCH` should be overridden to `"true"`.
///
/// Auto tool search sends every MCP schema in full while they fit under a share of the context
/// window, which T3's tools do on large models. `auto:0` already means on and `auto:100` off.
pub fn tool_search_override(value: Option<&str>) -> Option<&'static str> {
    let value = value?;
    if value == "auto" {
        return Some("true");
    }
    let percent = value.strip_prefix("auto:")?;
    // Claude Code treats an unparsable auto:N as auto, and clamps N to 0..100.
    match parse_claude_integer(percent) {
        None => Some("true"),
        Some(percent) => {
            let clamped = percent.clamp(0, 100);
            (clamped > 0 && clamped < 100).then_some("true")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_only_partial_auto() {
        assert_eq!(tool_search_override(None), None);
        assert_eq!(tool_search_override(Some("true")), None);
        assert_eq!(tool_search_override(Some("auto")), Some("true"));
        assert_eq!(tool_search_override(Some("auto:10")), Some("true"));
        assert_eq!(tool_search_override(Some("auto:0")), None);
        assert_eq!(tool_search_override(Some("auto:100")), None);
        assert_eq!(tool_search_override(Some("auto:250")), None);
        assert_eq!(tool_search_override(Some("auto:-3")), None);
        assert_eq!(tool_search_override(Some("auto:abc")), Some("true"));
        assert_eq!(tool_search_override(Some("auto:12px")), Some("true"));
    }

    #[test]
    fn parses_like_claude_code() {
        assert_eq!(parse_claude_integer("5e1"), Some(50));
        assert_eq!(parse_claude_integer("1.5e0"), None);
        assert_eq!(parse_claude_integer("1_000"), Some(1000));
        assert_eq!(parse_claude_integer("1,000,000"), Some(1_000_000));
        assert_eq!(parse_claude_integer("1,00"), Some(1));
        assert_eq!(parse_claude_integer(" 42 "), Some(42));
        assert_eq!(parse_claude_integer(""), None);
    }
}
