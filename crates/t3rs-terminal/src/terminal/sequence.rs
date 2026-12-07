//! Terminal control-sequence tracking shared by history retention and snapshot replay.
//!
//! The parser state is a small integer that also travels on the wire
//! (`historySequenceState`), so the numeric values are part of the contract.

pub const TERMINAL_SEQUENCE_GROUND: u8 = 0;
pub const SEQUENCE_ESCAPE: u8 = 1;
pub const SEQUENCE_ESCAPE_INTERMEDIATE: u8 = 2;
pub const SEQUENCE_CSI: u8 = 3;
pub const SEQUENCE_DCS: u8 = 4;
pub const SEQUENCE_SOS_PM_APC: u8 = 5;
pub const SEQUENCE_OSC: u8 = 6;

/// Maximum UTF-16 length of one terminal write on the wire.
pub const TERMINAL_WRITE_MAX_LENGTH: usize = 65_536;
pub const TERMINAL_BRACKETED_PASTE_START: &str = "\u{1b}[200~";
pub const TERMINAL_BRACKETED_PASTE_END: &str = "\u{1b}[201~";

fn next_state(state: u8, ch: char, on_c1_return: Option<&mut dyn FnMut(u8, usize)>) -> u8 {
    let unit = ch as u32;
    if unit == 0x1b {
        return SEQUENCE_ESCAPE;
    }
    if state == TERMINAL_SEQUENCE_GROUND || unit == 0x18 || unit == 0x1a {
        return TERMINAL_SEQUENCE_GROUND;
    }
    let mut mode = state & 7;
    if unit < 0x80 {
        return match mode {
            SEQUENCE_ESCAPE => {
                if unit < 0x20 || unit == 0x7f {
                    mode
                } else if unit < 0x30 {
                    SEQUENCE_ESCAPE_INTERMEDIATE
                } else if unit == 0x5b {
                    SEQUENCE_CSI
                } else if unit == 0x5d {
                    SEQUENCE_OSC
                } else if unit == 0x50 {
                    SEQUENCE_DCS
                } else if unit == 0x58 || unit == 0x5e || unit == 0x5f {
                    SEQUENCE_SOS_PM_APC
                } else {
                    TERMINAL_SEQUENCE_GROUND
                }
            }
            SEQUENCE_ESCAPE_INTERMEDIATE => {
                if unit >= 0x30 && unit != 0x7f {
                    TERMINAL_SEQUENCE_GROUND
                } else {
                    mode
                }
            }
            SEQUENCE_CSI => {
                if unit >= 0x40 && unit != 0x7f {
                    TERMINAL_SEQUENCE_GROUND
                } else {
                    mode
                }
            }
            SEQUENCE_OSC => {
                if unit == 0x07 {
                    TERMINAL_SEQUENCE_GROUND
                } else {
                    mode
                }
            }
            _ => mode,
        };
    }
    if mode == SEQUENCE_OSC {
        return mode;
    }
    // Outside ground and OSC the parser reads UTF-8 bytes one at a time, so a continuation
    // byte in 0x80-0x9F acts as a C1 control: most end the sequence, five start another.
    let mut shift: i32 = if unit > 0xffff {
        12
    } else if unit > 0x7ff {
        6
    } else {
        0
    };
    let mut on_c1_return = on_c1_return;
    while shift >= 0 {
        let byte = 0x80 | ((unit >> shift) & 0x3f) as u8;
        shift -= 6;
        if byte >= 0xa0 {
            continue;
        }
        if byte == 0x9d {
            return SEQUENCE_OSC;
        }
        if byte == 0x90 {
            mode = SEQUENCE_DCS;
        } else if byte == 0x9b {
            mode = SEQUENCE_CSI;
        } else if byte == 0x98 || byte >= 0x9e {
            mode = SEQUENCE_SOS_PM_APC;
        } else {
            if let Some(callback) = on_c1_return.as_mut() {
                callback(byte, ((shift + 6) / 6) as usize);
            }
            return TERMINAL_SEQUENCE_GROUND;
        }
    }
    mode
}

