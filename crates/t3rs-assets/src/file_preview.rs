//! What kind of preview a file gets, and the MIME type the host serves it under.
//!
//! Classification uses the literal file-system extension. Nothing here decodes
//! URLs or strips suffixes: these rules gate what the asset route will serve.

use crate::image_mime::{is_generic_mime_type, mime_essence};

pub const WORKSPACE_IMAGE_PREVIEW_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jpeg", ".jpg", ".png", ".svg", ".tif",
    ".tiff", ".webp",
];

pub const WORKSPACE_BROWSER_PREVIEW_EXTENSIONS: &[&str] = &[".htm", ".html", ".pdf"];

const IMAGE_MIME_TYPE_BY_EXTENSION: &[(&str, &str)] = &[
    (".avif", "image/avif"),
    (".bmp", "image/bmp"),
    (".heic", "image/heic"),
    (".heif", "image/heif"),
    (".gif", "image/gif"),
    (".ico", "image/x-icon"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".png", "image/png"),
    (".svg", "image/svg+xml"),
    (".tif", "image/tiff"),
    (".tiff", "image/tiff"),
    (".webp", "image/webp"),
];

const AUDIO_MIME_TYPE_BY_EXTENSION: &[(&str, &str)] = &[
    (".mp3", "audio/mpeg"),
    (".wav", "audio/wav"),
    (".ogg", "audio/ogg"),
    (".oga", "audio/ogg"),
    (".flac", "audio/flac"),
    (".aac", "audio/aac"),
    (".m4a", "audio/mp4"),
    (".opus", "audio/ogg"),
    (".aiff", "audio/aiff"),
    (".webm-audio", "audio/webm"),
    (".weba", "audio/webm"),
];

const VIDEO_MIME_TYPE_BY_EXTENSION: &[(&str, &str)] = &[
    ("avi", "video/x-msvideo"),
    ("m4v", "video/mp4"),
    ("mkv", "video/x-matroska"),
    ("mov", "video/quicktime"),
    ("mp4", "video/mp4"),
    ("ogv", "video/ogg"),
    ("webm", "video/webm"),
];

const BROWSER_MIME_TYPE_BY_EXTENSION: &[(&str, &str)] = &[
    (".htm", "text/html"),
    (".html", "text/html"),
    (".pdf", "application/pdf"),
];

const FONT_MIME_TYPE_BY_EXTENSION: &[(&str, &str)] = &[
    (".ttf", "font/ttf"),
    (".otf", "font/otf"),
    (".woff", "font/woff"),
    (".woff2", "font/woff2"),
];

const BINARY_MIME_TYPES: &[(&str, &str)] = &[
    (".zip", "application/zip"),
    (".jar", "application/java-archive"),
    (".tar", "application/x-tar"),
    (".gz", "application/gzip"),
    (".tgz", "application/gzip"),
    (".dmg", "application/x-apple-diskimage"),
    (".sqlite", "application/vnd.sqlite3"),
    (".sqlite3", "application/vnd.sqlite3"),
    (".db", "application/vnd.sqlite3"),
];

