//! Bounded LF-delimited framing for provider stdout.
//!
//! Records split only on LF with one trailing CR stripped. U+2028/U+2029 are
//! ordinary characters inside a record. A record longer than the cap is
//! dropped whole, and its observed length is reported as soon as the cap is
//! crossed so an unterminated record cannot hide behind a request timeout.

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Framed {
    pub lines: Vec<String>,
    /// Observed byte lengths of records that crossed the cap.
    pub dropped_lengths: Vec<usize>,
}

#[derive(Debug)]
pub struct JsonlFramer {
    max_record_bytes: usize,
    buffer: Vec<u8>,
    dropping: bool,
}

impl JsonlFramer {
    pub fn new(max_record_bytes: usize) -> Self {
        Self {
            max_record_bytes,
            buffer: Vec::new(),
            dropping: false,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) -> Framed {
        let mut framed = Framed::default();
        let mut start = 0;
        while start < chunk.len() {
            let newline = chunk[start..].iter().position(|&b| b == b'\n');
            let end = newline.map_or(chunk.len(), |offset| start + offset);
            if !self.dropping {
                let total = self.buffer.len() + end - start;
                if total > self.max_record_bytes {
                    framed.dropped_lengths.push(total);
                    self.buffer = Vec::new();
                    self.dropping = true;
                } else {
                    self.buffer.extend_from_slice(&chunk[start..end]);
                }
            }
            if newline.is_none() {
                break;
            }
            if !self.dropping && !self.buffer.is_empty() {
                let mut record = std::mem::take(&mut self.buffer);
                if record.last() == Some(&b'\r') {
                    record.pop();
                }
                framed
                    .lines
                    .push(String::from_utf8_lossy(&record).into_owned());
            }
            self.buffer.clear();
            self.dropping = false;
            start = end + 1;
        }
        framed
    }

    /// Flushes a final record that was not LF-terminated.
    pub fn finish(&mut self) -> Framed {
        self.push(b"\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_lf_only_and_strips_one_cr() {
        let mut framer = JsonlFramer::new(1024);
        let framed = framer.push("{\"a\":\"x\u{2028}y\"}\r\n\n{\"b\":1}\npart".as_bytes());
        assert_eq!(framed.lines, vec!["{\"a\":\"x\u{2028}y\"}", "{\"b\":1}"]);
        assert_eq!(framer.push(b"ial\n").lines, vec!["partial"]);
    }

    #[test]
    fn reassembles_multibyte_characters_split_across_chunks() {
        let mut framer = JsonlFramer::new(1024);
        let bytes = "é\n".as_bytes();
        assert!(framer.push(&bytes[..1]).lines.is_empty());
        assert_eq!(framer.push(&bytes[1..]).lines, vec!["é"]);
    }

    #[test]
    fn drops_oversized_records_and_recovers_at_the_next_lf() {
        let mut framer = JsonlFramer::new(4);
        let first = framer.push(b"abcdef");
        assert!(first.lines.is_empty());
        assert_eq!(first.dropped_lengths, vec![6]);
        let second = framer.push(b"ghi\nok\n");
        assert_eq!(second.lines, vec!["ok"]);
        assert!(second.dropped_lengths.is_empty());
    }

    #[test]
    fn finish_flushes_an_unterminated_record() {
        let mut framer = JsonlFramer::new(64);
        framer.push(b"{\"t\":1}");
        assert_eq!(framer.finish().lines, vec!["{\"t\":1}"]);
        assert!(framer.finish().lines.is_empty());
    }
}
