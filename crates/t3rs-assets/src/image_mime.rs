//! Image and generic MIME classification for attachments.

const IMAGE_EXTENSION_BY_MIME_TYPE: &[(&str, &str)] = &[
    ("image/avif", ".avif"),
    ("image/bmp", ".bmp"),
    ("image/gif", ".gif"),
    ("image/heic", ".heic"),
    ("image/heif", ".heif"),
    ("image/jpeg", ".jpg"),
    ("image/jpg", ".jpg"),
    ("image/png", ".png"),
    ("image/svg+xml", ".svg"),
    ("image/tiff", ".tiff"),
    ("image/webp", ".webp"),
    // Registered types whose canonical extension is a safe one.
    ("image/vnd.microsoft.icon", ".ico"),
    ("image/x-icon", ".ico"),
];

/// Extensions an image attachment may be stored under.
pub const SAFE_IMAGE_FILE_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".tiff",
    ".webp",
];

/// MIME types that say nothing about the bytes, so the file name decides.
pub const GENERIC_MIME_TYPES: &[&str] = &[
    "application/octet-stream",
    "binary/octet-stream",
    "application/unknown",
    // macOS and Windows label TypeScript `.ts` files as MPEG transport streams.
    "video/mp2t",
    "video/vnd.dlna.mpeg-tts",
];

const PROVIDER_IMAGE_MIME_TYPE_BY_EXTENSION: &[(&str, &str)] = &[
    ("gif", "image/gif"),
    ("jpeg", "image/jpeg"),
    ("jpg", "image/jpeg"),
    ("png", "image/png"),
    ("webp", "image/webp"),
];

/// Image types every provider accepts as an image part.
pub const PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES: &[&str] =
    &["image/gif", "image/jpeg", "image/png", "image/webp"];

pub fn is_provider_send_turn_supported_image_mime_type(mime_type: &str) -> bool {
    let lowered = mime_type.to_ascii_lowercase();
    PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES.contains(&lowered.as_str())
}

/// The essence of a MIME type: parameters dropped, trimmed, lowercased.
pub fn mime_essence(mime_type: &str) -> String {
    mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

pub fn is_generic_mime_type(essence: &str) -> bool {
    GENERIC_MIME_TYPES.contains(&essence)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Base64DataUrl {
    pub mime_type: String,
    pub base64: String,
}

fn is_base64_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' || byte == b'='
}

fn is_base64_whitespace(byte: u8) -> bool {
    matches!(byte, 0x09 | 0x0a | 0x0c | 0x0d | 0x20)
}

/// Splits a `data:<mime>;base64,<payload>` URL, validating the payload's alphabet and padding.
///
/// A linear scan: image payloads are megabytes long.
pub fn parse_base64_data_url(data_url: &str) -> Option<Base64DataUrl> {
    let trimmed = data_url.trim();
    let prefix = trimmed.get(..5)?;
    if !prefix.eq_ignore_ascii_case("data:") {
        return None;
    }
    let comma_index = trimmed.find(',')?;
    let header = &trimmed[5..comma_index];
    if header.is_empty() {
        return None;
    }
    let header_parts: Vec<&str> = header
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if header_parts.len() < 2 || !header_parts.last()?.eq_ignore_ascii_case("base64") {
        return None;
    }
    let mime_type = header_parts[0].to_lowercase();

    let payload = &trimmed[comma_index + 1..];
    let mut base64 = String::with_capacity(payload.len());
    for byte in payload.bytes() {
        if is_base64_char(byte) {
            base64.push(byte as char);
        } else if !is_base64_whitespace(byte) {
            return None;
        }
    }
    if base64.is_empty() || base64.len() % 4 != 0 {
        return None;
    }
    if let Some(first_pad) = base64.find('=') {
        // Only one or two trailing padding characters are a complete payload.
        if base64.len() - first_pad > 2 || base64[first_pad..].bytes().any(|byte| byte != b'=') {
            return None;
        }
    }
    Some(Base64DataUrl { mime_type, base64 })
}

/// The extension an image attachment is stored under: from its type, else a safe file-name
/// extension, else `.bin`.
pub fn infer_image_extension(mime_type: &str, file_name: Option<&str>) -> String {
    let key = mime_type.to_lowercase();
    if let Some((_, extension)) = IMAGE_EXTENSION_BY_MIME_TYPE
        .iter()
        .find(|(candidate, _)| *candidate == key)
    {
        return (*extension).to_owned();
    }
    let file_name = file_name.unwrap_or("").trim();
    if let Some(index) = file_name.rfind('.') {
        let extension = &file_name[index + 1..];
        if (1..=8).contains(&extension.len())
            && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
        {
            let candidate = format!(".{}", extension.to_ascii_lowercase());
            if SAFE_IMAGE_FILE_EXTENSIONS.contains(&candidate.as_str()) {
                return candidate;
            }
        }
    }
    ".bin".to_owned()
}

pub fn is_svg_attachment(name: &str, mime_type: &str) -> bool {
    let essence = mime_essence(mime_type);
    essence == "image/svg+xml"
        || ((essence.is_empty() || is_generic_mime_type(&essence))
            && name.to_ascii_lowercase().ends_with(".svg"))
}

/// The provider image type of an attachment, or `None` when it must travel as a file.
pub fn image_mime_type(name: &str, mime_type: &str) -> Option<&'static str> {
    let essence = mime_essence(mime_type);
    if let Some(supported) = PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES
        .iter()
        .find(|candidate| **candidate == essence)
    {
        return Some(supported);
    }
    if essence.starts_with("image/") {
        return None;
    }
    // File names only decide for missing or generic types; they never override a definite one.
    if !essence.is_empty() && !is_generic_mime_type(&essence) {
        return None;
    }
    let extension = name[name.rfind('.')? + 1..].trim().to_lowercase();
    PROVIDER_IMAGE_MIME_TYPE_BY_EXTENSION
        .iter()
        .find(|(candidate, _)| *candidate == extension)
        .map(|(_, mime)| *mime)
}