/// The parser state after `text`, for a terminal that entered it in `state`.
pub fn terminal_sequence_state_after(state: u8, text: &str) -> u8 {
    if text.is_empty() {
        return state;
    }
    // ESC enters the escape state from every state, so only what follows the last one matters.
    let (mut state, rest) = match text.rfind('\u{1b}') {
        Some(escape) => (SEQUENCE_ESCAPE, &text[escape + 1..]),
        None => (state, text),
    };
    for ch in rest.chars() {
        if state == TERMINAL_SEQUENCE_GROUND {
            break;
        }
        state = next_state(state, ch, None);
    }
    state
}

/// Byte offset in `text` where a terminal that entered it in `state` is first back in ground.
pub fn terminal_sequence_end(state: u8, text: &str) -> usize {
    let mut state = state;
    let mut end = 0;
    for ch in text.chars() {
        if state == TERMINAL_SEQUENCE_GROUND {
            break;
        }
        state = next_state(state, ch, None);
        end += ch.len_utf8();
    }
    end
}

struct Continuation {
    state: u8,
    end: usize,
    control: String,
    replacement_count: usize,
}

fn scan_snapshot_continuation(state: u8, data: &str, limit: usize) -> Continuation {
    let mut control = String::new();
    let mut replacement_count = 0usize;
    // Inside a CSI the terminal executes 0x00-0x0F as they arrive, so a dropped CSI keeps them.
    let mut executed = String::new();
    let mut state = state;
    let mut end = 0;
    for ch in data[..limit].chars() {
        if state == TERMINAL_SEQUENCE_GROUND {
            break;
        }
        if state & 7 == SEQUENCE_CSI && (ch as u32) < 0x10 {
            executed.push(ch);
        }
        let mut replay = |byte: u8, remaining: usize| {
            // Replay IND, NEL, HTS and RI from ground. Any bytes parsed after the control
            // are now stray UTF-8 continuation bytes.
            if matches!(byte, 0x84 | 0x85 | 0x88 | 0x8d) {
                control = format!("\u{1b}{}", (byte - 0x40) as char);
            }
            replacement_count = remaining;
        };
        state = next_state(state, ch, Some(&mut replay));
        end += ch.len_utf8();
    }
    executed.push_str(&control);
    Continuation {
        state,
        end,
        control: executed,
        replacement_count,
    }
}

/// Skip the continuation of an omitted snapshot prefix, retaining any new escape sequence.
pub fn skip_terminal_snapshot_continuation(state: u8, data: &str) -> (u8, String) {
    if data.is_empty() {
        return (state, String::new());
    }
    if state == SEQUENCE_ESCAPE {
        let rest = match data.strip_prefix('\\') {
            Some(rest) => rest.to_string(),
            None => format!("\u{1b}{data}"),
        };
        return (TERMINAL_SEQUENCE_GROUND, rest);
    }
    let escape = data.find('\u{1b}');
    let scan = scan_snapshot_continuation(state, data, escape.unwrap_or(data.len()));
    if scan.state == TERMINAL_SEQUENCE_GROUND || scan.end == data.len() {
        let mut out = scan.control;
        out.push_str(&"\u{fffd}".repeat(scan.replacement_count));
        out.push_str(&data[scan.end..]);
        return (scan.state, out);
    }
    // Hold a final ESC until we know whether it starts a new sequence or completes ST.
    if scan.end + 1 == data.len() {
        return (SEQUENCE_ESCAPE, scan.control);
    }
    let from = if data[scan.end + 1..].starts_with('\\') {
        scan.end + 2
    } else {
        scan.end
    };
    let mut out = scan.control;
    out.push_str(&data[from..]);
    (TERMINAL_SEQUENCE_GROUND, out)
}