const OFFICE_MIME_TYPES: &[(OfficePreviewKind, &str, &str)] = &[
    (
        OfficePreviewKind::Docx,
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        OfficePreviewKind::Xlsx,
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        OfficePreviewKind::Pptx,
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    (
        OfficePreviewKind::Odt,
        "odt",
        "application/vnd.oasis.opendocument.text",
    ),
    (
        OfficePreviewKind::Ods,
        "ods",
        "application/vnd.oasis.opendocument.spreadsheet",
    ),
    (
        OfficePreviewKind::Odp,
        "odp",
        "application/vnd.oasis.opendocument.presentation",
    ),
    (OfficePreviewKind::Rtf, "rtf", "application/rtf"),
    (OfficePreviewKind::Epub, "epub", "application/epub+zip"),
    (
        OfficePreviewKind::Ipynb,
        "ipynb",
        "application/x-ipynb+json",
    ),
];

const TEXT_EXTENSIONS: &[&str] = &[
    "txt",
    "log",
    "json",
    "jsonc",
    "jsonl",
    "ndjson",
    "yaml",
    "yml",
    "toml",
    "ini",
    "conf",
    "config",
    "env",
    "csv",
    "tsv",
    "xml",
    "css",
    "scss",
    "sass",
    "less",
    "js",
    "jsx",
    "mjs",
    "cjs",
    "ts",
    "tsx",
    "mts",
    "cts",
    "py",
    "pyi",
    "rb",
    "go",
    "rs",
    "swift",
    "kt",
    "kts",
    "java",
    "c",
    "h",
    "cc",
    "cpp",
    "hpp",
    "cs",
    "php",
    "sh",
    "bash",
    "zsh",
    "fish",
    "sql",
    "graphql",
    "gql",
    "vue",
    "svelte",
    "r",
    "lua",
    "ex",
    "exs",
    "erl",
    "hs",
    "clj",
    "dart",
    "diff",
    "patch",
    "lock",
    "properties",
    "gradle",
];

const TEXT_FILE_NAMES: &[&str] = &[
    "dockerfile",
    "makefile",
    "gemfile",
    "rakefile",
    "license",
    "readme",
    ".gitignore",
    ".gitattributes",
    ".editorconfig",
    ".env",
];

const TEXT_APPLICATION_SUBTYPES: &[&str] = &[
    "json",
    "xml",
    "javascript",
    "x-javascript",
    "yaml",
    "x-yaml",
    "toml",
    "sql",
    "typescript",
    "x-shellscript",
    "x-ruby",
    "x-php",
    "x-perl",
    "x-awk",
    "x-csh",
    "x-fishscript",
    "vnd.dart",
];

/// Text previews stop decoding here.
pub const FILE_TEXT_PREVIEW_MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OfficePreviewKind {
    Docx,
    Xlsx,
    Pptx,
    Odt,
    Ods,
    Odp,
    Rtf,
    Epub,
    Ipynb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinaryPreviewKind {
    Archive,
    Sqlite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FilePreviewKind {
    Image,
    Video,
    Audio,
    Pdf,
    Html,
    Markdown,
    Mermaid,
    Font,
    Archive,
    Sqlite,
    Office(OfficePreviewKind),
    Text,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
}

fn lookup(table: &[(&'static str, &'static str)], key: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, value)| *value)
}

/// `.` followed by one or more of `[a-z0-9]`, plus `-` when `allow_hyphen`.
fn is_plain_extension(extension: &str, allow_hyphen: bool) -> bool {
    extension.strip_prefix('.').is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || (allow_hyphen && byte == b'-'))
    })
}

/// The suffix of `name` from its last dot (`name` itself when it has none), lowercased.
fn last_dot_suffix(name: &str) -> String {
    let lowered = name.to_lowercase();
    match lowered.rfind('.') {
        Some(index) => lowered[index..].to_owned(),
        // No dot: the "extension" is the last character, which matches nothing.
        None => lowered.chars().last().map(String::from).unwrap_or_default(),
    }
}

fn ends_with_any(path: &str, extensions: &[&str]) -> bool {
    let lowered = path.to_lowercase();
    extensions
        .iter()
        .any(|extension| lowered.ends_with(extension))
}

pub fn audio_mime_type_from_extension(extension: &str) -> Option<&'static str> {
    if !is_plain_extension(extension, true) {
        return None;
    }
    lookup(AUDIO_MIME_TYPE_BY_EXTENSION, &extension.to_lowercase())
}

/// A video type for the attachment: its own when definite, else from its file name.
pub fn video_mime_type(name: &str, mime_type: &str) -> Option<String> {
    let essence = mime_essence(mime_type);
    if essence.starts_with("video/") && !is_generic_mime_type(&essence) {
        return Some(essence);
    }
    if !essence.is_empty() && !is_generic_mime_type(&essence) {
        return None;
    }
    let extension = name[name.rfind('.')? + 1..].to_lowercase();
    lookup(VIDEO_MIME_TYPE_BY_EXTENSION, &extension).map(str::to_owned)
}

/// Classifies a literal file-system extension as an image or video type.
pub fn media_mime_type_from_extension(extension: &str) -> Option<&'static str> {
    if !is_plain_extension(extension, false) {
        return None;
    }
    let lowered = extension.to_lowercase();
    lookup(IMAGE_MIME_TYPE_BY_EXTENSION, &lowered)
        .or_else(|| lookup(VIDEO_MIME_TYPE_BY_EXTENSION, &lowered[1..]))
}

fn office_mime_type(kind: OfficePreviewKind) -> &'static str {
    OFFICE_MIME_TYPES
        .iter()
        .find(|(candidate, _, _)| *candidate == kind)
        .map(|(_, _, mime)| *mime)
        .unwrap_or("application/octet-stream")
}

