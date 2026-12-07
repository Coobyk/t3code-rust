//! What a provider's patch says about its files, read from the headers alone.

use std::collections::HashMap;

const ENTRY: &str = "diff --git ";

/// Unescapes a patch path with or without its quotes; parsers strip them inconsistently.
pub fn unquote_git_patch_path(token: &str) -> String {
    let body = if token.len() >= 2 && token.starts_with('"') && token.ends_with('"') {
        &token[1..token.len() - 1]
    } else {
        token
    };
    if !body.contains('\\') {
        return body.to_owned();
    }
    // Octal escapes represent bytes; they are rejoined before UTF-8 decoding.
    let source = body.as_bytes();
    let mut bytes: Vec<u8> = Vec::with_capacity(source.len());
    let mut at = 0;
    while at < source.len() {
        if source[at] != b'\\' {
            bytes.push(source[at]);
            at += 1;
            continue;
        }
        let Some(escaped) = source.get(at + 1).copied() else {
            bytes.push(b'\\');
            break;
        };
        let named = match escaped {
            b'"' => Some(0x22),
            b'\\' => Some(0x5c),
            b'a' => Some(0x07),
            b'b' => Some(0x08),
            b'f' => Some(0x0c),
            b'n' => Some(0x0a),
            b'r' => Some(0x0d),
            b't' => Some(0x09),
            b'v' => Some(0x0b),
            _ => None,
        };
        if let Some(byte) = named {
            bytes.push(byte);
            at += 2;
            continue;
        }
        let octal = source
            .get(at + 1..at + 4)
            .filter(|digits| digits.iter().all(|digit| (b'0'..=b'7').contains(digit)));
        if let Some(digits) = octal {
            let value = digits
                .iter()
                .fold(0u32, |value, digit| value * 8 + u32::from(digit - b'0'));
            bytes.push(value as u8);
            at += 4;
            continue;
        }
        // An unknown escape keeps the escaped character, which may be multi-byte.
        at += 1;
        let width = body[at..].chars().next().map_or(1, char::len_utf8);
        bytes.extend_from_slice(&source[at..at + width]);
        at += width;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Quotes a path the way Git does; include the `a/` or `b/` prefix in the token.
pub fn quote_git_patch_path(path: &str) -> String {
    let mut body = String::with_capacity(path.len());
    let mut quoting = false;
    for character in path.chars() {
        let escape = match character {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{7}' => Some("\\a"),
            '\u{8}' => Some("\\b"),
            '\t' => Some("\\t"),
            '\n' => Some("\\n"),
            '\u{b}' => Some("\\v"),
            '\u{c}' => Some("\\f"),
            '\r' => Some("\\r"),
            _ => None,
        };
        if let Some(escape) = escape {
            body.push_str(escape);
            quoting = true;
        } else if (character as u32) < 0x20 || character as u32 == 0x7f {
            body.push_str(&format!("\\{:03o}", character as u32));
            quoting = true;
        } else {
            body.push(character);
        }
    }
    if quoting {
        format!("\"{body}\"")
    } else {
        path.to_owned()
    }
}

/// The note a cut diff line ends in, which clients style apart.
pub fn cut_line_note(omitted_characters: usize) -> String {
    let digits = omitted_characters.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    format!(" …[{grouped} more characters]")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFilePaths {
    pub old_path: Option<String>,
    pub new_path: Option<String>,
}

#[derive(Debug, Default)]
struct Entry {
    old_path: Option<String>,
    new_path: Option<String>,
    deleted: bool,
    revision: Option<String>,
}

fn quoted_end(rest: &str) -> Option<usize> {
    let bytes = rest.as_bytes();
    let mut at = 1;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 1,
            b'"' => return Some(at),
            _ => {}
        }
        at += 1;
    }
    None
}

/// Git terminates names with a literal tab and escapes tabs within names.
fn side_path(rest: &str, prefix: &str) -> Option<String> {
    let token = rest.split('\t').next().unwrap_or(rest);
    if token == "/dev/null" {
        return None;
    }
    let path = unquote_git_patch_path(token);
    Some(path.strip_prefix(prefix).map(str::to_owned).unwrap_or(path))
}

fn header_side(token: &str, prefix: &str) -> Option<String> {
    unquote_git_patch_path(token)
        .strip_prefix(prefix)
        .map(str::to_owned)
}

/// Matches equal sides for ambiguous unquoted paths; renames state their paths separately.
fn header_paths(rest: &str) -> (Option<String>, Option<String>) {
    if rest.starts_with('"') {
        return match quoted_end(rest) {
            Some(end) if rest.as_bytes().get(end + 1) == Some(&b' ') => (
                header_side(&rest[..=end], "a/"),
                header_side(&rest[end + 2..], "b/"),
            ),
            _ => (None, None),
        };
    }
    if rest.ends_with('"') {
        return match rest.find('"') {
            Some(opens) if opens >= 1 && rest.as_bytes()[opens - 1] == b' ' => (
                header_side(&rest[..opens - 1], "a/"),
                header_side(&rest[opens..], "b/"),
            ),
            _ => (None, None),
        };
    }
    if !rest.starts_with("a/") {
        return (None, None);
    }
    let splits: Vec<usize> = rest.match_indices(" b/").map(|(at, _)| at).collect();
    let chosen = splits
        .iter()
        .copied()
        .find(|at| *at >= 2 && rest[2..*at] == rest[at + 3..])
        .or_else(|| (splits.len() == 1).then(|| splits[0]));
    match chosen {
        Some(at) if at >= 2 => (
            Some(rest[2..at].to_owned()),
            Some(rest[at + 3..].to_owned()),
        ),
        _ => (None, None),
    }
}

fn head_revision(rest: &str) -> Option<String> {
    let after = &rest[rest.find("..")? + 2..];
    let head = after.split(' ').next().unwrap_or(after);
    (!head.is_empty()).then(|| head.to_owned())
}

fn parse_entries(patch: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut entry: Option<Entry> = None;
    // After the first hunk, content can resemble file headers.
    let mut in_body = false;
    for line in patch.split('\n') {
        if let Some(rest) = line.strip_prefix(ENTRY) {
            entries.extend(entry.take());
            let (old_path, new_path) = header_paths(rest);
            entry = Some(Entry {
                old_path,
                new_path,
                ..Entry::default()
            });
            in_body = false;
            continue;
        }
        let Some(entry) = entry.as_mut().filter(|_| !in_body) else {
            continue;
        };
        if line.starts_with("@@") {
            in_body = true;
        } else if let Some(rest) = line.strip_prefix("index ") {
            entry.revision = head_revision(rest);
        } else if line.starts_with("deleted file mode") {
            entry.deleted = true;
        } else if let Some(rest) = line
            .strip_prefix("copy from ")
            .or_else(|| line.strip_prefix("rename from "))
        {
            entry.old_path = Some(unquote_git_patch_path(rest));
        } else if let Some(rest) = line
            .strip_prefix("copy to ")
            .or_else(|| line.strip_prefix("rename to "))
        {
            entry.new_path = Some(unquote_git_patch_path(rest));
        } else if let Some(rest) = line.strip_prefix("--- ") {
            entry.old_path = side_path(rest, "a/");
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            entry.new_path = side_path(rest, "b/");
            if entry.new_path.is_none() {
                entry.deleted = true;
            }
        }
    }
    entries.extend(entry);
    entries
}

/// Head blob IDs by head path (old path for deletions); files without index lines are omitted.
pub fn parse_diff_file_revisions(patch: &str) -> HashMap<String, String> {
    let mut revisions = HashMap::new();
    for entry in parse_entries(patch) {
        let path = if entry.deleted {
            entry.old_path
        } else {
            entry.new_path.or(entry.old_path)
        };
        if let (Some(path), Some(revision)) = (path.filter(|path| !path.is_empty()), entry.revision)
        {
            revisions.insert(path, revision);
        }
    }
    revisions
}

pub fn parse_diff_file_paths(patch: &str) -> Vec<DiffFilePaths> {
    parse_entries(patch)
        .into_iter()
        .filter(|entry| entry.old_path.is_some() || entry.new_path.is_some())
        .map(|entry| DiffFilePaths {
            old_path: entry.old_path,
            new_path: entry.new_path,
        })
        .collect()
}

fn next_entry(patch: &str, from: usize) -> Option<usize> {
    patch
        .get(from..)?
        .find("\ndiff --git ")
        .map(|at| from + at + 1)
}

/// The one file's section of a multi-file patch, or `None` when no section names `path`.
pub fn diff_file_section<'a>(patch: &'a str, path: &str) -> Option<&'a str> {
    let mut start = if patch.starts_with(ENTRY) {
        Some(0)
    } else {
        next_entry(patch, 0)
    };
    while let Some(at) = start {
        let end = next_entry(patch, at);
        let section = &patch[at..end.unwrap_or(patch.len())];
        // Only the header names the file; hunks can be megabytes.
        let header = section
            .find("\n@@")
            .map_or(section, |hunk| &section[..hunk]);
        if let Some(entry) = parse_entries(header).into_iter().next() {
            if entry.new_path.or(entry.old_path).as_deref() == Some(path) {
                return Some(section);
            }
        }
        start = end;
    }
    None
}

