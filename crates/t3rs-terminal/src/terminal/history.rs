//! Bounded, replayable terminal history.

use std::collections::VecDeque;

use super::sequence::{
    terminal_sequence_end, terminal_sequence_state_after, TERMINAL_SEQUENCE_GROUND,
};

pub const DEFAULT_HISTORY_LINE_LIMIT: usize = 5_000;
pub const DEFAULT_HISTORY_BYTE_LIMIT: usize = 8 * 1024 * 1024;
const MAX_HISTORY_CHUNK_BYTES: usize = 16 * 1024;

#[derive(Debug)]
struct Chunk {
    data: String,
    line_breaks: usize,
}

fn count_line_breaks(data: &str) -> usize {
    data.bytes().filter(|b| *b == b'\n').count()
}

/// Where the last persisted write left the on-disk log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersistenceCursor {
    generation: u64,
    offset: u64,
    file_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceUpdate {
    pub data: String,
    /// Append `data` to the log rather than replacing it.
    pub append: bool,
    pub cursor: PersistenceCursor,
}

/// Keeps the last `max_lines` lines and `max_bytes` UTF-8 bytes of output in chunks, so appends
/// never re-concatenate the whole buffer, and never starts inside a control sequence.
#[derive(Debug)]
pub struct BoundedTerminalHistory {
    max_lines: usize,
    max_bytes: usize,
    chunks: VecDeque<Chunk>,
    byte_length: usize,
    line_breaks: usize,
    ends_with_newline: bool,
    /// The terminal parser's state at the first retained byte, which is where a replay starts.
    sequence_state: u8,
    generation: u64,
    appended_bytes: u64,
}

impl BoundedTerminalHistory {
    pub fn new(max_lines: usize, initial: &str, max_bytes: usize) -> Self {
        let mut history = Self {
            max_lines,
            max_bytes,
            chunks: VecDeque::new(),
            byte_length: 0,
            line_breaks: 0,
            ends_with_newline: false,
            sequence_state: TERMINAL_SEQUENCE_GROUND,
            generation: 0,
            appended_bytes: 0,
        };
        history.append(initial);
        history
    }

    pub fn byte_length(&self) -> usize {
        self.byte_length
    }

    pub fn is_empty(&self) -> bool {
        self.byte_length == 0
    }