/// The type the host serves a previewable file under, or `None` when it serves no preview.
pub fn host_preview_mime_type_from_extension(extension: &str) -> Option<&'static str> {
    if !is_plain_extension(extension, true) {
        return None;
    }
    let lowered = extension.to_lowercase();
    media_mime_type_from_extension(extension)
        .or_else(|| audio_mime_type_from_extension(extension))
        .or_else(|| lookup(BROWSER_MIME_TYPE_BY_EXTENSION, &lowered))
        .or_else(|| lookup(FONT_MIME_TYPE_BY_EXTENSION, &lowered))
        .or_else(|| lookup(BINARY_MIME_TYPES, &lowered))
        .or_else(|| {
            OFFICE_MIME_TYPES
                .iter()
                .find(|(_, name, _)| *name == &lowered[1..])
                .map(|(_, _, mime)| *mime)
        })
}

/// The media type of a file name by its extension, images and video before audio.
pub fn media_mime_type_from_file_name(file_name: &str) -> Option<&'static str> {
    let extension = &file_name[file_name.rfind('.')?..];
    media_mime_type_from_extension(extension).or_else(|| audio_mime_type_from_extension(extension))
}

pub fn media_kind_from_file_name(file_name: &str) -> Option<MediaKind> {
    let mime_type = media_mime_type_from_file_name(file_name)?;
    Some(if mime_type.starts_with("audio/") {
        MediaKind::Audio
    } else if mime_type.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::Image
    })
}

pub fn is_workspace_image_preview_path(path: &str) -> bool {
    ends_with_any(path, WORKSPACE_IMAGE_PREVIEW_EXTENSIONS)
}

pub fn is_workspace_browser_preview_path(path: &str) -> bool {
    ends_with_any(path, WORKSPACE_BROWSER_PREVIEW_EXTENSIONS)
}

pub fn is_workspace_font_preview_path(path: &str) -> bool {
    ends_with_any(path, &[".ttf", ".otf", ".woff", ".woff2"])
}

pub fn is_workspace_video_preview_path(path: &str) -> bool {
    video_mime_type(path, "").is_some()
}

pub fn is_workspace_audio_preview_path(path: &str) -> bool {
    path.rfind('.')
        .is_some_and(|index| audio_mime_type_from_extension(&path[index..]).is_some())
}

/// Whether a workspace file may be opened as a preview's entry document.
pub fn is_workspace_preview_entry_path(path: &str) -> bool {
    is_workspace_browser_preview_path(path)
        || is_workspace_image_preview_path(path)
        || is_workspace_font_preview_path(path)
        || office_preview_kind(path, None).is_some()
        || binary_preview_kind(path, None).is_some()
}

/// The trimmed path a tool's viewed image previews from, when clients can load it.
pub fn viewed_image_preview_path(path: &str) -> Option<&str> {
    let trimmed = path.trim();
    if trimmed.encode_utf16().count() > 4096 || trimmed.contains(['\r', '\n']) {
        return None;
    }
    if has_non_file_url_scheme(trimmed) || !is_workspace_image_preview_path(trimmed) {
        return None;
    }
    Some(trimmed)
}

fn has_non_file_url_scheme(value: &str) -> bool {
    let Some(index) = value.find("://") else {
        return false;
    };
    let scheme = &value[..index];
    let mut bytes = scheme.bytes();
    let valid = bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && scheme.len() >= 2
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'));
    valid && !scheme.eq_ignore_ascii_case("file")
}

pub fn office_preview_kind(name: &str, mime_type: Option<&str>) -> Option<OfficePreviewKind> {
    let mime = mime_essence(mime_type.unwrap_or(""));
    if mime == "text/rtf" {
        return Some(OfficePreviewKind::Rtf);
    }
    let lowered = name.to_lowercase();
    let undecided = mime.is_empty() || is_generic_mime_type(&mime) || mime == "text/plain";
    for (kind, extension, office_mime) in OFFICE_MIME_TYPES {
        if mime == *office_mime {
            return Some(*kind);
        }
        let legacy_container = matches!(
            kind,
            OfficePreviewKind::Docx | OfficePreviewKind::Xlsx | OfficePreviewKind::Pptx
        ) && (mime == "application/x-ole-storage"
            || mime == "application/cdfv2");
        let notebook_json = *kind == OfficePreviewKind::Ipynb && mime == "application/json";
        if (undecided || legacy_container || notebook_json)
            && lowered.ends_with(&format!(".{extension}"))
        {
            return Some(*kind);
        }
    }
    None
}

