//! Where an attachment's relative path may point.

use std::path::{Path, PathBuf};

use crate::path_util::{is_separator, normalize_lexically};

/// Normalizes a client- or disk-supplied relative path, or rejects it.
///
/// Leading separators are dropped, `.`/`..` segments are collapsed, and the
/// result uses `/`. Anything that would climb out, is empty, or carries a NUL
/// byte is refused.
pub fn normalize_attachment_relative_path(raw_relative_path: &str) -> Option<String> {
    let absolute = raw_relative_path.starts_with(is_separator);
    let trailing = raw_relative_path.ends_with(is_separator);
    let mut segments: Vec<&str> = Vec::new();
    for segment in raw_relative_path.split(is_separator) {
        match segment {
            "" | "." => {}
            ".." => {
                if segments.last().is_some_and(|last| *last != "..") {
                    segments.pop();
                } else if !absolute {
                    segments.push("..");
                }
            }
            other => segments.push(other),
        }
    }
    let mut normalized = segments.join("/");
    if normalized.is_empty() {
        if absolute {
            return None;
        }
        // An empty relative path normalizes to the current directory.
        normalized.push('.');
    }
    if trailing && normalized != "." {
        normalized.push('/');
    }
    // A backslash left over on POSIX is a leading separator to a Windows reader.
    let normalized = normalized.trim_start_matches(['/', '\\']);
    if normalized.is_empty() || normalized.starts_with("..") || normalized.contains('\0') {
        return None;
    }
    Some(normalized.replace('\\', "/"))
}

/// The absolute path of `relative_path` below `attachments_dir`, when it stays strictly below it.
pub fn resolve_attachment_relative_path(
    attachments_dir: &Path,
    relative_path: &str,
) -> Option<PathBuf> {
    let normalized = normalize_attachment_relative_path(relative_path)?;
    let root = absolute(attachments_dir);
    let file_path = normalize_lexically(&root.join(&normalized));
    (file_path != root && file_path.starts_with(&root)).then_some(file_path)
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_lexically(path)
    } else {
        let cwd = std::env::current_dir().unwrap_or_default();
        normalize_lexically(&cwd.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_relative_paths() {
        assert_eq!(
            normalize_attachment_relative_path("a/./b//c").as_deref(),
            Some("a/b/c")
        );
        assert_eq!(
            normalize_attachment_relative_path("//a/b").as_deref(),
            Some("a/b")
        );
        assert_eq!(
            normalize_attachment_relative_path("a/../b").as_deref(),
            Some("b")
        );
        assert_eq!(
            normalize_attachment_relative_path("\\a\\b").as_deref(),
            Some("a/b")
        );
    }

    #[test]
    fn rejects_escapes_and_empties() {
        assert_eq!(normalize_attachment_relative_path("../a"), None);
        assert_eq!(normalize_attachment_relative_path("a/../../b"), None);
        assert_eq!(normalize_attachment_relative_path("/"), None);
        assert_eq!(normalize_attachment_relative_path("a\0b"), None);
        assert_eq!(normalize_attachment_relative_path("..hidden"), None);
    }

    #[test]
    fn resolves_only_below_the_root() {
        let root = Path::new("/var/attachments");
        assert_eq!(
            resolve_attachment_relative_path(root, "thread-1/a.png"),
            Some(PathBuf::from("/var/attachments/thread-1/a.png"))
        );
        assert_eq!(resolve_attachment_relative_path(root, ""), None);
        assert_eq!(resolve_attachment_relative_path(root, "."), None);
        assert_eq!(resolve_attachment_relative_path(root, "../x"), None);
        assert_eq!(resolve_attachment_relative_path(root, "a/.."), None);
    }
}
