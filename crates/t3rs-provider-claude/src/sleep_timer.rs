//! Recognizes background commands that are only a timer the agent set to check back.

use std::sync::OnceLock;

use regex::Regex;

fn timer_start() -> &'static Regex {
    static START: OnceLock<Regex> = OnceLock::new();
    START.get_or_init(|| {
        let literal = r"\.?\d[\w.]*";
        let duration =
            format!(r"(?:{literal}|\$\(\([\d\s+*/%-]+\)\)|\$\{{\w+(?::?[-=]\d[\w.]*)?\}}|\$\w+)");
        let operand = format!(r#"(?:{duration}|"{duration}"|'{literal}')"#);
        // GNU sleep sums several durations (`sleep 1m 30s`).
        Regex::new(&format!(
            r"^[ \t\n]*sleep(?:[ \t]+{operand})+[ \t]*(?:$|;|&&|\n)"
        ))
        .unwrap()
    })
}

fn timer_report() -> &'static Regex {
    static REPORT: OnceLock<Regex> = OnceLock::new();
    // Bash separates words only with spaces and tabs, so `\s` would read `true\rnpm` as `true`.
    REPORT
        .get_or_init(|| Regex::new(r"^[ \t]*(?:$|(?:date|echo|printf|true|:)(?:[ \t]|$))").unwrap())
}

/// A command that sleeps for a finite time, then at most prints the time or a note.
pub fn is_sleep_timer(command: Option<&str>) -> bool {
    let Some(command) = command else { return false };
    let Some(start) = timer_start().find(command) else {
        return false;
    };
    match split_timer_steps(&command[start.end()..]) {
        Some(steps) => steps.iter().all(|step| timer_report().is_match(step)),
        None => false,
    }
}

/// Splits at unquoted `;`, `&&` and newlines; gives up on anything that could run or hide
/// another command.
fn split_timer_steps(tail: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = tail.chars().collect();
    let mut steps = Vec::new();
    let mut step = String::new();
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        let next = chars.get(index + 1).copied();
        if quote == Some('\'') {
            if ch == '\'' {
                quote = None;
            }
            step.push(ch);
            index += 1;
            continue;
        }
        if ch == '\\' {
            let next = next?;
            step.push(ch);
            step.push(next);
            index += 2;
            continue;
        }
        if ch == '`' || (ch == '$' && next.is_some_and(|n| "({'\"".contains(n))) {
            return None;
        }
        if quote == Some('"') {
            if ch == '"' {
                quote = None;
            }
            step.push(ch);
            index += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
        } else if ch == ';' || ch == '\n' || (ch == '&' && next == Some('&')) {
            steps.push(std::mem::take(&mut step));
            index += if ch == '&' { 2 } else { 1 };
            continue;
        } else if ch == '&' {
            let previous = index.checked_sub(1).map(|i| chars[i]);
            if next != Some('>') && previous != Some('>') {
                return None;
            }
        } else if "|()<#".contains(ch) {
            return None;
        }
        step.push(ch);
        index += 1;
    }
    if quote.is_some() {
        return None;
    }
    steps.push(step);
    Some(steps)
}

#[cfg(test)]
mod tests {
    use super::is_sleep_timer;

    #[test]
    fn accepts_plain_timers() {
        for command in [
            "sleep 30",
            "sleep 1m 30s",
            "sleep 5; echo done",
            "sleep 0.5 && date",
            "sleep $((60*5))\necho 'time to check'",
            "sleep \"$DELAY\" && printf '%s\\n' ok",
            "sleep 10 && echo done >&2",
            "sleep 3 && :",
        ] {
            assert!(is_sleep_timer(Some(command)), "{command}");
        }
    }

    #[test]
    fn rejects_commands_that_do_work() {
        for command in [
            "sleep 5 && npm run dev",
            "sleep infinity",
            "sleep 5 | cat",
            "sleep 5; echo $(rm -rf x)",
            "sleep 5 || true",
            "sleep 5; echo `id`",
            "sleep 5 & echo hi",
            "sleep 5; echo 'unterminated",
            "sleep 5; true\rnpm test",
            "npm test",
            "sleep",
        ] {
            assert!(!is_sleep_timer(Some(command)), "{command}");
        }
        assert!(!is_sleep_timer(None));
    }
}