/// Cuts hunk lines past `max_length` and says how much was cut; headers stay whole. Lengths are
/// UTF-16 code units, the unit clients measure and the note reports.
pub fn truncate_long_diff_lines(patch: &str, max_length: usize) -> String {
    let mut in_body = false;
    let lines: Vec<String> = patch
        .split('\n')
        .map(|line| {
            if line.starts_with(ENTRY) {
                in_body = false;
            } else if line.starts_with("@@") {
                in_body = true;
            }
            let (content, carriage_return) = match line.strip_suffix('\r') {
                Some(content) => (content, "\r"),
                None => (line, ""),
            };
            // A line of n bytes has at most n UTF-16 units, so short lines skip the count.
            if !in_body || content.len() <= max_length + 1 {
                return line.to_owned();
            }
            let content_units: usize = content.chars().map(char::len_utf16).sum();
            if content_units <= max_length + 1 {
                return line.to_owned();
            }
            let (mut units, mut end) = (0, 0);
            for character in content.chars() {
                if units + character.len_utf16() > max_length + 1 {
                    break;
                }
                units += character.len_utf16();
                end += character.len_utf8();
            }
            format!(
                "{}{}{carriage_return}",
                &content[..end],
                cut_line_note(content_units - units)
            )
        })
        .collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATCH: &str = "diff --git a/src/a.rs b/src/a.rs\nindex 1111111..2222222 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-old\n+new\ndiff --git a/gone.txt b/gone.txt\ndeleted file mode 100644\nindex 3333333..0000000\n--- a/gone.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\ndiff --git a/old name.txt b/new name.txt\nsimilarity index 100%\nrename from old name.txt\nrename to new name.txt\n";

    #[test]
    fn reads_head_revisions_by_path() {
        let revisions = parse_diff_file_revisions(PATCH);
        assert_eq!(
            revisions.get("src/a.rs").map(String::as_str),
            Some("2222222")
        );
        assert_eq!(
            revisions.get("gone.txt").map(String::as_str),
            Some("0000000")
        );
        assert_eq!(revisions.len(), 2);
    }

    #[test]
    fn reads_file_paths_including_renames_and_deletions() {
        let path = |old: Option<&str>, new: Option<&str>| DiffFilePaths {
            old_path: old.map(Into::into),
            new_path: new.map(Into::into),
        };
        assert_eq!(
            parse_diff_file_paths(PATCH),
            vec![
                path(Some("src/a.rs"), Some("src/a.rs")),
                path(Some("gone.txt"), None),
                path(Some("old name.txt"), Some("new name.txt")),
            ]
        );
    }

    #[test]
    fn hunk_content_resembling_headers_is_ignored() {
        let patch = "diff --git a/x b/x\nindex 1..2 100644\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n+++ b/y\nindex 3..4\n";
        assert_eq!(
            parse_diff_file_revisions(patch)
                .get("x")
                .map(String::as_str),
            Some("2")
        );
    }

    #[test]
    fn reads_quoted_and_ambiguous_headers() {
        assert_eq!(
            header_paths("\"a/caf\\303\\251 \\\"x\\\".txt\" \"b/caf\\303\\251 \\\"x\\\".txt\""),
            (Some("café \"x\".txt".into()), Some("café \"x\".txt".into()))
        );
        assert_eq!(
            header_paths("a/x b/y b/x b/y"),
            (Some("x b/y".into()), Some("x b/y".into()))
        );
        assert_eq!(header_paths("a/x b/y b/z"), (None, None));
        assert_eq!(
            header_paths("a/plain \"b/q\\tuoted\""),
            (Some("plain".into()), Some("q\tuoted".into()))
        );
        assert_eq!(header_paths("x b/x"), (None, None));
    }

    #[test]
    fn quoting_round_trips() {
        for path in [
            "plain.txt",
            "tab\there",
            "quote\"d",
            "bell\u{7}",
            "back\\slash",
            "del\u{7f}",
        ] {
            assert_eq!(unquote_git_patch_path(&quote_git_patch_path(path)), path);
        }
        assert_eq!(quote_git_patch_path("plain.txt"), "plain.txt");
        assert_eq!(quote_git_patch_path("a\u{1}b"), "\"a\\001b\"");
        assert_eq!(unquote_git_patch_path("trailing\\"), "trailing\\");
        assert_eq!(unquote_git_patch_path("\\q"), "q");
    }

    #[test]
    fn finds_one_files_section() {
        let section = diff_file_section(PATCH, "gone.txt").unwrap();
        assert!(section.starts_with("diff --git a/gone.txt") && section.ends_with("-bye\n"));
        assert!(diff_file_section(PATCH, "new name.txt")
            .unwrap()
            .contains("rename to"));
        assert_eq!(diff_file_section(PATCH, "missing"), None);
        assert!(diff_file_section(&format!("preamble\n{PATCH}"), "src/a.rs").is_some());
    }

    #[test]
    fn cuts_long_hunk_lines_only() {
        let long = "x".repeat(30);
        let patch = format!("diff --git a/{long} b/{long}\n@@ -1 +1 @@\n+{long}\r\n short");
        let cut = truncate_long_diff_lines(&patch, 10);
        assert_eq!(
            cut,
            format!(
                "diff --git a/{long} b/{long}\n@@ -1 +1 @@\n+{} …[20 more characters]\r\n short",
                "x".repeat(10)
            )
        );
        // An astral character is never split, and lengths count UTF-16 units.
        let astral = format!("@@\n+{}", "😀".repeat(5));
        assert_eq!(
            truncate_long_diff_lines(&astral, 4),
            "@@\n+😀😀 …[6 more characters]"
        );
        assert_eq!(
            truncate_long_diff_lines(&astral, 3),
            "@@\n+😀 …[8 more characters]"
        );
        assert_eq!(cut_line_note(1_234_567), " …[1,234,567 more characters]");
    }
}
