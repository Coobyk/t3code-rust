//! Filters PTY output before it is stored as replayable history.
//!
//! History is replayed into fresh renderers, so query traffic (device attributes, colour
//! reports, DECRQM, …) must not be stored: replaying a query makes every attaching client
//! answer it again. Sequences still unfinished at the end of a chunk are held back and joined
//! with the next chunk.

use super::sequence::{terminal_sequence_state_after, TERMINAL_SEQUENCE_GROUND};

/// Clients keep this much output and drop a sequence their trim cuts through, so none of them
/// could replay a longer string or CSI whole.
const MAX_HELD_SEQUENCE_LENGTH: usize = 512 * 1024;
/// ESC and four intermediates: every intermediate past the fourth is ignored.
const MAX_HELD_ESCAPE_LENGTH: usize = 5;
/// Leads the held text of a string or CSI that outgrew its limit and stays out of history.
pub(crate) const OVERSIZED_SEQUENCE: char = '\u{18}';
const STRING_TERMINATOR: &str = "\u{1b}\\";
/// Bound the unfinished sequence in snapshots so it cannot push history out of the client's budget.
const MAX_SNAPSHOT_SEQUENCE_LENGTH: usize = 4_096;
const ESC: char = '\u{1b}';

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SanitizedChunk {
    pub visible_text: String,
    pub pending_control_sequence: String,
}

fn is_csi_final(c: char) -> bool {
    ('\u{40}'..='\u{7e}').contains(&c)
}

fn is_cancel(c: char) -> bool {
    c == '\u{18}' || c == '\u{1a}'
}

fn all(body: &str, allowed: impl Fn(char) -> bool) -> bool {
    body.chars().all(allowed)
}

fn should_strip_csi(body: &str, final_byte: char) -> bool {
    match final_byte {
        'n' => true,
        'R' => all(body, |c| c.is_ascii_digit() || c == ';' || c == '?'),
        'c' => all(body, |c| {
            c.is_ascii_digit() || matches!(c, ';' | '?' | '>' | '=')
        }),
        // DECRQM/DECRPM query traffic; the `$` guard preserves setters.
        'p' | 'y' => body
            .strip_suffix('$')
            .is_some_and(|rest| all(rest, |c| c.is_ascii_digit() || c == ';' || c == '?')),
        // XTVERSION query (>q). DECSCUSR (space-intermediate q) stays.
        'q' => body
            .strip_prefix('>')
            .is_some_and(|rest| all(rest, |c| c.is_ascii_digit() || c == ';')),
        // Kitty keyboard protocol query/reply (?u). Restore-cursor (bare u) stays.
        'u' => body.starts_with('?'),
        _ => false,
    }
}

/// DECRQSS/XTGETTCAP query traffic: `^[01]?[$+][qr]`.
fn should_strip_dcs(content: &str) -> bool {
    let mut chars = content.chars().peekable();
    if matches!(chars.peek(), Some('0' | '1')) {
        chars.next();
    }
    matches!(chars.next(), Some('$' | '+')) && matches!(chars.next(), Some('q' | 'r'))
}

/// A lone `rgb:` value shorter than the 4-digit report form only sets a colour.
fn is_lone_short_rgb_setter(content: &str) -> bool {
    let Some((code, rest)) = content.split_once(';') else {
        return false;
    };
    if code.is_empty() || !all(code, |c| c.is_ascii_digit()) {
        return false;
    }
    let Some(value) = rest
        .get(..4)
        .filter(|p| p.eq_ignore_ascii_case("rgb:"))
        .map(|_| &rest[4..])
    else {
        return false;
    };
    let parts: Vec<&str> = value.split('/').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| (1..=4).contains(&part.len()) && all(part, |c| c.is_ascii_hexdigit()))
        && !parts.iter().all(|part| part.len() == 4)
}

fn should_strip_osc(content: &str) -> bool {
    let colour_report = ["10;", "11;", "12;"].iter().any(|prefix| {
        content
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('?') || rest.starts_with("rgb:"))
    });
    colour_report && !is_lone_short_rgb_setter(content)
}

/// An OSC 4 whose every colour is "?" reports palette entries and sets none.
fn is_osc_palette_query(content: &str) -> bool {
    let first = content.chars().find(|c| *c > '\u{1f}');
    if first != Some('4') || !content.contains('?') {
        return false;
    }
    let cleaned: String = content.chars().filter(|c| *c > '\u{1f}').collect();
    let fields: Vec<&str> = cleaned.split(';').filter(|f| !f.is_empty()).collect();
    let Some((code, pairs)) = fields.split_first() else {
        return false;
    };
    *code == "4"
        && pairs.len() > 1
        && pairs
            .iter()
            .enumerate()
            .all(|(at, field)| at % 2 == 0 || *field == "?")
}

