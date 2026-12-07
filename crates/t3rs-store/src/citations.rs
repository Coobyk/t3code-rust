//! Reading assistant-quote citation links back into plain text.
//!
//! A quote is stored as `[Assistant quote](t3-citation://v1/<env>/<thread>/<message>?…)` with its
//! words percent-encoded in the address; search indexes the words themselves.

use std::sync::LazyLock;

use percent_encoding::percent_decode_str;
use regex::{Captures, Regex};

const CITATION_HREF_PREFIX: &str = "t3-citation://v1/";
const MAX_TEXT_LENGTH: usize = 8_000;
const MAX_COMMENT_LENGTH: usize = 8_000;
const CONTEXT_LENGTH: usize = 32;
const MAX_ID_LENGTH: usize = 4_096;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
// Percent encoding needs up to nine characters per UTF-16 code unit; 1k covers keys and offsets.
const MAX_CITATION_HREF_LENGTH: usize =
    9 * (MAX_TEXT_LENGTH + MAX_COMMENT_LENGTH + 3 * MAX_ID_LENGTH + 2 * CONTEXT_LENGTH) + 1_000;

static CITATION_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[Assistant quote\]\((t3-citation://v1/[^\s)]+)\)")
        .expect("static pattern compiles")
});

struct Citation {
    text: String,
    comment: Option<String>,
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn decode_component(value: &str) -> Option<String> {
    percent_decode_str(value)
        .decode_utf8()
        .ok()
        .map(|decoded| decoded.into_owned())
}

fn valid_id(value: &str) -> bool {
    !value.trim().is_empty() && value.trim() == value && utf16_len(value) <= MAX_ID_LENGTH
}

fn parse_offset(value: &str) -> Option<u64> {
    if value.is_empty() || value.len() > 16 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|number| *number <= MAX_SAFE_INTEGER)
}

fn parse_citation_href(href: &str) -> Option<Citation> {
    if !href.starts_with(CITATION_HREF_PREFIX) || utf16_len(href) > MAX_CITATION_HREF_LENGTH {
        return None;
    }
    let rest = &href[CITATION_HREF_PREFIX.len()..];
    if rest.contains('#') {
        return None;
    }
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() != 3 {
        return None;
    }
    for part in &parts {
        if !valid_id(&decode_component(part)?) {
            return None;
        }
    }
    let params: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    let single = |key: &str| {
        let mut values = params.iter().filter(|(name, _)| name == key);
        let first = values.next()?;
        values.next().is_none().then_some(first.1.as_str())
    };
    let comment = params
        .iter()
        .find(|(name, _)| name == "comment")
        .map(|(_, value)| value.clone());
    if params.len() != 5 + usize::from(comment.is_some()) {
        return None;
    }
    let text = single("text")?;
    let start = parse_offset(single("start")?)?;
    let end = parse_offset(single("end")?)?;
    let prefix = single("prefix")?;
    let suffix = single("suffix")?;
    let valid = !text.is_empty()
        && utf16_len(text) <= MAX_TEXT_LENGTH
        && !text.trim().is_empty()
        && end > start
        && utf16_len(prefix) <= CONTEXT_LENGTH
        && utf16_len(suffix) <= CONTEXT_LENGTH
        && comment
            .as_deref()
            .is_none_or(|comment| utf16_len(comment) <= MAX_COMMENT_LENGTH);
    valid.then(|| Citation {
        text: text.to_owned(),
        comment,
    })
}

/// Replaces every valid citation link with the quoted words and, when present, its comment.
/// Links that do not parse are left as written.
pub fn assistant_citations_to_plain_text(prompt: &str) -> String {
    CITATION_LINK
        .replace_all(
            prompt,
            |captures: &Captures<'_>| match parse_citation_href(&captures[1]) {
                None => captures[0].to_owned(),
                Some(Citation {
                    text,
                    comment: None,
                }) => text,
                Some(Citation {
                    text,
                    comment: Some(comment),
                }) => format!("{text}\nComment: {comment}"),
            },
        )
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_a_citation_with_its_words_and_comment() {
        let link = "[Assistant quote](t3-citation://v1/env/thread/msg?text=hello+world&start=0&end=11&prefix=&suffix=)";
        assert_eq!(
            assistant_citations_to_plain_text(&format!("See {link}.")),
            "See hello world."
        );
        let commented = "[Assistant quote](t3-citation://v1/env/thread/msg?text=hi&start=0&end=2&prefix=&suffix=&comment=why%3F)";
        assert_eq!(
            assistant_citations_to_plain_text(commented),
            "hi\nComment: why?"
        );
    }

    #[test]
    fn keeps_links_that_do_not_parse() {
        for link in [
            "[Assistant quote](t3-citation://v1/env/thread?text=a&start=0&end=1&prefix=&suffix=)",
            "[Assistant quote](t3-citation://v1/e/t/m?text=a&start=1&end=1&prefix=&suffix=)",
            "[Assistant quote](t3-citation://v1/e/t/m?text=a&start=0&end=1&prefix=&suffix=&extra=1)",
            "[Assistant quote](t3-citation://v1/e/t/m?text=a&text=b&start=0&end=1&prefix=&suffix=)",
        ] {
            assert_eq!(assistant_citations_to_plain_text(link), link);
        }
    }
}
