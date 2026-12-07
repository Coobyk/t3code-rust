//! Bounded, redacted excerpts of an agent's stderr for error messages.

use std::sync::LazyLock;

use regex::Regex;

const ACP_STDERR_TAIL_MAX_CHARS: usize = 4_096;

static REDACTIONS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"(?i)https?://[^\s]*/pair#[^\s]*", "[pairing-url]"),
        (r"(?i)https?://accounts\.google\.com[^\s]*", "[sign-in-url]"),
        (r"(?i)\bBearer\s+[A-Za-z0-9._\-+=/]+", "Bearer [redacted]"),
        (
            r"(?i)\bAuthorization:\s*Basic\s+\S+",
            "Authorization: Basic [redacted]",
        ),
        (r"(?i)\bx-api-key:\s*\S+", "x-api-key: [redacted]"),
        (
            r"\b(?:sk-[A-Za-z0-9][A-Za-z0-9_-]{7,}|ghp_[A-Za-z0-9]+|xox[a-zA-Z]-[A-Za-z0-9-]+)\b",
            "[redacted]",
        ),
    ]
    .into_iter()
    .map(|(pattern, replacement)| {
        (
            Regex::new(pattern).expect("valid redaction pattern"),
            replacement,
        )
    })
    .collect()
});

/// Appends `chunk`, keeping only the newest characters.
pub fn append_stderr_tail(current: &str, chunk: &str) -> String {
    let mut next = String::with_capacity(current.len() + chunk.len());
    next.push_str(current);
    next.push_str(chunk);
    let count = next.chars().count();
    if count <= ACP_STDERR_TAIL_MAX_CHARS {
        return next;
    }
    next.chars()
        .skip(count - ACP_STDERR_TAIL_MAX_CHARS)
        .collect()
}

/// Removes NULs, home directories and credentials from a stderr excerpt.
pub fn sanitize_stderr_excerpt(text: &str, home_directories: &[String]) -> String {
    let mut result = text.replace('\0', "");
    let mut seen: Vec<&str> = Vec::new();
    for home in home_directories {
        if home.chars().count() > 1 && !seen.contains(&home.as_str()) {
            seen.push(home);
            result = result.replace(home.as_str(), "~");
        }
    }
    for (pattern, replacement) in REDACTIONS.iter() {
        result = pattern.replace_all(&result, *replacement).into_owned();
    }
    result.trim().to_owned()
}

/// The home directories worth redacting on this host.
pub fn host_home_directories() -> Vec<String> {
    ["HOME", "USERPROFILE"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_keeps_newest_characters() {
        let tail = append_stderr_tail(&"a".repeat(4_096), "bc");
        assert_eq!(tail.chars().count(), 4_096);
        assert!(tail.ends_with("abc"));
    }

    #[test]
    fn redacts_secrets_and_home() {
        let text = "\0/home/me/app failed: Bearer abc.def x-api-key: 123 sk-abcdefgh1 \
                    https://accounts.google.com/o/oauth2?x=1 http://host/pair#token ";
        let sanitized = sanitize_stderr_excerpt(text, &["/home/me".to_owned()]);
        assert_eq!(
            sanitized,
            "~/app failed: Bearer [redacted] x-api-key: [redacted] [redacted] [sign-in-url] [pairing-url]"
        );
    }
}
