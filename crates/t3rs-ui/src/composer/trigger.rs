//! What the word under the caret asks for: a command, a file, a skill or a pull request.
//!
//! Offsets are byte offsets into the text and always fall on character boundaries.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    Path,
    PullRequest,
    SlashCommand,
    Skill,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub kind: TriggerKind,
    pub query: String,
    pub range_start: usize,
    pub range_end: usize,
}

/// Unicode currency symbols (general category Sc).
pub fn is_currency_symbol(c: char) -> bool {
    matches!(c,
        '$' | '\u{a2}'..='\u{a5}' | '\u{58f}' | '\u{60b}' | '\u{7fe}' | '\u{7ff}'
        | '\u{9f2}' | '\u{9f3}' | '\u{9fb}' | '\u{af1}' | '\u{bf9}' | '\u{e3f}' | '\u{17db}'
        | '\u{20a0}'..='\u{20c0}' | '\u{a838}' | '\u{fdfc}' | '\u{fe69}' | '\u{ff04}'
        | '\u{ffe0}' | '\u{ffe1}' | '\u{ffe5}' | '\u{ffe6}'
        | '\u{11fdd}'..='\u{11fe0}' | '\u{1e2ff}' | '\u{1ecb0}')
}

/// Opening brackets (the common members of general category Ps).
fn is_open_punctuation(c: char) -> bool {
    matches!(
        c,
        '(' | '['
            | '{'
            | '\u{f3a}'
            | '\u{f3c}'
            | '\u{169b}'
            | '\u{201a}'
            | '\u{201e}'
            | '\u{2045}'
            | '\u{207d}'
            | '\u{208d}'
            | '\u{2308}'
            | '\u{230a}'
            | '\u{2329}'
            | '\u{2768}'
            | '\u{276a}'
            | '\u{276c}'
            | '\u{276e}'
            | '\u{2770}'
            | '\u{2772}'
            | '\u{2774}'
            | '\u{27e6}'
            | '\u{27e8}'
            | '\u{27ea}'
            | '\u{2983}'
            | '\u{2985}'
            | '\u{3008}'
            | '\u{300a}'
            | '\u{300c}'
            | '\u{300e}'
            | '\u{3010}'
            | '\u{3014}'
            | '\u{3016}'
            | '\u{3018}'
            | '\u{301a}'
            | '\u{ff08}'
            | '\u{ff3b}'
            | '\u{ff5b}'
            | '\u{ff5f}'
            | '\u{ff62}'
    )
}

fn clamp_cursor(text: &str, cursor: usize) -> usize {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    cursor
}

/// A second slash or backslash makes the whole word a path, even when the caret precedes it.
pub fn is_path_word(text: &str, word_start: usize, cursor: usize) -> bool {
    let word_end = text[cursor..]
        .find(char::is_whitespace)
        .map_or(text.len(), |offset| cursor + offset);
    text[word_start..word_end]
        .chars()
        .skip(1)
        .any(|c| c == '/' || c == '\\')
}

/// `$5`, `€9.99` and `$10k` are money, not skills, including the punctuation prose puts
/// after an amount (`$10k.`, `($5)`).
pub fn is_currency_amount_query(query: &str) -> bool {
    let rest = query.strip_prefix('.').unwrap_or(query);
    let mut chars = rest.chars().peekable();
    if !chars.next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    while chars
        .peek()
        .is_some_and(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | '_'))
    {
        chars.next();
    }
    let rest: String = chars.collect();
    let rest = match rest.chars().next() {
        Some('k' | 'K' | 'm' | 'M' | 'b' | 'B' | 't' | 'T') => &rest[1..],
        Some('e' | 'E') => {
            let digits = rest[1..].trim_start_matches(|c: char| c.is_ascii_digit());
            if digits.len() == rest.len() - 1 {
                return false;
            }
            digits
        }
        _ => &rest,
    };
    rest.chars()
        .all(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')'))
}