/// Providers reject an image whose declared type disagrees with its bytes.
pub fn image_mime_type_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_base64_data_urls() {
        let parsed = parse_base64_data_url(" data:IMAGE/PNG;charset=x;Base64,aGVs\nbG8= ").unwrap();
        assert_eq!(parsed.mime_type, "image/png");
        assert_eq!(parsed.base64, "aGVsbG8=");
    }

    #[test]
    fn rejects_malformed_data_urls() {
        for bad in [
            "",
            "data:image/png,aaaa",
            "data:;base64,aaaa",
            "data:image/png;base64,",
            "data:image/png;base64,aaa",
            "data:image/png;base64,a=aa",
            "data:image/png;base64,a===",
            "data:image/png;base64,aa*a",
            "http://x/y;base64,aaaa",
            "data:image/png;base64",
        ] {
            assert_eq!(parse_base64_data_url(bad), None, "{bad}");
        }
    }

    #[test]
    fn infers_image_extensions() {
        assert_eq!(infer_image_extension("image/JPEG", None), ".jpg");
        assert_eq!(infer_image_extension("image/x-icon", None), ".ico");
        assert_eq!(
            infer_image_extension("image/x-unknown", Some("a.WEBP")),
            ".webp"
        );
        assert_eq!(
            infer_image_extension("image/x-unknown", Some("a.exe")),
            ".bin"
        );
        assert_eq!(infer_image_extension("text/plain", None), ".bin");
    }

    #[test]
    fn classifies_svg_and_provider_images() {
        assert!(is_svg_attachment("a.txt", "image/svg+xml; charset=utf-8"));
        assert!(is_svg_attachment("a.SVG", ""));
        assert!(is_svg_attachment("a.svg", "application/octet-stream"));
        assert!(!is_svg_attachment("a.svg", "text/plain"));

        assert_eq!(image_mime_type("a.bin", "IMAGE/PNG"), Some("image/png"));
        assert_eq!(image_mime_type("a.png", "image/heic"), None);
        assert_eq!(image_mime_type("a.JPG", ""), Some("image/jpeg"));
        assert_eq!(image_mime_type("a.png", "text/plain"), None);
        assert_eq!(image_mime_type("a.ts", "video/mp2t"), None);
    }

    #[test]
    fn sniffs_image_bytes() {
        assert_eq!(
            image_mime_type_from_bytes(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]),
            Some("image/png")
        );
        assert_eq!(
            image_mime_type_from_bytes(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(image_mime_type_from_bytes(b"GIF89a"), Some("image/gif"));
        assert_eq!(
            image_mime_type_from_bytes(&[0xff, 0xd8, 0xff, 0xe0]),
            Some("image/jpeg")
        );
        assert_eq!(image_mime_type_from_bytes(b"hello"), None);
    }
}
