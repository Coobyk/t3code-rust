//! Durations as workflow authors write them (`"5 minutes"`, `"2 seconds"`).

use std::time::Duration;

/// A duration given either as text or as milliseconds.
#[derive(Debug, Clone, PartialEq)]
pub enum DurationInput {
    Text(String),
    Millis(f64),
    /// No end: a wait without a timeout, a signal kept for ever.
    Infinite,
}

impl From<&str> for DurationInput {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}
impl From<String> for DurationInput {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}
impl From<u64> for DurationInput {
    fn from(value: u64) -> Self {
        Self::Millis(value as f64)
    }
}
impl From<Duration> for DurationInput {
    fn from(value: Duration) -> Self {
        Self::Millis(value.as_secs_f64() * 1000.0)
    }
}

/// What a [`DurationInput`] reads as.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Span {
    Finite(Duration),
    Infinite,
}

impl Span {
    pub fn finite(self) -> Option<Duration> {
        match self {
            Span::Finite(duration) => Some(duration),
            Span::Infinite => None,
        }
    }
}

fn unit_millis(unit: &str) -> Option<f64> {
    Some(match unit {
        "nano" | "nanos" => 1e-6,
        "micro" | "micros" => 1e-3,
        "milli" | "millis" => 1.0,
        "second" | "seconds" => 1_000.0,
        "minute" | "minutes" => 60_000.0,
        "hour" | "hours" => 3_600_000.0,
        "day" | "days" => 86_400_000.0,
        "week" | "weeks" => 604_800_000.0,
        _ => return None,
    })
}

/// Reads a duration, or `None` for text that is not one. Negative lengths read as zero.
pub fn parse_duration(input: &DurationInput) -> Option<Span> {
    let millis = match input {
        DurationInput::Infinite => return Some(Span::Infinite),
        DurationInput::Millis(millis) => *millis,
        DurationInput::Text(text) => {
            let text = text.trim();
            if text == "Infinity" {
                return Some(Span::Infinite);
            }
            let mut parts = text.split_whitespace();
            let amount: f64 = parts.next()?.parse().ok()?;
            let unit = unit_millis(parts.next()?)?;
            if parts.next().is_some() {
                return None;
            }
            amount * unit
        }
    };
    if millis.is_nan() {
        return None;
    }
    if millis == f64::INFINITY {
        return Some(Span::Infinite);
    }
    Some(Span::Finite(Duration::from_secs_f64(
        millis.max(0.0) / 1000.0,
    )))
}

fn shown(input: &DurationInput) -> String {
    match input {
        DurationInput::Text(text) => serde_json::Value::String(text.clone()).to_string(),
        DurationInput::Millis(millis) => millis.to_string(),
        DurationInput::Infinite => "Infinity".to_owned(),
    }
}

/// The duration `input` is, or an error that names `what` and shows one that reads.
pub fn duration_of(what: &str, input: &DurationInput) -> Result<Span, String> {
    parse_duration(input).ok_or_else(|| {
        format!(
            "{what} cannot read {} as a duration. Write one such as \"5 minutes\".",
            shown(input)
        )
    })
}

/// A length in words, largest unit first (`1h 30m`).
pub fn format_duration(duration: Duration) -> String {
    let mut millis = duration.as_millis();
    if millis == 0 {
        return "0".to_owned();
    }
    let mut parts = Vec::new();
    for (unit, size) in [
        ("d", 86_400_000u128),
        ("h", 3_600_000),
        ("m", 60_000),
        ("s", 1_000),
    ] {
        if millis >= size {
            parts.push(format!("{}{unit}", millis / size));
            millis %= size;
        }
    }
    if millis > 0 {
        parts.push(format!("{millis}ms"));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_text_and_millis() {
        assert_eq!(
            parse_duration(&"5 minutes".into()),
            Some(Span::Finite(Duration::from_secs(300)))
        );
        assert_eq!(
            parse_duration(&"1.5 seconds".into()),
            Some(Span::Finite(Duration::from_millis(1500)))
        );
        assert_eq!(
            parse_duration(&250u64.into()),
            Some(Span::Finite(Duration::from_millis(250)))
        );
        assert_eq!(parse_duration(&"Infinity".into()), Some(Span::Infinite));
        assert_eq!(parse_duration(&"soon".into()), None);
        assert_eq!(parse_duration(&"5 fortnights".into()), None);
    }

    #[test]
    fn names_what_could_not_be_read() {
        assert_eq!(
            duration_of("sleep(\"nap\")", &"a while".into()).unwrap_err(),
            "sleep(\"nap\") cannot read \"a while\" as a duration. Write one such as \"5 minutes\"."
        );
    }

    #[test]
    fn formats_largest_unit_first() {
        assert_eq!(format_duration(Duration::from_secs(5400)), "1h 30m");
        assert_eq!(format_duration(Duration::from_millis(60_000)), "1m");
    }
}
