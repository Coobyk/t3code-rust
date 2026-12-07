//! Parses the user's extra Claude launch arguments.

use std::collections::BTreeMap;

/// Splits a command line the way a POSIX shell would, without expansions.
pub fn split_command_line(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some(_) => match ch {
                '"' => quote = None,
                '\\' => match chars.next() {
                    Some(next @ ('"' | '\\' | '$' | '`')) => current.push(next),
                    Some(next) => {
                        current.push('\\');
                        current.push(next);
                    }
                    None => current.push('\\'),
                },
                _ => current.push(ch),
            },
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        in_token = true;
                    }
                }
                ch if ch.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

/// Flags that never take a value, so the next token is not consumed for them.
const BOOLEAN_FLAGS: [&str; 6] = [
    "dangerously-skip-permissions",
    "allow-dangerously-skip-permissions",
    "verbose",
    "debug",
    "replay-user-messages",
    "strict-mcp-config",
];

/// Flags that may repeat; every value is kept.
const REPEATED_FLAGS: [&str; 2] = ["add-dir", "plugin-dir"];

/// Launch arguments by flag name without dashes. `None` is a flag given without a value.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LaunchArgs {
    pub flags: BTreeMap<String, Option<String>>,
    repeated: BTreeMap<String, Vec<String>>,
    pub positionals: Vec<String>,
}

impl LaunchArgs {
    pub fn parse(input: &str) -> Self {
        let tokens = split_command_line(input);
        let mut parsed = Self::default();
        let mut index = 0;
        while index < tokens.len() {
            let token = &tokens[index];
            index += 1;
            let Some(body) = token.strip_prefix("--").filter(|body| !body.is_empty()) else {
                parsed.positionals.push(token.clone());
                continue;
            };
            let (name, mut value) = match body.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
                None => (body.to_owned(), None),
            };
            let repeated = REPEATED_FLAGS.contains(&name.as_str());
            if value.is_none() && !BOOLEAN_FLAGS.contains(&name.as_str()) {
                // A repeated flag takes every following value (`--add-dir a b`).
                while let Some(next) = tokens.get(index).filter(|next| !next.starts_with("--")) {
                    index += 1;
                    if repeated {
                        parsed
                            .repeated
                            .entry(name.clone())
                            .or_default()
                            .push(next.clone());
                        value = Some(next.clone());
                    } else {
                        value = Some(next.clone());
                        break;
                    }
                }
            } else if repeated {
                if let Some(value) = value.as_ref().filter(|value| !value.is_empty()) {
                    parsed
                        .repeated
                        .entry(name.clone())
                        .or_default()
                        .push(value.clone());
                }
            }
            parsed.flags.insert(name, value);
        }
        parsed
    }

    pub fn get(&self, name: &str) -> Option<&Option<String>> {
        self.flags.get(name)
    }

    /// Every `--add-dir` value.
    pub fn directories(&self) -> &[String] {
        self.repeated
            .get("add-dir")
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Every `--plugin-dir` value.
    pub fn plugin_directories(&self) -> &[String] {
        self.repeated
            .get("plugin-dir")
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// Expands a leading `~` to the home directory.
pub fn expand_home_path(path: &str, home: &str) -> String {
    if path == "~" {
        home.to_owned()
    } else if let Some(rest) = path.strip_prefix("~/") {
        format!("{}/{rest}", home.trim_end_matches('/'))
    } else {
        path.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_like_a_shell() {
        assert_eq!(
            split_command_line(r#"--a "b c" 'd "e"' f\ g --h="" "#),
            vec!["--a", "b c", "d \"e\"", "f g", "--h="]
        );
        assert!(split_command_line("   ").is_empty());
    }

    #[test]
    fn parses_flags_values_and_repeats() {
        let args = LaunchArgs::parse(
            "--model opus --dangerously-skip-permissions --add-dir /a /b --add-dir=/c --plugin-dir --settings '{\"x\":1}' --append-system-prompt",
        );
        assert_eq!(args.get("model"), Some(&Some("opus".to_owned())));
        assert_eq!(args.get("dangerously-skip-permissions"), Some(&None));
        assert_eq!(args.directories(), ["/a", "/b", "/c"]);
        assert_eq!(args.get("plugin-dir"), Some(&None));
        assert!(args.plugin_directories().is_empty());
        assert_eq!(args.get("settings"), Some(&Some("{\"x\":1}".to_owned())));
        assert_eq!(args.get("append-system-prompt"), Some(&None));
        assert_eq!(args.get("missing"), None);
    }

    #[test]
    fn expands_home() {
        assert_eq!(expand_home_path("~/x", "/home/u/"), "/home/u/x");
        assert_eq!(expand_home_path("~", "/home/u"), "/home/u");
        assert_eq!(expand_home_path("/abs/~", "/home/u"), "/abs/~");
    }
}
