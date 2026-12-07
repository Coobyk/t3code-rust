//! Background images published beside environment themes.

use std::path::{Path, PathBuf};

use crate::media_file::MediaFileInfo;

const THEME_BACKGROUND_EXTENSIONS: &[&str] = &["webp", "png", "jpg", "jpeg"];
pub const MAX_THEME_BACKGROUND_BYTES: u64 = 16 * 1024 * 1024;
const RESERVED_THEME_IDS: &[&str] = &["system", "light", "dark"];

/// A theme identifier: 1 to 48 of `[a-z0-9-]`, starting alphanumeric, not a built-in name.
///
/// Theme identifiers become file names, so this is also what keeps them inside the themes
/// directory.
pub fn is_environment_theme_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (1..=48).contains(&bytes.len())
        && bytes[0] != b'-'
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
        && !RESERVED_THEME_IDS.contains(&value)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeBackground {
    pub path: PathBuf,
    /// Changes whenever the image is edited or replaced.
    pub revision: String,
}

fn base36(mut value: u128) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        digits.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    digits.reverse();
    String::from_utf8(digits).unwrap_or_default()
}

/// The background image published beside `theme_id`, if any. Symlinks and oversized files are
/// skipped. `entries` lets a directory scan skip lookups for names it did not list.
pub fn find_theme_background(
    themes_dir: &Path,
    theme_id: &str,
    entries: Option<&dyn Fn(&str) -> bool>,
) -> Option<ThemeBackground> {
    if !is_environment_theme_id(theme_id) {
        return None;
    }
    for extension in THEME_BACKGROUND_EXTENSIONS {
        let name = format!("{theme_id}.{extension}");
        if entries.is_some_and(|listed| !listed(&name)) {
            continue;
        }
        let path = themes_dir.join(&name);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_file() || metadata.len() > MAX_THEME_BACKGROUND_BYTES {
            continue;
        }
        let info = MediaFileInfo::from_metadata(&metadata);
        return Some(ThemeBackground {
            path,
            revision: format!(
                "{}-{}-{}",
                base36(info.inode.into()),
                base36(info.size.into()),
                base36(info.mtime_ns.max(0) as u128)
            ),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_theme_ids() {
        for id in ["a", "solarized-dark", "0x", &"a".repeat(48)] {
            assert!(is_environment_theme_id(id), "{id}");
        }
        for id in [
            "",
            "dark",
            "light",
            "system",
            "-a",
            "A",
            "a_b",
            "a.b",
            "../x",
            "a/b",
            &"a".repeat(49),
        ] {
            assert!(!is_environment_theme_id(id), "{id}");
        }
    }

    #[test]
    fn finds_the_first_background_by_extension_order() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(find_theme_background(dir.path(), "nord", None), None);
        std::fs::write(dir.path().join("nord.jpg"), b"jpg").unwrap();
        std::fs::write(dir.path().join("nord.png"), b"png").unwrap();
        let found = find_theme_background(dir.path(), "nord", None).unwrap();
        assert_eq!(found.path, dir.path().join("nord.png"));
        assert_eq!(found.revision.split('-').count(), 3);

        let only_jpg = |name: &str| name == "nord.jpg";
        let found = find_theme_background(dir.path(), "nord", Some(&only_jpg)).unwrap();
        assert_eq!(found.path, dir.path().join("nord.jpg"));
    }

    #[test]
    fn revision_changes_with_the_image() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("nord.png"), b"png").unwrap();
        let first = find_theme_background(dir.path(), "nord", None)
            .unwrap()
            .revision;
        std::fs::write(dir.path().join("nord.png"), b"longer png").unwrap();
        assert_ne!(
            find_theme_background(dir.path(), "nord", None)
                .unwrap()
                .revision,
            first
        );
    }

    #[test]
    fn skips_oversized_files_directories_and_bad_ids() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("nord.webp")).unwrap();
        let big = std::fs::File::create(dir.path().join("nord.png")).unwrap();
        big.set_len(MAX_THEME_BACKGROUND_BYTES + 1).unwrap();
        assert_eq!(find_theme_background(dir.path(), "nord", None), None);
        std::fs::write(dir.path().join("x.png"), b"png").unwrap();
        assert_eq!(
            find_theme_background(&dir.path().join("sub"), "../x", None),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("secret"), b"x").unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret"), dir.path().join("nord.png")).unwrap();
        assert_eq!(find_theme_background(dir.path(), "nord", None), None);
    }

    #[test]
    fn base36_matches_javascript() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(35), "z");
        assert_eq!(base36(36), "10");
        assert_eq!(base36(1_700_000_000_000_000_000), "cwyvpelgpse8");
    }
}
