//! Response headers and byte ranges for served assets and attachments.

use std::path::Path;

const SVG_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";
/// Opaque origin blocks cookies, storage and API access while allowing scripts.
const HTML_CONTENT_SECURITY_POLICY: &str =
    "sandbox allow-scripts allow-forms allow-popups allow-downloads";

/// The MIME type for a file name, by extension.
pub fn mime_type_for_path(path: &str) -> Option<&'static str> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let (_, extension) = name.rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/vnd.microsoft.icon",
        "bmp" => "image/bmp",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "wasm" => "application/wasm",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => return None,
    })
}

fn is_mime_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_!#$&^.+-".contains(c))
}

/// `type/subtype` with no parameters.
fn is_plain_mime_type(value: &str) -> bool {
    value
        .split_once('/')
        .is_some_and(|(kind, subtype)| is_mime_token(kind) && is_mime_token(subtype))
}

/// XML types render as documents: `*/xml`, `*/xml-*` and `*+xml`.
fn is_xml_document_mime_type(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    value.ends_with("/xml") || value.contains("/xml-") || value.ends_with("+xml")
}

/// Proxies may strip disposition, so document-capable types never download as themselves.
fn is_safe_download_mime_type(value: &str) -> bool {
    is_plain_mime_type(value)
        && !value.trim().eq_ignore_ascii_case("text/html")
        && !is_xml_document_mime_type(value.trim())
}

fn inline_asset_mime_type(path: &str, claimed: Option<&str>) -> String {
    let claimed = claimed
        .and_then(|claimed| claimed.split(';').next())
        .map(|claimed| claimed.trim().to_ascii_lowercase());
    match claimed {
        Some(claimed) if is_plain_mime_type(&claimed) => claimed,
        _ => mime_type_for_path(path)
            .unwrap_or("application/octet-stream")
            .to_owned(),
    }
}