pub fn binary_preview_kind(name: &str, mime_type: Option<&str>) -> Option<BinaryPreviewKind> {
    let mime = mime_essence(mime_type.unwrap_or(""));
    if matches!(
        mime.as_str(),
        "application/vnd.sqlite3" | "application/x-sqlite3" | "application/x-sqlite"
    ) {
        return Some(BinaryPreviewKind::Sqlite);
    }
    if matches!(
        mime.as_str(),
        "application/zip"
            | "application/x-zip-compressed"
            | "application/java-archive"
            | "application/x-java-archive"
            | "application/x-tar"
            | "application/gzip"
            | "application/x-gzip"
            | "application/x-compressed-tar"
            | "application/x-apple-diskimage"
    ) {
        return Some(BinaryPreviewKind::Archive);
    }
    if !mime.is_empty() && !is_generic_mime_type(&mime) && mime != "text/plain" {
        return None;
    }
    match lookup(BINARY_MIME_TYPES, &last_dot_suffix(name))? {
        "application/vnd.sqlite3" => Some(BinaryPreviewKind::Sqlite),
        _ => Some(BinaryPreviewKind::Archive),
    }
}

fn is_text_mime_type(mime: &str) -> bool {
    mime.strip_prefix("application/").is_some_and(|subtype| {
        TEXT_APPLICATION_SUBTYPES.contains(&subtype)
            || subtype.ends_with("+json")
            || subtype.ends_with("+xml")
    })
}