/// The final `max_bytes` of UTF-8 a client retains, starting at a code point boundary and
/// outside any control sequence the cut went through.
pub fn retained_terminal_history(history: &str, max_bytes: usize) -> String {
    if max_bytes == 0 {
        return String::new();
    }
    if history.len() <= max_bytes {
        return history.to_string();
    }
    let mut start = history.len() - max_bytes;
    while !history.is_char_boundary(start) {
        start += 1;
    }
    let retained = &history[start..];
    let state = terminal_sequence_state_after(TERMINAL_SEQUENCE_GROUND, &history[..start]);
    if state == TERMINAL_SEQUENCE_GROUND {
        return retained.to_string();
    }
    let escape = retained.find('\u{1b}');
    let scan = scan_snapshot_continuation(state, retained, escape.unwrap_or(retained.len()));
    let tail_start = if scan.state != TERMINAL_SEQUENCE_GROUND
        && retained
            .get(scan.end + 1..)
            .is_some_and(|rest| rest.starts_with('\\'))
    {
        scan.end + 2
    } else {
        scan.end
    };
    let tail = &retained[tail_start..];
    if scan.replacement_count == 0 {
        return format!("{}{}", scan.control, tail);
    }
    // The two-byte ESC form fits where the consumed code point did. Each replacement
    // glyph takes three bytes, so keep only as many as fit alongside the control and tail.
    let available = max_bytes.saturating_sub(tail.len() + scan.control.len());
    format!(
        "{}{}{}",
        scan.control,
        "\u{fffd}".repeat(scan.replacement_count.min(available / 3)),
        tail
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedSnapshotHistory {
    pub history: String,
    pub history_sequence_state: Option<u8>,
}

/// Keep a whole unfinished prefix when possible, or skip its continuation during replay.
pub fn retain_terminal_snapshot_history(
    history: &str,
    max_bytes: usize,
) -> RetainedSnapshotHistory {
    let retained = retained_terminal_history(history, max_bytes);
    // The last ESC starts a sequence independently of the discarded prefix. Without one in
    // the retained text, a history ending outside ground was cut inside its final sequence.
    let state = match history.rfind('\u{1b}') {
        Some(start) if !retained.contains('\u{1b}') => {
            terminal_sequence_state_after(TERMINAL_SEQUENCE_GROUND, &history[start..])
        }
        _ => TERMINAL_SEQUENCE_GROUND,
    };
    RetainedSnapshotHistory {
        history: retained,
        history_sequence_state: (state != TERMINAL_SEQUENCE_GROUND).then_some(state),
    }
}

/// Splits input into writes that fit one wire message, measured in UTF-16 code units so the
/// limit matches what clients enforce. Never splits a code point.
pub fn chunk_terminal_write(data: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut units = 0;
    for (index, ch) in data.char_indices() {
        let width = ch.len_utf16();
        if units + width > TERMINAL_WRITE_MAX_LENGTH {
            chunks.push(&data[start..index]);
            start = index;
            units = 0;
        }
        units += width;
    }
    if start < data.len() {
        chunks.push(&data[start..]);
    }
    chunks
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WritePhase {
    Start,
    Continue,
    End,
    Abort,
}

pub fn terminal_write_phase(index: usize, count: usize) -> Option<WritePhase> {
    if count <= 1 {
        return None;
    }
    Some(if index == 0 {
        WritePhase::Start
    } else if index == count - 1 {
        WritePhase::End
    } else {
        WritePhase::Continue
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_after_clipped_csi() {
        let state = terminal_sequence_state_after(TERMINAL_SEQUENCE_GROUND, "\u{1b}[3");
        assert_eq!(state, SEQUENCE_CSI);
        assert_eq!(
            skip_terminal_snapshot_continuation(state, "\r\n1mREADY"),
            (TERMINAL_SEQUENCE_GROUND, "\r\nREADY".to_string())
        );
        assert_eq!(
            retain_terminal_snapshot_history("\u{1b}[3\r\n1234567", 9),
            RetainedSnapshotHistory {
                history: "\r\n".into(),
                history_sequence_state: Some(state)
            }
        );
    }

    #[test]
    fn drops_clipped_osc_prefix_but_keeps_following_sequence() {
        assert_eq!(
            retained_terminal_history("\u{1b}]0;title\u{1b}[?2004hREADY", 15),
            "\u{1b}[?2004hREADY"
        );
    }

    #[test]
    fn holds_trailing_escape_until_next_chunk() {
        let (state, data) = skip_terminal_snapshot_continuation(SEQUENCE_OSC, "title\u{1b}");
        assert_eq!((state, data.as_str()), (SEQUENCE_ESCAPE, ""));
        assert_eq!(
            skip_terminal_snapshot_continuation(state, "\\ok"),
            (TERMINAL_SEQUENCE_GROUND, "ok".to_string())
        );
        assert_eq!(
            skip_terminal_snapshot_continuation(state, "[1mok"),
            (TERMINAL_SEQUENCE_GROUND, "\u{1b}[1mok".to_string())
        );
    }

    #[test]
    fn osc_ends_at_bel_and_can_returns_to_ground() {
        assert_eq!(
            terminal_sequence_state_after(0, "\u{1b}]0;x\u{7}"),
            TERMINAL_SEQUENCE_GROUND
        );
        assert_eq!(terminal_sequence_state_after(0, "\u{1b}]0;x"), SEQUENCE_OSC);
        assert_eq!(
            terminal_sequence_state_after(0, "\u{1b}P1$q\u{18}"),
            TERMINAL_SEQUENCE_GROUND
        );
        assert_eq!(terminal_sequence_end(SEQUENCE_CSI, "12;3Hrest"), 5);
    }

    #[test]
    fn c1_bytes_inside_sequences() {
        // U+009B's continuation byte restarts a CSI inside a DCS.
        assert_eq!(next_state(SEQUENCE_DCS, '\u{9b}', None), SEQUENCE_CSI);
        // U+0085 (NEL) ends the sequence and is replayed from ground.
        assert_eq!(
            skip_terminal_snapshot_continuation(SEQUENCE_CSI, "1\u{85}x"),
            (TERMINAL_SEQUENCE_GROUND, "\u{1b}Ex".to_string())
        );
        // Non-ASCII stays inside an OSC.
        assert_eq!(next_state(SEQUENCE_OSC, '\u{9c}', None), SEQUENCE_OSC);
    }

    #[test]
    fn retained_history_respects_utf8_boundaries() {
        assert_eq!(retained_terminal_history("ab€", 3), "€");
        assert_eq!(retained_terminal_history("ab€", 2), "");
        assert_eq!(retained_terminal_history("abc", 0), "");
        assert_eq!(retained_terminal_history("abc", 10), "abc");
    }

    #[test]
    fn chunks_writes_by_utf16_length() {
        let data = "y".repeat(TERMINAL_WRITE_MAX_LENGTH * 2 + 5);
        let lengths: Vec<usize> = chunk_terminal_write(&data)
            .iter()
            .map(|c| c.len())
            .collect();
        assert_eq!(
            lengths,
            vec![TERMINAL_WRITE_MAX_LENGTH, TERMINAL_WRITE_MAX_LENGTH, 5]
        );
        let emoji = format!("{}😀", "y".repeat(TERMINAL_WRITE_MAX_LENGTH - 1));
        let chunks = chunk_terminal_write(&emoji);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[1], "😀");
        assert!(chunk_terminal_write("").is_empty());
        assert_eq!(terminal_write_phase(0, 1), None);
        assert_eq!(terminal_write_phase(0, 3), Some(WritePhase::Start));
        assert_eq!(terminal_write_phase(1, 3), Some(WritePhase::Continue));
        assert_eq!(terminal_write_phase(2, 3), Some(WritePhase::End));
    }
}
