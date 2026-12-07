//! Redaction of provider failure text before it reaches a client.
//!
//! Provider output can quote URLs with credentials, bearer tokens and API
//! keys; only the shape of the message is safe to show.

const SECRET_KEYS: &[&str] = &[
    "accesstoken",
    "access_token",
    "access-token",
    "apikey",
    "api_key",
    "api-key",
    "authorization",
    "credential",
    "password",
    "secret",
    "token",
];

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn replace_unsafe_control_characters(value: &str) -> String {
    value
        .chars()
        .map(|c| match c as u32 {
            0x00..=0x08 | 0x0b..=0x0c | 0x0e..=0x1f | 0x7f => ' ',
            _ => c,
        })
        .collect()
}

fn redact_url(candidate: &str) -> String {
    let trailing_len = candidate
        .chars()
        .rev()
        .take_while(|c| matches!(c, ')' | ',' | '.' | ';' | '!' | '?'))
        .count();
    let (url, trailing) = candidate.split_at(candidate.len() - trailing_len);
    let Some((scheme, rest)) = url.split_once("://") else {
        return format!("[REDACTED_URL]{trailing}");
    };
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let (authority, path) = match rest.find('/') {
        Some(index) => rest.split_at(index),
        None => (rest, "/"),
    };
    let host = authority.rsplit('@').next().unwrap_or("");
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']' | '_' | '%'))
    {
        return format!("[REDACTED_URL]{trailing}");
    }
    format!(
        "{}://{}{}{}",
        scheme.to_ascii_lowercase(),
        host.to_ascii_lowercase(),
        path,
        trailing
    )
}

