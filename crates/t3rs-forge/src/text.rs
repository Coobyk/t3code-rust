//! JavaScript-compatible text helpers the forge grammars depend on.

use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use url::Url;

/// Everything `encodeURIComponent` escapes.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// `encodeURIComponent`.
pub fn encode_uri_component(value: &str) -> String {
    utf8_percent_encode(value, COMPONENT).to_string()
}

/// `decodeURIComponent`: `None` where JavaScript throws (a malformed escape or invalid UTF-8).
pub fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let valid = index + 2 < bytes.len() + 0
                && bytes.get(index + 1).is_some_and(u8::is_ascii_hexdigit)
                && bytes.get(index + 2).is_some_and(u8::is_ascii_hexdigit);
            if !valid {
                return None;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    percent_decode_str(value)
        .decode_utf8()
        .ok()
        .map(|decoded| decoded.into_owned())
}

/// Decodes one URL path segment, keeping it as written when it is malformed.
pub fn decode_url_path_segment(segment: &str) -> String {
    decode_uri_component(segment).unwrap_or_else(|| segment.to_owned())
}

/// Parses `value` as an `http:` or `https:` URL.
pub fn http_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    is_http(&url).then_some(url)
}

pub fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// `URL.hostname`.
pub fn hostname(url: &Url) -> String {
    url.host_str().unwrap_or_default().to_owned()
}

/// `URL.host`: the hostname and a non-default port.
pub fn host(url: &Url) -> String {
    match url.port() {
        Some(port) => format!("{}:{port}", hostname(url)),
        None => hostname(url),
    }
}

/// `URL.origin` of an HTTP URL.
pub fn origin(url: &Url) -> String {
    format!("{}://{}", url.scheme(), host(url))
}

/// Trims every trailing `/`.
pub fn trim_trailing_slashes(value: &str) -> &str {
    value.trim_end_matches('/')
}

/// Whether `number` is a positive integer JavaScript represents exactly.
pub fn positive_safe_integer(digits: &str) -> Option<u64> {
    const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
    let number = digits.parse::<u64>().ok()?;
    (number > 0 && number <= MAX_SAFE_INTEGER).then_some(number)
}

/// ASCII whitespace as JavaScript's `\s` sees it in the grammars here.
pub fn is_js_space(character: char) -> bool {
    character.is_whitespace() || character == '\u{feff}'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_and_decodes_like_javascript() {
        assert_eq!(encode_uri_component("a (b)/ä"), "a%20(b)%2F%C3%A4");
        assert_eq!(
            decode_uri_component("a%20%28b%29").as_deref(),
            Some("a (b)")
        );
        assert_eq!(decode_uri_component("%"), None);
        assert_eq!(decode_uri_component("%zz"), None);
        assert_eq!(decode_uri_component("%ff"), None);
        assert_eq!(decode_url_path_segment("%zz"), "%zz");
    }

    #[test]
    fn reads_url_parts_like_the_dom() {
        let url = http_url("https://User@Example.com:8443/a/b?x#y").unwrap();
        assert_eq!(hostname(&url), "example.com");
        assert_eq!(host(&url), "example.com:8443");
        assert_eq!(origin(&url), "https://example.com:8443");
        assert_eq!(
            origin(&http_url("https://example.com:443/").unwrap()),
            "https://example.com"
        );
        assert!(http_url("ssh://example.com/a").is_none());
        assert_eq!(positive_safe_integer("0"), None);
        assert_eq!(positive_safe_integer("12"), Some(12));
        assert_eq!(positive_safe_integer("9007199254740993"), None);
    }
}