    pub fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.max_bytes == 0 || self.max_lines == 0 {
            self.clear();
            self.appended_bytes = text.len() as u64;
            if self.max_bytes > 0 && text.ends_with('\n') {
                self.append_chunk("\n");
            }
            return;
        }
        self.appended_bytes += text.len() as u64;
        let mut offset = 0;
        while offset < text.len() {
            let mut end = (offset + MAX_HISTORY_CHUNK_BYTES).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.append_chunk(&text[offset..end]);
            self.trim();
            offset = end;
        }
    }

    fn append_chunk(&mut self, data: &str) {
        let line_breaks = count_line_breaks(data);
        match self.chunks.back_mut() {
            Some(previous) if previous.data.len() + data.len() <= MAX_HISTORY_CHUNK_BYTES => {
                previous.data.push_str(data);
                previous.line_breaks += line_breaks;
            }
            _ => self.chunks.push_back(Chunk {
                data: data.to_string(),
                line_breaks,
            }),
        }
        self.byte_length += data.len();
        self.line_breaks += line_breaks;
        self.ends_with_newline = data.ends_with('\n');
    }

    fn discard_chunk(&mut self) {
        if let Some(first) = self.chunks.pop_front() {
            self.sequence_state = terminal_sequence_state_after(self.sequence_state, &first.data);
            self.byte_length -= first.data.len();
            self.line_breaks -= first.line_breaks;
        }
    }

    /// Drops the first `offset` bytes of the first chunk.
    fn trim_chunk(&mut self, offset: usize) {
        let Some(first) = self.chunks.front_mut() else {
            return;
        };
        if offset >= first.data.len() {
            self.discard_chunk();
            return;
        }
        if offset == 0 {
            return;
        }
        let dropped_breaks = count_line_breaks(&first.data[..offset]);
        self.sequence_state =
            terminal_sequence_state_after(self.sequence_state, &first.data[..offset]);
        first.data.drain(..offset);
        first.line_breaks -= dropped_breaks;
        self.byte_length -= offset;
        self.line_breaks -= dropped_breaks;
    }

    fn trim(&mut self) {
        let lines = self.line_breaks + usize::from(!self.ends_with_newline);
        let mut lines_to_drop = lines.saturating_sub(self.max_lines);
        while lines_to_drop > 0 {
            let Some(first) = self.chunks.front() else {
                break;
            };
            if first.line_breaks < lines_to_drop {
                lines_to_drop -= first.line_breaks;
                self.discard_chunk();
                continue;
            }
            let offset = first
                .data
                .bytes()
                .enumerate()
                .filter(|(_, b)| *b == b'\n')
                .nth(lines_to_drop - 1)
                .map_or(first.data.len(), |(at, _)| at + 1);
            self.trim_chunk(offset);
            lines_to_drop = 0;
        }
        while self.byte_length > self.max_bytes {
            let Some(first) = self.chunks.front() else {
                break;
            };
            let bytes_to_drop = self.byte_length - self.max_bytes;
            if first.data.len() <= bytes_to_drop {
                self.discard_chunk();
                continue;
            }
            let mut offset = bytes_to_drop;
            while !first.data.is_char_boundary(offset) {
                offset += 1;
            }
            self.trim_chunk(offset);
        }
        // A cut inside a control sequence would replay the rest of it as text.
        while self.sequence_state != TERMINAL_SEQUENCE_GROUND {
            let Some(first) = self.chunks.front() else {
                break;
            };
            let end = terminal_sequence_end(self.sequence_state, &first.data);
            self.trim_chunk(end);
        }
        if self.chunks.is_empty() {
            self.ends_with_newline = false;
        }
    }

    pub fn clear(&mut self) {
        self.generation += 1;
        self.appended_bytes = 0;
        self.chunks.clear();
        self.byte_length = 0;
        self.line_breaks = 0;
        self.ends_with_newline = false;
        self.sequence_state = TERMINAL_SEQUENCE_GROUND;
    }

    pub fn value(&self) -> String {
        let mut out = String::with_capacity(self.byte_length);
        for chunk in &self.chunks {
            out.push_str(&chunk.data);
        }
        out
    }

    /// The bytes appended since `previous`, or the whole history when they are no longer all
    /// retained, the history was cleared, or the log would outgrow twice the byte limit.
    pub fn persistence_update(&self, previous: Option<PersistenceCursor>) -> PersistenceUpdate {
        let offset = self.appended_bytes;
        let mut data: Option<String> = None;
        if let Some(previous) = previous.filter(|p| p.generation == self.generation) {
            let mut remaining = offset.saturating_sub(previous.offset) as usize;
            let mut tail: Vec<&str> = Vec::new();
            let mut aligned = true;
            for chunk in self.chunks.iter().rev() {
                if remaining == 0 {
                    break;
                }
                let take = remaining.min(chunk.data.len());
                let start = chunk.data.len() - take;
                if !chunk.data.is_char_boundary(start) {
                    aligned = false;
                    break;
                }
                tail.push(&chunk.data[start..]);
                remaining -= take;
            }
            if remaining == 0 && aligned {
                data = Some(tail.into_iter().rev().collect());
            }
        }
        // Keep the on-disk log bounded while amortizing compaction across new output.
        // Readers already cap the plain-text tail by bytes and lines.
        match (data, previous) {
            (Some(data), Some(previous))
                if previous.file_bytes + data.len() as u64 <= (self.max_bytes as u64) * 2 =>
            {
                let file_bytes = previous.file_bytes + data.len() as u64;
                PersistenceUpdate {
                    data,
                    append: true,
                    cursor: PersistenceCursor {
                        generation: self.generation,
                        offset,
                        file_bytes,
                    },
                }
            }
            _ => {
                let data = self.value();
                let file_bytes = data.len() as u64;
                PersistenceUpdate {
                    data,
                    append: false,
                    cursor: PersistenceCursor {
                        generation: self.generation,
                        offset,
                        file_bytes,
                    },
                }
            }
        }
    }
}

