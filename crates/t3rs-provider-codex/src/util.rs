//! Small shared helpers: shell-style argument tokenizing and semver comparison.

use std::cmp::Ordering;

/// Splits a launch-argument string the way a POSIX shell would, without expansion.
pub fn tokenize_cli_args(args: Option<&str>) -> Vec<String> {
    let Some(input) = args else { return Vec::new() };
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut quoted = false;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        let next = chars.get(index + 1).copied();
        if let Some(open) = quote {
            if ch == open {
                quote = None;
                quoted = true;
            } else if ch == '\\' && open == '"' {
                match next {
                    Some(next) if matches!(next, '"' | '\\' | '$' | '`') => {
                        current.push(next);
                        index += 1;
                    }
                    _ => current.push(ch),
                }
            } else {
                current.push(ch);
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            quoted = true;
        } else if matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{c}' | '\u{b}') {
            if !current.is_empty() || quoted {
                tokens.push(std::mem::take(&mut current));
                quoted = false;
            }
        } else if ch == '\\' {
            match next {
                Some(next) if next.is_whitespace() || next == '\'' || next == '"' => {
                    current.push(next);
                    index += 1;
                }
                _ => current.push(ch),
            }
        } else {
            current.push(ch);
        }
        index += 1;
    }
    if !current.is_empty() || quoted {
        tokens.push(current);
    }
    tokens
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Semver {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub prerelease: Vec<String>,
}

fn is_numeric(segment: &str) -> bool {
    !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit())
}

/// Parses `1.2`, `v1.2.3`, `1.2.3-beta.1+build`; missing minor/patch default to 0.
pub fn parse_semver(value: &str) -> Option<Semver> {
    let without_build = value.trim().split('+').next().unwrap_or("");
    let (main, prerelease) = match without_build.split_once('-') {
        Some((main, prerelease)) => (main, prerelease),
        None => (without_build, ""),
    };
    let mut segments: Vec<&str> = main
        .split('.')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .collect();
    while !segments.is_empty() && segments.len() < 3 {
        segments.push("0");
    }
    if segments.len() != 3 {
        return None;
    }
    let major = segments[0].strip_prefix('v').unwrap_or(segments[0]);
    if !segments[1..].iter().all(|segment| is_numeric(segment)) || !is_numeric(major) {
        return None;
    }
    Some(Semver {
        major: major.parse().ok()?,
        minor: segments[1].parse().ok()?,
        patch: segments[2].parse().ok()?,
        prerelease: prerelease
            .split('.')
            .map(str::trim)
            .filter(|segment| !segment.is_empty())
            .map(str::to_owned)
            .collect(),
    })
}

fn compare_prerelease_identifier(left: &str, right: &str) -> Ordering {
    match (is_numeric(left), is_numeric(right)) {
        (true, true) => {
            let left = left.trim_start_matches('0');
            let right = right.trim_start_matches('0');
            left.len().cmp(&right.len()).then_with(|| left.cmp(right))
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => left.cmp(right),
    }
}

/// Orders two versions; unparseable input falls back to string order.
pub fn compare_semver_versions(left: &str, right: &str) -> Ordering {
    let (Some(a), Some(b)) = (parse_semver(left), parse_semver(right)) else {
        return left.cmp(right);
    };
    let core = (a.major, a.minor, a.patch).cmp(&(b.major, b.minor, b.patch));
    if core != Ordering::Equal {
        return core;
    }
    match (a.prerelease.is_empty(), b.prerelease.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    for (left, right) in a.prerelease.iter().zip(&b.prerelease) {
        let order = compare_prerelease_identifier(left, right);
        if order != Ordering::Equal {
            return order;
        }
    }
    a.prerelease.len().cmp(&b.prerelease.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_quotes_and_escapes() {
        assert_eq!(
            tokenize_cli_args(Some(r#"-c 'a b' --x="q \"z\"" e\ f """#)),
            vec!["-c", "a b", "--x=q \"z\"", "e f", ""]
        );
        assert!(tokenize_cli_args(None).is_empty());
        assert!(tokenize_cli_args(Some("   ")).is_empty());
    }

    #[test]
    fn compares_versions() {
        assert_eq!(compare_semver_versions("0.154.0", "0.154"), Ordering::Equal);
        assert_eq!(
            compare_semver_versions("v0.153.9", "0.154.0"),
            Ordering::Less
        );
        assert_eq!(
            compare_semver_versions("1.0.0-alpha.2", "1.0.0-alpha.10"),
            Ordering::Less
        );
        assert_eq!(
            compare_semver_versions("1.0.0-rc.1", "1.0.0"),
            Ordering::Less
        );
        assert!(parse_semver("1.x").is_none());
        assert!(parse_semver("").is_none());
    }
}
