//! Branch name sanitizing and collision-free feature branch names.

use unicode_normalization::UnicodeNormalization;

const AUTO_FEATURE_BRANCH_FALLBACK: &str = "feature/update";

fn trim_separators(value: &str, extra: &[char]) -> String {
    value
        .trim_matches(|c: char| extra.contains(&c) || matches!(c, '.' | '/' | '_' | '-'))
        .to_string()
}

fn collapse(value: &str, target: char) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == target && out.ends_with(target) {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Reduces free text to a lowercase ASCII branch fragment of at most 64 characters.
pub fn sanitize_branch_fragment(raw: &str) -> String {
    // Fold accented Latin letters to their base letter.
    let folded: String = raw
        .nfd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .collect();
    let lowered = folded.trim().to_lowercase().replace(['\'', '"', '`'], "");
    let normalized =
        lowered.trim_matches(|c: char| c.is_whitespace() || matches!(c, '.' | '/' | '_' | '-'));
    let replaced: String = normalized
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '/' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let fragment = trim_separators(&collapse(&collapse(&replaced, '/'), '-'), &[]);
    let cut: String = fragment.chars().take(64).collect();
    let fragment = cut.trim_end_matches(['.', '/', '_', '-']);
    if fragment.is_empty() {
        "update".to_string()
    } else {
        fragment.to_string()
    }
}

pub fn sanitize_feature_branch_name(raw: &str) -> String {
    let sanitized = sanitize_branch_fragment(raw);
    if sanitized.contains('/') {
        sanitized
    } else {
        format!("feature/{sanitized}")
    }
}

/// A feature branch name no existing branch equals or nests under, compared case-insensitively.
pub fn resolve_auto_feature_branch_name(
    existing_branch_names: &[String],
    preferred_branch: Option<&str>,
) -> String {
    let preferred = preferred_branch
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or(AUTO_FEATURE_BRANCH_FALLBACK);
    let base = sanitize_feature_branch_name(preferred);
    let existing: Vec<String> = existing_branch_names
        .iter()
        .map(|n| n.to_lowercase())
        .collect();
    let parts: Vec<&str> = base.split('/').collect();
    let mut resolved = String::new();
    for (index, part) in parts.iter().enumerate() {
        let stem = if resolved.is_empty() {
            part.to_string()
        } else {
            format!("{resolved}/{part}")
        };
        let mut candidate = stem.clone();
        let mut suffix = 2;
        // A branch cannot coexist with one nested under its name, and vice versa.
        while existing.contains(&candidate)
            || (index == parts.len() - 1
                && existing
                    .iter()
                    .any(|name| name.starts_with(&format!("{candidate}/"))))
        {
            candidate = format!("{stem}-{suffix}");
            suffix += 1;
        }
        resolved = candidate;
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_fragments() {
        assert_eq!(
            sanitize_branch_fragment("  Fix: the Café's \"login\" bug!  "),
            "fix-the-cafes-login-bug"
        );
        assert_eq!(
            sanitize_branch_fragment("//feature//New__thing--"),
            "feature/new__thing"
        );
        assert_eq!(sanitize_branch_fragment("***"), "update");
        assert_eq!(sanitize_branch_fragment(&"a".repeat(80)).len(), 64);
        assert_eq!(
            sanitize_feature_branch_name("Add thing"),
            "feature/add-thing"
        );
        assert_eq!(sanitize_feature_branch_name("fix/thing"), "fix/thing");
    }

    #[test]
    fn avoids_existing_and_nested_branches() {
        let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            resolve_auto_feature_branch_name(&[], None),
            "feature/update"
        );
        assert_eq!(
            resolve_auto_feature_branch_name(&names(&["Feature/Add"]), Some("add")),
            "feature/add-2"
        );
        assert_eq!(
            resolve_auto_feature_branch_name(&names(&["feature/add/deep"]), Some("add")),
            "feature/add-2"
        );
        // A branch named `feature` blocks the whole namespace.
        assert_eq!(
            resolve_auto_feature_branch_name(&names(&["feature"]), Some("add")),
            "feature-2/add"
        );
    }
}