/// Pop beyond eight-entry Kitty keyboard stacks on both screens before clearing flags. A 1049
/// round trip preserves the main cursor, text, and scrollback.
const INHERITED_INPUT_RESET: &str = concat!(
    "\u{1b}[?1049h\u{1b}[<100u\u{1b}[=0;1u\u{1b}[?1049l",
    "\u{1b}[?1;9;66;67;1000;1002;1003;1004;1005;1006;1015;2004l",
    "\u{1b}[?25;1035;1036h\u{1b}[<100u\u{1b}[=0;1u\u{1b}[>4m",
);

/// Which alternate-screen mode (47, 1047 or 1049) the text leaves the terminal in, if any.
fn inherited_alternate_screen(history: &str) -> Option<u32> {
    let bytes = history.as_bytes();
    let mut alternate: Option<u32> = None;
    let mut index = 0;
    while let Some(at) = history[index..].find('\u{1b}') {
        let start = index + at;
        index = start + 1;
        match bytes.get(start + 1) {
            Some(b'c') => alternate = None,
            Some(b'[') if bytes.get(start + 2) == Some(&b'?') => {
                let params_start = start + 3;
                let mut end = params_start;
                while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b';') {
                    end += 1;
                }
                let Some(final_byte) = bytes.get(end).filter(|b| matches!(b, b'h' | b'l')) else {
                    continue;
                };
                if end == params_start {
                    continue;
                }
                for parameter in history[params_start..end].split(';') {
                    if let Ok(mode @ (47 | 1047 | 1049)) = parameter.parse::<u32>() {
                        alternate = if *final_byte == b'h' {
                            Some(alternate.unwrap_or(mode))
                        } else {
                            None
                        };
                    }
                }
                index = end + 1;
            }
            _ => {}
        }
    }
    alternate
}