fn strip_string_terminator(value: &[char]) -> &[char] {
    if value.ends_with(&[ESC, '\\']) {
        return &value[..value.len() - 2];
    }
    match value.last() {
        Some('\u{7}' | '\u{9c}') => &value[..value.len() - 1],
        _ => value,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct C1Effect {
    /// ESC form of the sequence the code point starts, or "" when it returns to ground.
    next: String,
    /// Its 0x9A byte ran DECID, which replies with device attributes.
    query: bool,
    /// What replays its visible effect from ground.
    safe: String,
}

/// Outside ground and OSC the terminal parses a code point's UTF-8 bytes one at a time:
/// 0x80-0x9F act as C1 controls, the rest are dropped. Bytes left over after a return to
/// ground print U+FFFD.
fn c1_effect(ch: char) -> Option<C1Effect> {
    let code = ch as u32;
    let mut next: Option<String> = None;
    let mut query = false;
    let mut safe = String::new();
    let mut shift: i32 = if code > 0xffff {
        12
    } else if code > 0x7ff {
        6
    } else {
        0
    };
    while shift >= 0 {
        let byte = 0x80 | ((code >> shift) & 0x3f) as u8;
        shift -= 6;
        match next.as_deref() {
            Some("") => safe.push('\u{fffd}'),
            Some(current) if current.starts_with("\u{1b}]") => {
                next.as_mut().unwrap().push('\u{fffd}');
            }
            _ => match byte {
                0x9b => next = Some("\u{1b}[".into()),
                0x9d => next = Some("\u{1b}]".into()),
                0x90 => next = Some("\u{1b}P".into()),
                0x98 | 0x9e | 0x9f => next = Some("\u{1b}_".into()),
                byte if byte < 0xa0 => {
                    next = Some(String::new());
                    query = byte == 0x9a;
                    // Any other C1 control but ST runs as ESC plus the byte less 0x40.
                    safe = if query || byte == 0x9c {
                        String::new()
                    } else {
                        format!("\u{1b}{}", (byte - 0x40) as char)
                    };
                }
                _ => {}
            },
        }
    }
    next.map(|next| C1Effect { next, query, safe })
}

struct StringEnd {
    end: usize,
    c1: Option<(C1Effect, usize)>,
}

/// BEL ends only OSC; inside DCS, PM and APC it is payload. Non-ASCII is the reverse: it stays
/// inside OSC, while a C1 byte in it ends the other strings.
fn find_string_end(input: &[char], start: usize, is_osc: bool) -> Option<StringEnd> {
    let mut index = start;
    while index < input.len() {
        let c = input[index];
        if (is_osc && c == '\u{7}') || is_cancel(c) {
            return Some(StringEnd {
                end: index + 1,
                c1: None,
            });
        }
        // An ESC that does not start ST ends the string and begins the next sequence.
        if c == ESC {
            let next = input.get(index + 1)?;
            return Some(StringEnd {
                end: if *next == '\\' { index + 2 } else { index },
                c1: None,
            });
        }
        if c as u32 >= 0x80 && !is_osc {
            if let Some(effect) = c1_effect(c) {
                return Some(StringEnd {
                    end: index + 1,
                    c1: Some((effect, index)),
                });
            }
        }
        index += 1;
    }
    None
}

fn find_escape_sequence_end(input: &[char], start: usize) -> Option<usize> {
    let mut cursor = start;
    while cursor < input.len() && ('\u{20}'..='\u{2f}').contains(&input[cursor]) {
        cursor += 1;
    }
    let c = *input.get(cursor)?;
    // A second ESC restarts the sequence, so leave it for the next pass.
    if c == ESC {
        return Some(cursor);
    }
    Some(if ('\u{30}'..='\u{7e}').contains(&c) {
        cursor + 1
    } else {
        start + 1
    })
}

fn push(out: &mut String, chars: &[char]) {
    out.extend(chars.iter());
}

fn executed_controls(chars: &[char]) -> String {
    chars.iter().filter(|c| **c <= '\u{f}').collect()
}

pub fn sanitize_terminal_history_chunk(pending: &str, data: &str) -> SanitizedChunk {
    if pending.is_empty() && !data.contains(ESC) {
        return SanitizedChunk {
            visible_text: data.to_string(),
            pending_control_sequence: String::new(),
        };
    }
    let resumes_oversized = pending.starts_with(OVERSIZED_SEQUENCE);
    let held = if resumes_oversized {
        &pending[1..]
    } else {
        pending
    };
    let held_len = held.chars().count();
    let input: Vec<char> = held.chars().chain(data.chars()).collect();
    // Only the held text's final code point, an ESC, can begin an end split across chunks.
    let pending_scan_start = held_len.saturating_sub(1);
    let mut visible = String::with_capacity(data.len());
    let mut index = 0usize;
    // Set when a C1 code point began the sequence at `index`: the ESC form that stands in for it.
    let mut c1_introducer = String::new();
    let done = |visible: String, pending: String| SanitizedChunk {
        visible_text: visible,
        pending_control_sequence: pending,
    };
    while index < input.len() {
        let c = input[index];
        if !c1_introducer.is_empty() || c == ESC {
            let prefix = std::mem::take(&mut c1_introducer);
            let oversized = resumes_oversized && index == 0;
            let content_start = if prefix.is_empty() { index + 2 } else { index };
            let next = if prefix.is_empty() {
                input.get(index + 1).copied()
            } else {
                prefix.chars().nth(1)
            };
            let Some(next) = next else {
                return done(visible, input[index..].iter().collect());
            };
            if next == '[' {
                // A held CSI has not ended, so only its last code point is scanned again.
                let mut cursor = if index == 0 {
                    content_start.max(pending_scan_start)
                } else {
                    content_start
                };
                let mut finished = false;
                while cursor < input.len() {
                    let cc = input[cursor];
                    let cancelled = is_cancel(cc);
                    if cancelled || is_csi_final(cc) {
                        let body: String = input[content_start..cursor]
                            .iter()
                            .filter(|c| (' '..='~').contains(*c))
                            .collect();
                        if !oversized && (cancelled || !should_strip_csi(&body, cc)) {
                            visible.push_str(&prefix);
                            push(&mut visible, &input[index..=cursor]);
                        } else {
                            visible.push_str(&executed_controls(&input[content_start..cursor]));
                        }
                        index = cursor + 1;
                        finished = true;
                        break;
                    }
                    if cc as u32 >= 0x80 {
                        if let Some(c1) = c1_effect(cc) {
                            // The CSI ends here undispatched, so it is kept only when the
                            // terminal is back in ground with nothing to answer.
                            if !oversized && c1.next.is_empty() && !c1.query {
                                visible.push_str(&prefix);
                                push(&mut visible, &input[index..=cursor]);
                            } else {
                                visible.push_str(&executed_controls(&input[content_start..cursor]));
                                visible.push_str(&c1.safe);
                            }
                            c1_introducer = c1.next;
                            index = cursor + 1;
                            finished = true;
                            break;
                        }
                        cursor += 1;
                        continue;
                    }
                    // An ESC abandons the CSI and starts the next sequence, which may be stripped.
                    if cc == ESC {
                        visible.push_str(&executed_controls(&input[content_start..cursor]));
                        index = cursor;
                        finished = true;
                        break;
                    }
                    cursor += 1;
                }
                if !finished {
                    let unfinished_len = prefix.chars().count() + (input.len() - index);
                    if oversized || unfinished_len > MAX_HELD_SEQUENCE_LENGTH {
                        // The terminal has run these controls already, so history takes them.
                        if !oversized {
                            visible.push_str(STRING_TERMINATOR);
                        }
                        visible
                            .push_str(&executed_controls(&input[content_start.min(input.len())..]));
                        return done(visible, format!("{OVERSIZED_SEQUENCE}\u{1b}["));
                    }
                    let mut unfinished = prefix;
                    push(&mut unfinished, &input[index..]);
                    return done(visible, unfinished);
                }
                continue;
            }
            if matches!(next, ']' | 'P' | '^' | '_') {
                let is_osc = next == ']';
                let Some(StringEnd { end, c1 }) =
                    find_string_end(&input, content_start.max(pending_scan_start), is_osc)
                else {
                    let mut unfinished: Vec<char> = prefix.chars().collect();
                    unfinished.extend_from_slice(&input[index..]);
                    if oversized || unfinished.len() > MAX_HELD_SEQUENCE_LENGTH {
                        if !oversized {
                            visible.push_str(STRING_TERMINATOR);
                        }
                        let mut pending = String::from(OVERSIZED_SEQUENCE);
                        push(&mut pending, &unfinished[..2]);
                        if unfinished.len() > 2 && unfinished.last() == Some(&ESC) {
                            pending.push(ESC);
                        }
                        return done(visible, pending);
                    }
                    return done(visible, unfinished.into_iter().collect());
                };
                let content_end = c1.as_ref().map_or(end, |(_, at)| *at);
                let mut raw: Vec<char> = prefix.chars().skip(2).collect();
                raw.extend_from_slice(&input[content_start.min(content_end)..content_end]);
                let content: String = strip_string_terminator(&raw).iter().collect();
                let whole = &input[index..end];
                // ST ends what the query's ESC cut short and leaves ground state, as the query
                // does when it has its own terminator.
                if !oversized
                    && is_osc
                    && is_osc_palette_query(&content)
                    && (matches!(whole.last(), Some('\u{7}' | '\u{18}' | '\u{1a}'))
                        || whole.ends_with(&[ESC, '\\']))
                {
                    visible.push_str(STRING_TERMINATOR);
                    index = end;
                    continue;
                }
                let strip = oversized
                    || (is_osc && should_strip_osc(&content))
                    || (next == 'P' && should_strip_dcs(&content));
                match c1 {
                    Some((effect, at)) if strip || !effect.next.is_empty() || effect.query => {
                        // ST stands in for a code point that cannot be replayed as it came.
                        if !strip {
                            visible.push_str(&prefix);
                            push(&mut visible, &input[index..at]);
                            visible.push('\u{9c}');
                        }
                        visible.push_str(&effect.safe);
                        c1_introducer = effect.next;
                    }
                    _ => {
                        if !strip {
                            visible.push_str(&prefix);
                            push(&mut visible, whole);
                        }
                    }
                }
                index = end;
                continue;
            }
            let Some(end) = find_escape_sequence_end(&input, index + 1) else {
                let stop = (index + MAX_HELD_ESCAPE_LENGTH).min(input.len());
                return done(visible, input[index..stop].iter().collect());
            };
            // ESC Z (DECID) is the legacy primary device attributes query.
            if next != 'Z' {
                push(&mut visible, &input[index..end]);
            }
            index = end;
            continue;
        }
        // One slice per printable run: every chunk of coloured output reaches this loop.
        let next_start = input[index + 1..]
            .iter()
            .position(|c| *c == ESC)
            .map_or(input.len(), |at| index + 1 + at);
        push(&mut visible, &input[index..next_start]);
        index = next_start;
    }
    done(visible, c1_introducer)
}

/// History leaves out the sequence the terminal is still inside. A client that starts from a
/// snapshot needs it, or it prints the rest of the sequence as text.
pub fn unfinished_sequence_replay(held: &str) -> String {
    if let Some(rest) = held.strip_prefix(OVERSIZED_SEQUENCE) {
        return rest.to_string();
    }
    let chars: Vec<char> = held.chars().collect();
    if chars.len() <= MAX_SNAPSHOT_SEQUENCE_LENGTH {
        return held.to_string();
    }
    let introducer: String = chars[..2].iter().collect();
    let tail = if chars.last() == Some(&ESC) {
        "\u{1b}"
    } else {
        ""
    };
    if introducer != "\u{1b}[" {
        return format!("{introducer}{tail}");
    }
    // The scanner has already handled bytes that end a CSI. Only intermediates, parameters,
    // and executed non-NUL controls affect its replay.
    let inner = &chars[2..chars.len() - tail.len()];
    let mut body = String::new();
    for c in inner.iter().copied() {
        let keep = ('\u{1}'..='\u{f}').contains(&c) || ('\u{20}'..='\u{3f}').contains(&c);
        if !keep || (c == '\r' && body.ends_with('\r')) {
            continue;
        }
        body.push(c);
    }
    let budget = MAX_SNAPSHOT_SEQUENCE_LENGTH - 2 - tail.len();
    if body.chars().count() <= budget {
        return format!("{introducer}{body}{tail}");
    }
    // Controls execute as they arrive, independently of the parameters dispatched at the end.
    let parameters: String = body.chars().filter(|c| *c >= '\u{20}').collect();
    let replay_parameters = if parameters.len() <= budget {
        parameters
    } else {
        String::new()
    };
    let controls: Vec<char> = body.chars().filter(|c| *c < '\u{20}').collect();
    let skip = controls
        .len()
        .saturating_sub(budget - replay_parameters.len());
    let controls: String = controls[skip..].iter().collect();
    format!("{introducer}{replay_parameters}{controls}{tail}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotHistory {
    pub history: String,
    pub history_sequence_state: Option<u8>,
}

/// The replayable history for a snapshot, with the sequence the terminal is still inside either
/// appended or reported through `history_sequence_state`.
pub fn snapshot_history(
    history: String,
    held: &str,
    supports_snapshot_sequence_state: bool,
) -> SnapshotHistory {
    let oversized = held.starts_with(OVERSIZED_SEQUENCE);
    let held_len = held.chars().count();
    // A long CSI compacts into a faithful replay, so only strings and oversized prefixes are omitted.
    if !supports_snapshot_sequence_state
        || (!oversized && (held_len <= MAX_SNAPSHOT_SEQUENCE_LENGTH || held.starts_with("\u{1b}[")))
    {
        return SnapshotHistory {
            history: history + &unfinished_sequence_replay(held),
            history_sequence_state: None,
        };
    }
    let state = terminal_sequence_state_after(
        TERMINAL_SEQUENCE_GROUND,
        if oversized { &held[1..] } else { held },
    );
    // The omitted prefix's ESC may also have ended the preceding string in history.
    let closed = if terminal_sequence_state_after(TERMINAL_SEQUENCE_GROUND, &history)
        == TERMINAL_SEQUENCE_GROUND
    {
        history
    } else {
        history + STRING_TERMINATOR
    };
    SnapshotHistory {
        history: closed,
        history_sequence_state: (state != TERMINAL_SEQUENCE_GROUND).then_some(state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(pending: &str, data: &str) -> (String, String) {
        let out = sanitize_terminal_history_chunk(pending, data);
        (out.visible_text, out.pending_control_sequence)
    }

    #[test]
    fn passes_plain_text_and_sgr() {
        assert_eq!(run("", "hello\r\n"), ("hello\r\n".into(), "".into()));
        assert_eq!(
            run("", "\u{1b}[31mred\u{1b}[0m"),
            ("\u{1b}[31mred\u{1b}[0m".into(), "".into())
        );
    }

    #[test]
    fn strips_query_traffic() {
        // DSR, cursor position report, DA1/DA2, DECRQM, XTVERSION, kitty query, DECID.
        for query in [
            "\u{1b}[6n",
            "\u{1b}[12;40R",
            "\u{1b}[c",
            "\u{1b}[>0;276;0c",
            "\u{1b}[?2026$p",
            "\u{1b}[?2026;2$y",
            "\u{1b}[>q",
            "\u{1b}[?u",
            "\u{1b}Z",
        ] {
            assert_eq!(
                run("", &format!("a{query}b")),
                ("ab".into(), "".into()),
                "{query:?}"
            );
        }
        // Setters that look similar stay.
        for keep in ["\u{1b}[2 q", "\u{1b}[u", "\u{1b}[!p", "\u{1b}[1;2H"] {
            assert_eq!(run("", keep), (keep.into(), "".into()), "{keep:?}");
        }
    }

    #[test]
    fn strips_colour_reports_but_keeps_setters_and_titles() {
        assert_eq!(run("", "\u{1b}]10;?\u{7}x"), ("x".into(), "".into()));
        assert_eq!(
            run("", "\u{1b}]11;rgb:1e1e/1e1e/1e1e\u{1b}\\x"),
            ("x".into(), "".into())
        );
        let setter = "\u{1b}]11;rgb:1e/1e/1e\u{7}";
        assert_eq!(run("", setter), (setter.into(), "".into()));
        let title = "\u{1b}]0;my title\u{7}";
        assert_eq!(run("", title), (title.into(), "".into()));
        // DECRQSS and XTGETTCAP.
        assert_eq!(run("", "\u{1b}P$qm\u{1b}\\x"), ("x".into(), "".into()));
        assert_eq!(run("", "\u{1b}P+q544e\u{1b}\\x"), ("x".into(), "".into()));
        // An OSC 4 palette query is replaced by ST.
        assert_eq!(
            run("", "\u{1b}]4;1;?\u{7}x"),
            ("\u{1b}\\x".into(), "".into())
        );
        let palette_set = "\u{1b}]4;1;rgb:00/00/00\u{7}";
        assert_eq!(run("", palette_set), (palette_set.into(), "".into()));
    }

    #[test]
    fn holds_sequences_split_across_chunks() {
        assert_eq!(run("", "a\u{1b}"), ("a".into(), "\u{1b}".into()));
        assert_eq!(run("\u{1b}", "[3"), ("".into(), "\u{1b}[3".into()));
        assert_eq!(run("\u{1b}[3", "1mx"), ("\u{1b}[31mx".into(), "".into()));
        assert_eq!(run("\u{1b}[", "6nx"), ("x".into(), "".into()));
        assert_eq!(run("", "\u{1b}]0;ti"), ("".into(), "\u{1b}]0;ti".into()));
        assert_eq!(
            run("\u{1b}]0;ti", "tle\u{1b}"),
            ("".into(), "\u{1b}]0;title\u{1b}".into())
        );
        assert_eq!(
            run("\u{1b}]0;title\u{1b}", "\\ok"),
            ("\u{1b}]0;title\u{1b}\\ok".into(), "".into())
        );
        assert_eq!(run("", "\u{1b}("), ("".into(), "\u{1b}(".into()));
        assert_eq!(run("\u{1b}(", "Bx"), ("\u{1b}(Bx".into(), "".into()));
    }

    #[test]
    fn keeps_controls_executed_inside_a_stripped_csi() {
        assert_eq!(run("", "\u{1b}[6\r\nn!"), ("\r\n!".into(), "".into()));
        // An ESC abandons the CSI.
        assert_eq!(
            run("", "\u{1b}[12\u{1b}[0mx"),
            ("\u{1b}[0mx".into(), "".into())
        );
        // CAN cancels and the sequence is kept verbatim.
        assert_eq!(
            run("", "\u{1b}[12\u{18}x"),
            ("\u{1b}[12\u{18}x".into(), "".into())
        );
    }

    #[test]
    fn c1_code_points_end_strings() {
        // U+009C (ST) inside a DCS ends it; the DCS is kept whole.
        let dcs = "\u{1b}Pabc\u{9c}x";
        assert_eq!(run("", dcs), (dcs.into(), "".into()));
        // U+009B starts a CSI in ESC form.
        assert_eq!(
            run("", "\u{1b}Pabc\u{9b}31mx"),
            ("\u{1b}Pabc\u{9c}\u{1b}[31mx".into(), "".into())
        );
        // Inside an OSC non-ASCII is payload.
        let osc = "\u{1b}]0;t\u{9c}é\u{7}";
        assert_eq!(run("", osc), (osc.into(), "".into()));
    }

    #[test]
    fn oversized_string_is_dropped_and_closed() {
        let big = format!("\u{1b}]52;c;{}", "A".repeat(MAX_HELD_SEQUENCE_LENGTH + 10));
        let (visible, pending) = run("", &big);
        assert_eq!(visible, "\u{1b}\\");
        assert_eq!(pending, "\u{18}\u{1b}]");
        let (visible, pending) = run(&pending, "more");
        assert_eq!((visible.as_str(), pending.as_str()), ("", "\u{18}\u{1b}]"));
        let (visible, pending) = run(&pending, "end\u{7}after");
        assert_eq!((visible.as_str(), pending.as_str()), ("after", ""));
    }

    #[test]
    fn snapshot_appends_or_reports_unfinished_sequence() {
        assert_eq!(
            snapshot_history("abc".into(), "\u{1b}[3", true),
            SnapshotHistory {
                history: "abc\u{1b}[3".into(),
                history_sequence_state: None
            }
        );
        let long_osc = format!("\u{1b}]52;{}", "A".repeat(MAX_SNAPSHOT_SEQUENCE_LENGTH));
        assert_eq!(
            snapshot_history("abc".into(), &long_osc, true),
            SnapshotHistory {
                history: "abc".into(),
                history_sequence_state: Some(6)
            }
        );
        assert_eq!(
            snapshot_history("abc".into(), &long_osc, false).history,
            "abc\u{1b}]"
        );
        assert_eq!(
            snapshot_history("abc".into(), "\u{18}\u{1b}]", true),
            SnapshotHistory {
                history: "abc".into(),
                history_sequence_state: Some(6)
            }
        );
    }

    #[test]
    fn compacts_long_csi_replay() {
        let held = format!(
            "\u{1b}[{}\r\r\n{}",
            "1;".repeat(3000),
            "\u{7f}".repeat(2000)
        );
        let replay = unfinished_sequence_replay(&held);
        assert!(replay.starts_with("\u{1b}["));
        assert!(replay.chars().count() <= MAX_SNAPSHOT_SEQUENCE_LENGTH);
        assert!(replay.ends_with("\r\n"));
    }
}