/// `Content-Disposition` for a download, with an ASCII fallback and an
/// RFC 5987 name when the file name needs one.
pub fn download_content_disposition(file_name: Option<&str>) -> String {
    let Some(file_name) = file_name else {
        return "attachment".to_owned();
    };
    let sanitized: String = file_name
        .chars()
        .map(|c| {
            if c.is_control() || c == '"' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect();
    // One underscore per UTF-16 unit, as clients computing the fallback do.
    let ascii: String = sanitized
        .chars()
        .flat_map(|c| {
            let replace = !(' '..='~').contains(&c);
            std::iter::repeat_n(
                if replace { '_' } else { c },
                if replace { c.len_utf16() } else { 1 },
            )
        })
        .collect();
    if ascii == sanitized {
        return format!("attachment; filename=\"{ascii}\"");
    }
    let mut extended = String::new();
    for byte in sanitized.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~".contains(&byte) {
            extended.push(char::from(byte));
        } else {
            extended.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{extended}")
}

#[derive(Debug, Clone, Default)]
pub struct AssetHeaderOptions<'a> {
    pub download: bool,
    pub file_name: Option<&'a str>,
    pub mime_type: Option<&'a str>,
}

/// Headers for an asset; the served type and its sandbox policy come from
/// one answer so they cannot disagree.
pub fn asset_response_headers(
    path: &str,
    options: &AssetHeaderOptions<'_>,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("Cache-Control", "private, max-age=3600".to_owned()),
        ("X-Content-Type-Options", "nosniff".to_owned()),
    ];
    if options.download {
        headers.push((
            "Content-Disposition",
            download_content_disposition(options.file_name),
        ));
        headers.push((
            "Content-Security-Policy",
            "default-src 'none'; sandbox".to_owned(),
        ));
        headers.push((
            "Content-Type",
            match options.mime_type {
                Some(mime) if is_safe_download_mime_type(mime) => mime.to_owned(),
                _ => "application/octet-stream".to_owned(),
            },
        ));
        return headers;
    }
    let mime = inline_asset_mime_type(path, options.mime_type);
    if mime == "text/html" {
        headers.push(("Content-Type", "text/html; charset=utf-8".to_owned()));
        headers.push((
            "Content-Security-Policy",
            HTML_CONTENT_SECURITY_POLICY.to_owned(),
        ));
        return headers;
    }
    if is_xml_document_mime_type(&mime) {
        headers.push((
            "Content-Security-Policy",
            SVG_CONTENT_SECURITY_POLICY.to_owned(),
        ));
    }
    headers.push(("Content-Type", mime));
    headers
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ByteRange {
    Unsatisfiable,
    Range {
        offset: u64,
        bytes_to_read: u64,
        content_range: String,
    },
}

/// Parses a single `bytes=` range against a file size. `None` means the
/// header is ignored and the whole file is served.
pub fn asset_byte_range(header: &str, size: u64) -> Option<ByteRange> {
    let header = header.trim();
    let spec = header
        .get(..6)
        .filter(|unit| unit.eq_ignore_ascii_case("bytes="))
        .map(|_| &header[6..])?;
    let (first, last) = spec.split_once('-')?;
    let digits = |value: &str| value.bytes().all(|b| b.is_ascii_digit());
    if !digits(first) || !digits(last) || (first.is_empty() && last.is_empty()) {
        return None;
    }
    // Positions too large for u64 are past any real file.
    let parse = |value: &str| (!value.is_empty()).then(|| value.parse::<u64>().unwrap_or(u64::MAX));
    let (first, last) = (parse(first), parse(last));
    if let (Some(first), Some(last)) = (first, last) {
        if last < first {
            return None;
        }
    }
    if size == 0 || first.is_some_and(|first| first >= size) || (first.is_none() && last == Some(0))
    {
        return Some(ByteRange::Unsatisfiable);
    }
    let start = match (first, last) {
        (Some(first), _) => first,
        (None, Some(suffix)) => size.saturating_sub(suffix),
        (None, None) => return None,
    };
    let end = match (first, last) {
        (Some(_), Some(last)) if last < size => last,
        _ => size - 1,
    };
    Some(ByteRange::Range {
        offset: start,
        bytes_to_read: end - start + 1,
        content_range: format!("bytes {start}-{end}/{size}"),
    })
}

/// Whether a path's extension is empty, as for a directory-style request.
pub fn has_extension(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.trim_start_matches('.').contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header<'a>(headers: &'a [(&'static str, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn disposition_escapes_and_extends() {
        assert_eq!(download_content_disposition(None), "attachment");
        assert_eq!(
            download_content_disposition(Some("a\"b\\c\n.txt")),
            "attachment; filename=\"a_b_c_.txt\""
        );
        assert_eq!(
            download_content_disposition(Some("é (1)'*.txt")),
            "attachment; filename=\"_ (1)'*.txt\"; filename*=UTF-8''%C3%A9%20%281%29%27%2A.txt"
        );
        assert_eq!(
            download_content_disposition(Some("😀.png")),
            "attachment; filename=\"__.png\"; filename*=UTF-8''%F0%9F%98%80.png"
        );
    }

    #[test]
    fn downloads_never_serve_documents() {
        let options = |mime| AssetHeaderOptions {
            download: true,
            file_name: Some("x"),
            mime_type: Some(mime),
        };
        for unsafe_type in [
            "text/html",
            "image/svg+xml",
            "application/xml",
            "text/html; charset=utf-8",
        ] {
            let headers = asset_response_headers("x.html", &options(unsafe_type));
            assert_eq!(
                header(&headers, "Content-Type"),
                Some("application/octet-stream")
            );
        }
        let headers = asset_response_headers("x.png", &options("image/png"));
        assert_eq!(header(&headers, "Content-Type"), Some("image/png"));
        assert_eq!(
            header(&headers, "Content-Security-Policy"),
            Some("default-src 'none'; sandbox")
        );
    }

    #[test]
    fn inline_html_and_xml_are_sandboxed() {
        let html = asset_response_headers("page.html", &AssetHeaderOptions::default());
        assert_eq!(
            header(&html, "Content-Type"),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            header(&html, "Content-Security-Policy"),
            Some(HTML_CONTENT_SECURITY_POLICY)
        );
        let svg = asset_response_headers("icon.svg", &AssetHeaderOptions::default());
        assert_eq!(header(&svg, "Content-Type"), Some("image/svg+xml"));
        assert_eq!(
            header(&svg, "Content-Security-Policy"),
            Some(SVG_CONTENT_SECURITY_POLICY)
        );
        let claimed = asset_response_headers(
            "blob",
            &AssetHeaderOptions {
                mime_type: Some("Image/PNG; q=1"),
                ..Default::default()
            },
        );
        assert_eq!(header(&claimed, "Content-Type"), Some("image/png"));
        assert_eq!(header(&claimed, "Content-Security-Policy"), None);
        let unknown = asset_response_headers("blob", &AssetHeaderOptions::default());
        assert_eq!(
            header(&unknown, "Content-Type"),
            Some("application/octet-stream")
        );
    }

    #[test]
    fn byte_ranges() {
        let range = |offset, bytes_to_read, content_range: &str| {
            Some(ByteRange::Range {
                offset,
                bytes_to_read,
                content_range: content_range.to_owned(),
            })
        };
        assert_eq!(
            asset_byte_range("bytes=0-9", 100),
            range(0, 10, "bytes 0-9/100")
        );
        assert_eq!(
            asset_byte_range("BYTES=90-", 100),
            range(90, 10, "bytes 90-99/100")
        );
        assert_eq!(
            asset_byte_range("bytes=-10", 100),
            range(90, 10, "bytes 90-99/100")
        );
        assert_eq!(
            asset_byte_range("bytes=-500", 100),
            range(0, 100, "bytes 0-99/100")
        );
        assert_eq!(
            asset_byte_range("bytes=5-500", 100),
            range(5, 95, "bytes 5-99/100")
        );
        assert_eq!(
            asset_byte_range("bytes=100-", 100),
            Some(ByteRange::Unsatisfiable)
        );
        assert_eq!(
            asset_byte_range("bytes=-0", 100),
            Some(ByteRange::Unsatisfiable)
        );
        assert_eq!(
            asset_byte_range("bytes=0-", 0),
            Some(ByteRange::Unsatisfiable)
        );
        assert_eq!(asset_byte_range("bytes=9-5", 100), None);
        assert_eq!(asset_byte_range("bytes=-", 100), None);
        assert_eq!(asset_byte_range("bytes=0-1,3-4", 100), None);
        assert_eq!(asset_byte_range("items=0-1", 100), None);
    }
}