/// History restored from a previous shell may have left input modes enabled (mouse reporting,
/// bracketed paste, the alternate screen). Append a reset so the new shell starts clean.
pub fn neutralize_inherited_history(history: &str, max_lines: usize, max_bytes: usize) -> String {
    // Scan exactly the cold replay window, reserving the entire longest reset so neither the
    // server nor the client can trim away the entry after we choose its exit.
    let reset_bytes = if history.contains('\u{1b}') {
        INHERITED_INPUT_RESET.len() + "\u{1b}7\u{1b}[?1049l".len()
    } else {
        0
    };
    // The suffix occupies the empty line after a trailing newline, too.
    let lines = if reset_bytes > 0 && history.ends_with('\n') {
        max_lines.saturating_sub(1)
    } else {
        max_lines
    };
    let history =
        BoundedTerminalHistory::new(lines, history, max_bytes.saturating_sub(reset_bytes)).value();
    if !history.contains('\u{1b}') {
        return history;
    }
    // An unconditional 1049 reset restores a stale saved cursor on the main screen. The exit
    // must match the inherited screen's cursor-save behavior.
    let leave = match inherited_alternate_screen(&history) {
        Some(mode) => format!("\u{1b}7\u{1b}[?{mode}l"),
        None => String::new(),
    };
    format!("{history}{leave}{INHERITED_INPUT_RESET}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_lines() {
        let mut history = BoundedTerminalHistory::new(3, "", 1024);
        history.append("a\nb\nc\nd\ne");
        assert_eq!(history.value(), "c\nd\ne");
        history.append("\n");
        // A trailing newline does not start a counted line.
        assert_eq!(history.value(), "c\nd\ne\n");
        history.append("f");
        assert_eq!(history.value(), "d\ne\nf");
    }

    #[test]
    fn caps_bytes_on_code_point_boundaries() {
        let mut history = BoundedTerminalHistory::new(100, "", 5);
        history.append("ab€€");
        assert_eq!(history.value(), "€");
        assert_eq!(history.byte_length(), 3);
    }

    #[test]
    fn never_starts_inside_a_control_sequence() {
        let mut history = BoundedTerminalHistory::new(100, "", 8);
        history.append("xx\u{1b}[38;5;1mREADY");
        // The byte cut lands inside the CSI; its remainder is dropped too.
        assert_eq!(history.value(), "READY");
        let mut history = BoundedTerminalHistory::new(2, "", 1024);
        history.append("\u{1b}]0;ti\ntle\u{7}one\ntwo");
        assert_eq!(history.value(), "one\ntwo");
    }

    #[test]
    fn large_appends_are_chunked_and_bounded() {
        let mut history = BoundedTerminalHistory::new(1_000_000, "", 40_000);
        history.append(&"é".repeat(60_000));
        assert_eq!(history.byte_length(), 40_000);
        assert_eq!(history.value(), "é".repeat(20_000));
    }

    #[test]
    fn zero_limits_keep_nothing() {
        let mut history = BoundedTerminalHistory::new(0, "", 1024);
        history.append("abc\n");
        assert_eq!(history.value(), "\n");
        let mut history = BoundedTerminalHistory::new(10, "", 0);
        history.append("abc\n");
        assert_eq!(history.value(), "");
    }

    #[test]
    fn persistence_appends_then_compacts() {
        let mut history = BoundedTerminalHistory::new(100, "", 10);
        history.append("abc");
        let first = history.persistence_update(None);
        assert_eq!((first.data.as_str(), first.append), ("abc", false));
        history.append("de");
        let second = history.persistence_update(Some(first.cursor));
        assert_eq!((second.data.as_str(), second.append), ("de", true));
        assert!(history
            .persistence_update(Some(second.cursor))
            .data
            .is_empty());
        // Trimmed output cannot be appended from a stale offset.
        history.append("0123456789ABCDEF");
        let third = history.persistence_update(Some(second.cursor));
        assert_eq!((third.data.as_str(), third.append), ("6789ABCDEF", false));
        // The log is rewritten once it would exceed twice the byte limit.
        history.append("ghijklmn");
        let fourth = history.persistence_update(Some(third.cursor));
        assert_eq!((fourth.data.as_str(), fourth.append), ("ghijklmn", true));
        history.append("opq");
        let fifth = history.persistence_update(Some(fourth.cursor));
        assert_eq!(
            (fifth.data.as_str(), fifth.append),
            ("ghijklmnopq"[1..].to_string().as_str(), false)
        );
        // Clearing starts a new generation.
        history.clear();
        let cleared = history.persistence_update(Some(fifth.cursor));
        assert_eq!((cleared.data.as_str(), cleared.append), ("", false));
    }

    #[test]
    fn neutralizes_inherited_modes() {
        assert_eq!(neutralize_inherited_history("plain\n", 10, 4096), "plain\n");
        let on_main = neutralize_inherited_history("\u{1b}[?1000hx", 10, 4096);
        assert_eq!(on_main, format!("\u{1b}[?1000hx{INHERITED_INPUT_RESET}"));
        let on_alt = neutralize_inherited_history("\u{1b}[?1049hvim", 10, 4096);
        assert_eq!(
            on_alt,
            format!("\u{1b}[?1049hvim\u{1b}7\u{1b}[?1049l{INHERITED_INPUT_RESET}")
        );
        let left = neutralize_inherited_history("\u{1b}[?1047h\u{1b}[?1047lx", 10, 4096);
        assert!(!left.contains("\u{1b}7"));
        let reset = neutralize_inherited_history("\u{1b}[?47h\u{1b}cx", 10, 4096);
        assert!(!reset.contains("\u{1b}7"));
    }
}
