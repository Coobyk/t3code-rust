//! Merge-commit message cleanup.

use std::sync::LazyLock;

use regex::Regex;

use crate::git_remote::regex;

const AGENT_EMAILS: [&str; 7] = [
    "noreply@anthropic.com",
    "claude@anthropic.com",
    "noreply@openai.com",
    "codex@openai.com",
    "cursoragent@cursor.com",
    "copilot@github.com",
    "noreply@github.com",
];

// GitHub writes Copilot's trailer with its bot account's numbered noreply address.
static COPILOT_BOT_EMAIL: LazyLock<Regex> =
    regex!(r"^[0-9]+\+copilot@users\.noreply\.github\.com$");
static GENERATED_BY_AGENT: LazyLock<Regex> = regex!(
    r"(?i)^(?:🤖\s*)?generated (?:with|by)\s+(?:claude(?: code)?|codex|cursor|github copilot|copilot|opencode|grok|antigravity)[.!]?$"
);
static CO_AUTHOR_PREFIX: LazyLock<Regex> = regex!(r"(?i)^co-authored-by:");
static COPILOT_NAME: LazyLock<Regex> = regex!(r"(?i)^(?:github )?copilot$");
static FENCE: LazyLock<Regex> = regex!(r"^ {0,3}(`{3,}|~{3,})([^\r\n]*)$");
static LIST_MARKER: LazyLock<Regex> = regex!(r"^[-*]\s+");
static AGENT_LINK: LazyLock<Regex> = regex!(
    r"(?i)\[([^\[\]\r\n]+)\]\(https://(?:claude\.ai|claude\.com|www\.anthropic\.com|chatgpt\.com|openai\.com|cursor\.com|github\.com|opencode\.ai|x\.ai|antigravity\.google)(?:/[^\s)\[\]]*)?\)"
);

fn is_agent_author(text: &str) -> bool {
    let Some(prefix) = CO_AUTHOR_PREFIX.find(text) else {
        return false;
    };
    if !text.ends_with('>') {
        return false;
    }
    let Some(email_start) = text.rfind('<').filter(|start| *start >= prefix.end()) else {
        return false;
    };
    let email = text[email_start + 1..text.len() - 1].to_lowercase();
    if COPILOT_BOT_EMAIL.is_match(&email) {
        return true;
    }
    if !AGENT_EMAILS.contains(&email.as_str()) {
        return false;
    }
    // GitHub's generic noreply address is also used by people; require Copilot's name.
    email != "noreply@github.com" || COPILOT_NAME.is_match(text[prefix.end()..email_start].trim())
}

fn is_blank_line(line: &str) -> bool {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    line.chars()
        .all(|character| character == ' ' || character == '\t')
}

/// Drops agent co-author trailers and "Generated with" footers, leaving code blocks untouched.
pub fn remove_agent_credits(message: &str) -> String {
    let mut fence: Option<String> = None;
    let mut removed = false;
    let mut lines: Vec<&str> = Vec::new();
    for raw_line in message.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = if raw_line.ends_with('\n') {
            line.strip_suffix('\r').unwrap_or(line)
        } else {
            line
        };
        if line.starts_with("    ") || line.starts_with('\t') {
            lines.push(raw_line);
            continue;
        }
        if let Some(delimiter) = FENCE.captures(line) {
            let (marker, remainder) = (&delimiter[1], &delimiter[2]);
            match &fence {
                None => {
                    if marker.starts_with('~') || !remainder.contains('`') {
                        fence = Some(marker.to_owned());
                    }
                }
                Some(open) => {
                    if marker.as_bytes()[0] == open.as_bytes()[0]
                        && marker.len() >= open.len()
                        && remainder
                            .chars()
                            .all(|character| character == ' ' || character == '\t')
                    {
                        fence = None;
                    }
                }
            }
            lines.push(raw_line);
            continue;
        }
        if fence.is_some() {
            lines.push(raw_line);
            continue;
        }
        let text = LIST_MARKER.replace(line.trim(), "");
        if !is_agent_author(&text)
            && !GENERATED_BY_AGENT.is_match(&AGENT_LINK.replace_all(&text, "${1}"))
        {
            lines.push(raw_line);
            continue;
        }
        removed = true;
    }
    if !removed {
        return message.to_owned();
    }
    while lines.len() > 1 && lines.last().is_some_and(|line| is_blank_line(line)) {
        lines.pop();
    }
    let joined = lines.concat();
    let joined = joined.strip_suffix('\n').map_or(joined.as_str(), |rest| {
        rest.strip_suffix('\r').unwrap_or(rest)
    });
    joined.to_owned()
}

#[cfg(test)]
mod tests {
    use super::remove_agent_credits;

    #[test]
    fn leaves_messages_without_credits_untouched() {
        let message = "Fix thing\n\nCo-authored-by: Ada <ada@example.com>\n";
        assert_eq!(remove_agent_credits(message), message);
    }

    #[test]
    fn removes_agent_trailers_and_trailing_blank_lines() {
        assert_eq!(
            remove_agent_credits(
                "Fix thing\n\nBody\n\nCo-Authored-By: Claude <noreply@anthropic.com>\r\n- co-authored-by: Codex <codex@openai.com>\n"
            ),
            "Fix thing\n\nBody"
        );
    }

    #[test]
    fn removes_generated_footers_with_links() {
        assert_eq!(
            remove_agent_credits(
                "Fix\n\n🤖 Generated with [Claude Code](https://claude.com/claude-code)\n\nKept"
            ),
            "Fix\n\n\nKept"
        );
        assert_eq!(remove_agent_credits("Fix\n\nGenerated by Cursor."), "Fix");
        let other = "Fix\n\nGenerated with [Claude Code](https://evil.example/x)";
        assert_eq!(remove_agent_credits(other), other);
    }

    #[test]
    fn github_noreply_needs_copilots_name() {
        let person = "Fix\n\nCo-authored-by: Ada <noreply@github.com>";
        assert_eq!(remove_agent_credits(person), person);
        assert_eq!(
            remove_agent_credits("Fix\n\nCo-authored-by: GitHub Copilot <noreply@github.com>"),
            "Fix"
        );
        assert_eq!(
            remove_agent_credits(
                "Fix\n\nCo-authored-by: x <198982749+Copilot@users.noreply.github.com>"
            ),
            "Fix"
        );
    }

    #[test]
    fn keeps_credits_inside_code() {
        let fenced = "Fix\n\n```\nCo-authored-by: Claude <noreply@anthropic.com>\n```\nCo-authored-by: Claude <noreply@anthropic.com>";
        assert_eq!(
            remove_agent_credits(fenced),
            "Fix\n\n```\nCo-authored-by: Claude <noreply@anthropic.com>\n```"
        );
        let indented =
            "Fix\n\n    Co-authored-by: Claude <noreply@anthropic.com>\nGenerated with Codex";
        assert_eq!(
            remove_agent_credits(indented),
            "Fix\n\n    Co-authored-by: Claude <noreply@anthropic.com>"
        );
        // A longer closing fence closes; a shorter or different one does not.
        let tilde = "~~~~\nGenerated with Codex\n~~~\n```\nGenerated with Codex\n~~~~~\nGenerated with Codex";
        assert_eq!(
            remove_agent_credits(tilde),
            "~~~~\nGenerated with Codex\n~~~\n```\nGenerated with Codex\n~~~~~"
        );
    }
}
