//! Lexical path helpers with the semantics the asset rules were written against.

use std::path::{Component, Path, PathBuf};

pub(crate) fn is_separator(character: char) -> bool {
    character == '/' || (cfg!(windows) && character == '\\')
}

/// The extension of the last path segment, dot included, or `""`.
///
/// A leading dot names a hidden file, not an extension: `.env` has none.
pub fn extname(path: &str) -> &str {
    let base_start = path.rfind(is_separator).map_or(0, |index| index + 1);
    let base = &path[base_start..];
    match base.rfind('.') {
        Some(index) if index > 0 && base[..index].chars().any(|c| c != '.') => &base[index..],
        _ => "",
    }
}

pub fn basename(path: &str) -> &str {
    let trimmed = path.trim_end_matches(is_separator);
    let start = trimmed.rfind(is_separator).map_or(0, |index| index + 1);
    &trimmed[start..]
}

/// Collapses `.` and `..` without touching the file system.
pub fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let popped = matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) && normalized.pop();
                if !popped && !normalized.has_root() {
                    normalized.push("..");
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if normalized.as_os_str().is_empty() {
        normalized.push(".");
    }
    normalized
}

/// An absolute, lexically normalized form of `path`, resolved against `base` when relative.
pub fn resolve(base: &Path, path: &Path) -> PathBuf {
    normalize_lexically(&base.join(path))
}

/// `candidate` relative to `root`, when it lies at or below it. Both must already be normalized.
pub fn relative_within(root: &Path, candidate: &Path) -> Option<PathBuf> {
    candidate.strip_prefix(root).ok().map(Path::to_path_buf)
}

/// Whether `candidate` is `root` or lies below it. Both must already be normalized.
pub fn is_within_root(candidate: &Path, root: &Path) -> bool {
    candidate.starts_with(root)
}

pub fn is_windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/' || bytes[2] == b'\\')
}

/// Windows treats `/` and `\` alike, so any two leading separators name a UNC
/// or device path. Touching one makes Windows sign in to that host with the
/// user's NTLM credentials, so agent-authored paths must not reach one.
pub fn is_network_path(value: &str) -> bool {
    let mut characters = value.chars();
    matches!(
        (characters.next(), characters.next()),
        (Some('/' | '\\'), Some('/' | '\\'))
    )
}

/// Spawned processes lack shell expansion and would treat literal `~/` paths as relative.
pub fn expand_home_path(value: &str, home: &Path) -> String {
    if value == "~" {
        return home.to_string_lossy().into_owned();
    }
    match value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        Some(rest) => normalize_lexically(&home.join(rest))
            .to_string_lossy()
            .into_owned(),
        None => value.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extname_matches_node_semantics() {
        assert_eq!(extname("a/b/photo.PNG"), ".PNG");
        assert_eq!(extname(".env"), "");
        assert_eq!(extname("archive.tar.gz"), ".gz");
        assert_eq!(extname("noext"), "");
        assert_eq!(extname("dir.d/file"), "");
        assert_eq!(extname("file."), ".");
        assert_eq!(extname(".."), "");
    }

    #[test]
    fn normalizes_and_contains() {
        assert_eq!(
            normalize_lexically(Path::new("/a/b/../c/./d")),
            PathBuf::from("/a/c/d")
        );
        assert_eq!(normalize_lexically(Path::new("/../a")), PathBuf::from("/a"));
        assert_eq!(
            normalize_lexically(Path::new("../a")),
            PathBuf::from("../a")
        );
        assert!(is_within_root(Path::new("/a/b"), Path::new("/a")));
        assert!(is_within_root(Path::new("/a"), Path::new("/a")));
        assert!(!is_within_root(Path::new("/ab"), Path::new("/a")));
    }

    #[test]
    fn classifies_network_and_drive_paths() {
        assert!(is_network_path("\\\\host\\share"));
        assert!(is_network_path("//host/share"));
        assert!(is_network_path("\\/host"));
        assert!(!is_network_path("/host"));
        assert!(is_windows_drive_path("C:\\x"));
        assert!(is_windows_drive_path("c:"));
        assert!(!is_windows_drive_path("c:x"));
    }

    #[test]
    fn expands_home() {
        let home = Path::new("/home/u");
        assert_eq!(expand_home_path("~", home), "/home/u");
        assert_eq!(expand_home_path("~/a/../b", home), "/home/u/b");
        assert_eq!(expand_home_path("~x", home), "~x");
        assert_eq!(expand_home_path("", home), "");
    }
}