/// How a client should preview a file, from its name and declared type.
///
/// `rich_documents` is off for clients without office, font, and diagram viewers.
pub fn file_preview_kind(
    name: &str,
    mime_type: Option<&str>,
    rich_documents: bool,
) -> FilePreviewKind {
    let mime = mime_essence(mime_type.unwrap_or(""));
    let lowered = name.to_lowercase();
    let extension = last_dot_suffix(name);
    let generic = mime.is_empty() || is_generic_mime_type(&mime) || mime == "text/plain";
    if rich_documents {
        if let Some(office) = office_preview_kind(name, mime_type) {
            return FilePreviewKind::Office(office);
        }
    }
    match binary_preview_kind(name, mime_type) {
        Some(BinaryPreviewKind::Archive) => return FilePreviewKind::Archive,
        Some(BinaryPreviewKind::Sqlite) => return FilePreviewKind::Sqlite,
        None => {}
    }
    match mime.as_str() {
        "application/pdf" => return FilePreviewKind::Pdf,
        "text/html" => return FilePreviewKind::Html,
        "text/markdown" | "text/x-markdown" => return FilePreviewKind::Markdown,
        // Linux's MIME database assigns .mdx to Sega 32X ROMs.
        "application/x-genesis-32x-rom" if extension == ".mdx" => return FilePreviewKind::Markdown,
        "text/vnd.mermaid" if rich_documents => return FilePreviewKind::Mermaid,
        // Linux's MIME database also assigns .otf to OpenDocument formula templates.
        "application/vnd.oasis.opendocument.formula-template"
            if rich_documents && extension == ".otf" =>
        {
            return FilePreviewKind::Font
        }
        _ => {}
    }
    if rich_documents && mime.starts_with("font/") {
        return FilePreviewKind::Font;
    }
    if mime.starts_with("image/") {
        return FilePreviewKind::Image;
    }
    if mime.starts_with("video/") && !generic {
        return FilePreviewKind::Video;
    }
    if mime.starts_with("audio/") {
        return FilePreviewKind::Audio;
    }
    if generic {
        match extension.as_str() {
            ".pdf" => return FilePreviewKind::Pdf,
            ".htm" | ".html" => return FilePreviewKind::Html,
            ".md" | ".markdown" | ".mdown" | ".mkd" | ".mdx" => return FilePreviewKind::Markdown,
            ".mmd" | ".mermaid" if rich_documents => return FilePreviewKind::Mermaid,
            ".rtf" if rich_documents => return FilePreviewKind::Text,
            _ => {}
        }
        if rich_documents && is_workspace_font_preview_path(&lowered) {
            return FilePreviewKind::Font;
        }
        match media_mime_type_from_extension(&extension) {
            Some(media) if media.starts_with("image/") => return FilePreviewKind::Image,
            Some(media) if media.starts_with("video/") => return FilePreviewKind::Video,
            _ => {}
        }
        if audio_mime_type_from_extension(&extension).is_some() {
            return FilePreviewKind::Audio;
        }
        let base_name = lowered.rsplit(['/', '\\']).next().unwrap_or("");
        let named_text = TEXT_FILE_NAMES.iter().any(|candidate| {
            base_name
                .strip_prefix(candidate)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        });
        if extension
            .strip_prefix('.')
            .is_some_and(|bare| TEXT_EXTENSIONS.contains(&bare))
            || named_text
        {
            return FilePreviewKind::Text;
        }
    }
    if mime.starts_with("text/")
        || (extension == ".tsx" && mime == "application/x-tiled-tsx")
        // Windows labels .csv files as Excel sheets when Excel is installed.
        || (extension == ".csv" && mime == "application/vnd.ms-excel")
        || is_text_mime_type(&mime)
    {
        return FilePreviewKind::Text;
    }
    FilePreviewKind::Unsupported
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FilePreviewTextError {
    #[error("This file contains binary data and cannot be shown as text.")]
    Binary,
    #[error("This file is not UTF-8 text. Open it in another app to view its contents.")]
    NotUtf8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePreviewText {
    pub text: String,
    pub truncated: bool,
}

/// Decodes at most [`FILE_TEXT_PREVIEW_MAX_BYTES`] of a file as UTF-8 text.
///
/// A multi-byte character cut in half by the cap is dropped rather than failing.
pub fn decode_file_preview_text(
    bytes: &[u8],
    truncated: bool,
) -> Result<FilePreviewText, FilePreviewTextError> {
    let bounded = &bytes[..bytes.len().min(FILE_TEXT_PREVIEW_MAX_BYTES)];
    if bounded.contains(&0) {
        return Err(FilePreviewTextError::Binary);
    }
    let truncated = truncated || bytes.len() > bounded.len();
    let bounded = bounded.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bounded);
    let text = match std::str::from_utf8(bounded) {
        Ok(text) => text,
        Err(error) if truncated && error.error_len().is_none() => {
            // Safe: `valid_up_to` is a character boundary of valid UTF-8.
            std::str::from_utf8(&bounded[..error.valid_up_to()])
                .map_err(|_| FilePreviewTextError::NotUtf8)?
        }
        Err(_) => return Err(FilePreviewTextError::NotUtf8),
    };
    Ok(FilePreviewText {
        text: text.to_owned(),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_preview_types_follow_the_literal_extension() {
        assert_eq!(
            host_preview_mime_type_from_extension(".PNG"),
            Some("image/png")
        );
        assert_eq!(
            host_preview_mime_type_from_extension(".mp4"),
            Some("video/mp4")
        );
        assert_eq!(
            host_preview_mime_type_from_extension(".mp3"),
            Some("audio/mpeg")
        );
        assert_eq!(
            host_preview_mime_type_from_extension(".html"),
            Some("text/html")
        );
        assert_eq!(
            host_preview_mime_type_from_extension(".woff2"),
            Some("font/woff2")
        );
        assert_eq!(
            host_preview_mime_type_from_extension(".db"),
            Some("application/vnd.sqlite3")
        );
        assert_eq!(
            host_preview_mime_type_from_extension(".ipynb"),
            Some("application/x-ipynb+json")
        );
        assert_eq!(host_preview_mime_type_from_extension(".rs"), None);
        assert_eq!(host_preview_mime_type_from_extension(""), None);
        assert_eq!(host_preview_mime_type_from_extension(".p ng"), None);
        assert_eq!(host_preview_mime_type_from_extension("png"), None);
    }

    #[test]
    fn preview_entry_paths() {
        assert!(is_workspace_preview_entry_path("docs/index.HTML"));
        assert!(is_workspace_preview_entry_path("a.pdf"));
        assert!(is_workspace_preview_entry_path("a.tif"));
        assert!(is_workspace_preview_entry_path("a.docx"));
        assert!(is_workspace_preview_entry_path("a.tgz"));
        assert!(!is_workspace_preview_entry_path("a.mp4"));
        assert!(!is_workspace_preview_entry_path("a.rs"));
        assert!(is_workspace_video_preview_path("a.MOV"));
        assert!(is_workspace_audio_preview_path("a.flac"));
        assert!(!is_workspace_audio_preview_path("a"));
    }

    #[test]
    fn video_types() {
        assert_eq!(
            video_mime_type("a.bin", "video/webm; codecs=vp9").as_deref(),
            Some("video/webm")
        );
        assert_eq!(video_mime_type("a.ts", "video/mp2t"), None);
        assert_eq!(
            video_mime_type("a.mp4", "application/octet-stream").as_deref(),
            Some("video/mp4")
        );
        assert_eq!(video_mime_type("a.mp4", "text/plain"), None);
    }

    #[test]
    fn preview_kinds() {
        use FilePreviewKind::*;
        assert_eq!(file_preview_kind("a.png", None, true), Image);
        assert_eq!(file_preview_kind("a.bin", Some("image/heic"), true), Image);
        assert_eq!(file_preview_kind("a.ts", Some("video/mp2t"), true), Text);
        assert_eq!(file_preview_kind("a.mkv", Some(""), true), Video);
        assert_eq!(file_preview_kind("a.ogg", None, true), Audio);
        assert_eq!(
            file_preview_kind("a.pdf", Some("application/octet-stream"), true),
            Pdf
        );
        assert_eq!(file_preview_kind("page.htm", None, true), Html);
        assert_eq!(
            file_preview_kind("a.mdx", Some("application/x-genesis-32x-rom"), true),
            Markdown
        );
        assert_eq!(file_preview_kind("a.mmd", None, true), Mermaid);
        assert_eq!(file_preview_kind("a.mmd", None, false), Unsupported);
        assert_eq!(file_preview_kind("a.otf", None, true), Font);
        assert_eq!(
            file_preview_kind("a.docx", None, true),
            Office(OfficePreviewKind::Docx)
        );
        assert_eq!(file_preview_kind("a.docx", None, false), Unsupported);
        assert_eq!(
            file_preview_kind("a.rtf", Some("text/rtf"), true),
            Office(OfficePreviewKind::Rtf)
        );
        assert_eq!(
            file_preview_kind("a.ipynb", Some("application/json"), true),
            Office(OfficePreviewKind::Ipynb)
        );
        assert_eq!(file_preview_kind("a.zip", None, true), Archive);
        assert_eq!(file_preview_kind("a.sqlite3", None, true), Sqlite);
        assert_eq!(
            file_preview_kind("a.db", Some("application/pdf"), true),
            Pdf
        );
        assert_eq!(file_preview_kind("src/Dockerfile.dev", None, true), Text);
        assert_eq!(file_preview_kind("LICENSE", None, true), Text);
        assert_eq!(
            file_preview_kind("a.csv", Some("application/vnd.ms-excel"), true),
            Text
        );
        assert_eq!(
            file_preview_kind("a.x", Some("application/ld+json"), true),
            Text
        );
        assert_eq!(
            file_preview_kind("a.exe", Some("application/x-msdownload"), true),
            Unsupported
        );
        assert_eq!(file_preview_kind("noext", None, true), Unsupported);
    }

    #[test]
    fn viewed_image_paths() {
        assert_eq!(
            viewed_image_preview_path("  /tmp/a.png "),
            Some("/tmp/a.png")
        );
        assert_eq!(
            viewed_image_preview_path("file:///tmp/a.png"),
            Some("file:///tmp/a.png")
        );
        assert_eq!(viewed_image_preview_path("https://x/a.png"), None);
        assert_eq!(viewed_image_preview_path("/tmp/a.txt"), None);
        assert_eq!(viewed_image_preview_path("/tmp/a\n.png"), None);
    }

    #[test]
    fn decodes_preview_text() {
        assert_eq!(
            decode_file_preview_text(b"hello", false).unwrap(),
            FilePreviewText {
                text: "hello".into(),
                truncated: false
            }
        );
        assert_eq!(
            decode_file_preview_text(b"a\0b", false),
            Err(FilePreviewTextError::Binary)
        );
        assert_eq!(
            decode_file_preview_text(&[0xff, 0xfe], false),
            Err(FilePreviewTextError::NotUtf8)
        );
        // "é" cut in half only decodes when the read was truncated.
        assert_eq!(
            decode_file_preview_text(&[b'a', 0xc3], false),
            Err(FilePreviewTextError::NotUtf8)
        );
        assert_eq!(
            decode_file_preview_text(&[b'a', 0xc3], true).unwrap().text,
            "a"
        );
        let big = vec![b'x'; FILE_TEXT_PREVIEW_MAX_BYTES + 5];
        let decoded = decode_file_preview_text(&big, false).unwrap();
        assert!(decoded.truncated);
        assert_eq!(decoded.text.len(), FILE_TEXT_PREVIEW_MAX_BYTES);
    }
}