fn redact_urls(value: &str) -> String {
    let lower = value.to_ascii_lowercase();
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < value.len() {
        let rest = &lower[index..];
        let scheme_len = if rest.starts_with("https://") {
            8
        } else if rest.starts_with("http://") {
            7
        } else {
            0
        };
        let at_boundary = value[..index]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word(c));
        if scheme_len > 0 && at_boundary {
            let end = value[index..]
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
                .map_or(value.len(), |offset| index + offset);
            if end > index + scheme_len {
                out.push_str(&redact_url(&value[index..end]));
                index = end;
                continue;
            }
        }
        let ch = value[index..].chars().next().expect("in bounds");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn redact_auth_schemes(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < value.len() {
        let rest = &value[index..];
        let at_boundary = value[..index]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word(c));
        let scheme = ["bearer", "basic"].into_iter().find(|scheme| {
            rest.len() > scheme.len()
                && rest.is_char_boundary(scheme.len())
                && rest[..scheme.len()].eq_ignore_ascii_case(scheme)
        });
        if let (true, Some(scheme)) = (at_boundary, scheme) {
            let after = &rest[scheme.len()..];
            let spaces = after.len() - after.trim_start().len();
            let token = &after[spaces..];
            let token_len = token
                .find(|c: char| c.is_whitespace() || c == ',' || c == ';')
                .unwrap_or(token.len());
            if spaces > 0 && token_len > 0 {
                out.push_str(&rest[..scheme.len()]);
                out.push_str(" [REDACTED]");
                index += scheme.len() + spaces + token_len;
                continue;
            }
        }
        let ch = rest.chars().next().expect("in bounds");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn key_is_secret(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_KEYS.iter().any(|suffix| lower.ends_with(suffix))
}

/// `key: value`, `key=value`, `"key": "value"` where the key names a secret.
fn redact_assignments(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        let starts_key = (is_word(c) || c == '-')
            && (index == 0 || !(is_word(chars[index - 1]) || chars[index - 1] == '-'));
        if !starts_key {
            out.push(c);
            index += 1;
            continue;
        }
        let mut key_end = index;
        while key_end < chars.len() && (is_word(chars[key_end]) || chars[key_end] == '-') {
            key_end += 1;
        }
        let key: String = chars[index..key_end].iter().collect();
        let quoted_key = index > 0
            && matches!(chars[index - 1], '"' | '\'')
            && key_end < chars.len()
            && chars[key_end] == chars[index - 1];
        let mut cursor = if quoted_key { key_end + 1 } else { key_end };
        while cursor < chars.len() && chars[cursor].is_whitespace() {
            cursor += 1;
        }
        let separator = chars.get(cursor).copied();
        let is_assignment = match separator {
            Some(':') => true,
            Some('=') => !quoted_key,
            _ => false,
        };
        if !key_is_secret(&key) || !is_assignment {
            out.extend(&chars[index..key_end]);
            index = key_end;
            continue;
        }
        cursor += 1;
        while cursor < chars.len() && chars[cursor].is_whitespace() {
            cursor += 1;
        }
        let (value_end, quote) = match chars.get(cursor) {
            Some(&q @ ('"' | '\'')) => match chars[cursor + 1..].iter().position(|&ch| ch == q) {
                Some(offset) => (cursor + 1 + offset + 1, Some(q)),
                None => (chars.len(), None),
            },
            _ => {
                let mut end = cursor;
                while end < chars.len()
                    && !chars[end].is_whitespace()
                    && !matches!(chars[end], ',' | ';')
                {
                    end += 1;
                }
                (end, None)
            }
        };
        if value_end == cursor {
            out.extend(&chars[index..key_end]);
            index = key_end;
            continue;
        }
        out.extend(&chars[index..cursor]);
        match (quoted_key, quote) {
            (true, Some(q)) => {
                out.push(q);
                out.push_str("[REDACTED]");
                out.push(q);
            }
            _ => out.push_str("[REDACTED]"),
        }
        index = value_end;
    }
    out
}

fn redact_sk_keys(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < chars.len() {
        let boundary = index == 0 || !is_word(chars[index - 1]);
        if boundary && chars[index..].starts_with(&['s', 'k', '-']) {
            let mut end = index + 3;
            while end < chars.len()
                && (chars[end].is_ascii_alphanumeric() || matches!(chars[end], '_' | '-'))
            {
                end += 1;
            }
            if end - (index + 3) >= 16 {
                out.push_str("[REDACTED]");
                index = end;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

pub fn redact_provider_failure_text(value: &str) -> String {
    let value = replace_unsafe_control_characters(value);
    let value = redact_urls(&value);
    let value = redact_auth_schemes(&value);
    let value = redact_assignments(&value);
    redact_sk_keys(&value).trim().to_owned()
}

/// Redacts, then truncates to `max_len` UTF-16 code units with a trailing ellipsis.
pub fn bounded_text(value: &str, max_len: usize) -> String {
    let redacted = redact_provider_failure_text(value);
    if redacted.encode_utf16().count() <= max_len {
        return redacted;
    }
    let mut out = String::new();
    let mut units = 0;
    for ch in redacted.chars() {
        let width = ch.len_utf16();
        if units + width > max_len.saturating_sub(1) {
            break;
        }
        units += width;
        out.push(ch);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_url_credentials_query_and_fragment() {
        assert_eq!(
            redact_provider_failure_text("see https://user:pw@Example.com/a/b?token=abc#frag)."),
            "see https://example.com/a/b)."
        );
        assert_eq!(
            redact_provider_failure_text("bad http://?x"),
            "bad [REDACTED_URL]"
        );
    }

    #[test]
    fn redacts_bearer_assignments_and_sk_keys() {
        assert_eq!(
            redact_provider_failure_text("Authorization: Bearer abc.def, next"),
            "Authorization: [REDACTED] [REDACTED], next"
        );
        assert_eq!(
            redact_provider_failure_text("sent Bearer abc.def; ok"),
            "sent Bearer [REDACTED]; ok"
        );
        assert_eq!(
            redact_provider_failure_text(r#"{"api_key": "abc123", "model": "x"}"#),
            r#"{"api_key": "[REDACTED]", "model": "x"}"#
        );
        assert_eq!(
            redact_provider_failure_text("OPENAI_API_KEY=sk-1234 password: hunter2"),
            "OPENAI_API_KEY=[REDACTED] password: [REDACTED]"
        );
        assert_eq!(
            redact_provider_failure_text("key sk-abcdefghijklmnop1234 used"),
            "key [REDACTED] used"
        );
        assert_eq!(
            redact_provider_failure_text("sk-short stays"),
            "sk-short stays"
        );
    }

    #[test]
    fn replaces_control_characters_but_keeps_newlines() {
        assert_eq!(redact_provider_failure_text("a\u{1}b\nc\td"), "a b\nc\td");
    }

    #[test]
    fn bounds_by_utf16_units_without_splitting_surrogates() {
        assert_eq!(bounded_text("abcdef", 4), "abc…");
        assert_eq!(bounded_text("ab😀cd", 4), "ab…");
        assert_eq!(bounded_text("abc", 4), "abc");
    }
}