fn pull_request_trigger(token: &str, cursor: usize) -> Option<Trigger> {
    if token.starts_with(|c: char| c == '@' || is_currency_symbol(c)) {
        return None;
    }
    let hash = token.rfind('#')?;
    let before = token[..hash].chars().next_back();
    if !before.is_none_or(|c| is_open_punctuation(c) && token[..hash].chars().count() == 1) {
        return None;
    }
    let query = &token[hash + 1..];
    let mut chars = query.chars();
    if let Some(first) = chars.next() {
        if !first.is_alphanumeric() || !chars.all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
            return None;
        }
    }
    Some(Trigger {
        kind: TriggerKind::PullRequest,
        query: query.to_owned(),
        range_start: cursor - query.len() - 1,
        range_end: cursor,
    })
}

pub fn detect_trigger(text: &str, cursor: usize) -> Option<Trigger> {
    let cursor = clamp_cursor(text, cursor);
    let token_start = text[..cursor]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(index, c)| index + c.len_utf8());
    let token = &text[token_start..cursor];
    let trigger = |kind, query: &str| {
        Some(Trigger {
            kind,
            query: query.to_owned(),
            range_start: token_start,
            range_end: cursor,
        })
    };
    if let Some(query) = token.strip_prefix('/') {
        if is_path_word(text, token_start, cursor) {
            return None;
        }
        return trigger(TriggerKind::SlashCommand, query);
    }
    if let Some(found) = pull_request_trigger(token, cursor) {
        return Some(found);
    }
    if let Some(first) = token.chars().next().filter(|c| is_currency_symbol(*c)) {
        let query = &token[first.len_utf8()..];
        if is_currency_amount_query(query) {
            return None;
        }
        return trigger(TriggerKind::Skill, query);
    }
    trigger(TriggerKind::Path, token.strip_prefix('@')?)
}

/// Replaces a range and returns the new text with the caret after the replacement.
pub fn replace_text_range(
    text: &str,
    start: usize,
    end: usize,
    replacement: &str,
) -> (String, usize) {
    let start = clamp_cursor(text, start);
    let end = clamp_cursor(text, end).max(start);
    let next = format!("{}{}{}", &text[..start], replacement, &text[end..]);
    (next, start + replacement.len())
}

fn command_word(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    Some((&rest[..end], &rest[end..]))
}

/// A message that only invokes a slash command, such as `/context all`, not a path.
pub fn is_slash_command(text: &str, attachments: usize) -> bool {
    attachments == 0
        && command_word(text).is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | ':' | '-'))
        })
}

/// `/clear` as the whole message arms a fresh session instead of sending.
pub fn is_clear_command(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("/clear")
}

pub fn is_usage_limits_command(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("/usage-limits")
}

/// `/compact`, alone or with instructions.
pub fn is_compact_command(text: &str) -> bool {
    command_word(text).is_some_and(|(name, _)| name.eq_ignore_ascii_case("compact"))
}

/// `/side [prompt]`, or its alias `/btw [prompt]`, as the whole message.
pub fn parse_side_chat_command(text: &str) -> Option<String> {
    let (name, rest) = command_word(text)?;
    if !name.eq_ignore_ascii_case("side") && !name.eq_ignore_ascii_case("btw") {
        return None;
    }
    // Only same-line blanks separate the command from its prompt.
    let prompt = rest.trim_start_matches(|c: char| c.is_whitespace() && c != '\n');
    Some(prompt.trim().to_owned())
}

/// `/feedback [reason]`. The outer `Some` means the command matched.
pub fn parse_feedback_command(text: &str) -> Option<Option<String>> {
    let (name, rest) = command_word(text)?;
    if !name.eq_ignore_ascii_case("feedback") {
        return None;
    }
    let reason = rest.trim();
    Some((!reason.is_empty()).then(|| reason.to_owned()))
}
