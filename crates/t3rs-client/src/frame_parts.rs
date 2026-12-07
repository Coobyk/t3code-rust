//! Websocket frame parts: large text frames travel as several parts so one
//! frame never monopolizes the socket.

/// Query parameter that asks the server to split large frames.
pub const SOCKET_FRAME_PARTS_QUERY_PARAM: &str = "frameParts";
/// Query parameter that advertises how many chunks the client acks at once.
pub const SOCKET_ACK_WINDOW_QUERY_PARAM: &str = "ackWindow";
pub const DEFAULT_SOCKET_ACK_WINDOW: u32 = 4;
pub const MAX_SOCKET_ACK_WINDOW: u32 = 4;
/// Streams the server windows by bytes; each of their chunks is acked.
pub const SOCKET_BYTE_WINDOWED_STREAMS: [&str; 2] = ["terminal.attach", "terminal.observe"];
pub const SOCKET_FRAME_PART_BYTES: usize = 48 * 1024;

const PART_PREFIX: char = '\u{1e}';
/// Stands in for a received part so the socket still counts as active.
pub const PART_RECEIVED_FRAME: &str = r#"{"_tag":"Pong"}"#;

pub fn is_byte_windowed_stream(tag: &str) -> bool {
    SOCKET_BYTE_WINDOWED_STREAMS.contains(&tag)
}

/// Only plain decimal strings count; anything else means "ack every chunk".
pub fn parse_socket_ack_window(value: Option<&str>) -> u32 {
    let Some(value) = value else { return 1 };
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return 1;
    }
    // Longer than u32 still clamps to the maximum.
    value
        .parse::<u32>()
        .unwrap_or(MAX_SOCKET_ACK_WINDOW)
        .clamp(1, MAX_SOCKET_ACK_WINDOW)
}

/// The window the session uses for a server that advertised `advertised`.
pub fn resolve_ack_window(advertised: Option<f64>) -> u32 {
    match advertised {
        None => 1,
        Some(value) if value.is_nan() => 1,
        Some(value) => (value.floor().max(1.0) as u32).min(DEFAULT_SOCKET_ACK_WINDOW),
    }
}

/// Splits a frame into parts of at most `part_bytes` UTF-8 bytes. Every part
/// but the last starts with the part prefix. Characters are never split.
pub fn split_socket_frame(frame: &str, part_bytes: usize) -> Vec<String> {
    // Mirrors the upstream fast path, which bounds the size by UTF-16 length.
    if frame.encode_utf16().count() * 3 <= part_bytes {
        return vec![frame.to_string()];
    }
    let prefix_bytes = PART_PREFIX.len_utf8();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut bytes = prefix_bytes;
    for (index, ch) in frame.char_indices() {
        let size = ch.len_utf8();
        if bytes + size > part_bytes {
            parts.push(format!("{PART_PREFIX}{}", &frame[start..index]));
            start = index;
            bytes = prefix_bytes;
        }
        bytes += size;
    }
    parts.push(frame[start..].to_string());
    parts
}

/// Reassembles frames split by [`split_socket_frame`].
#[derive(Debug, Default)]
pub struct FramePartJoiner {
    pending: String,
}

impl FramePartJoiner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the whole frame once its last part arrives, and `None` for an
    /// intermediate part.
    pub fn push(&mut self, frame: &str) -> Option<String> {
        if let Some(part) = frame.strip_prefix(PART_PREFIX) {
            self.pending.push_str(part);
            return None;
        }
        if self.pending.is_empty() {
            return Some(frame.to_string());
        }
        let mut whole = std::mem::take(&mut self.pending);
        whole.push_str(frame);
        Some(whole)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_window_accepts_only_decimal_strings() {
        assert_eq!(parse_socket_ack_window(None), 1);
        assert_eq!(parse_socket_ack_window(Some("")), 1);
        assert_eq!(parse_socket_ack_window(Some("abc")), 1);
        assert_eq!(parse_socket_ack_window(Some("-2")), 1);
        assert_eq!(parse_socket_ack_window(Some("2.5")), 1);
        assert_eq!(parse_socket_ack_window(Some("0")), 1);
        assert_eq!(parse_socket_ack_window(Some("3")), 3);
        assert_eq!(parse_socket_ack_window(Some("400")), 4);
        assert_eq!(parse_socket_ack_window(Some("99999999999999999999")), 4);
    }

    #[test]
    fn resolves_advertised_window() {
        assert_eq!(resolve_ack_window(None), 1);
        assert_eq!(resolve_ack_window(Some(0.0)), 1);
        assert_eq!(resolve_ack_window(Some(2.9)), 2);
        assert_eq!(resolve_ack_window(Some(64.0)), 4);
    }

    #[test]
    fn small_frames_stay_whole() {
        assert_eq!(split_socket_frame("hello", 64), vec!["hello".to_string()]);
    }

    #[test]
    fn splits_and_joins_without_breaking_characters() {
        let frame = "aé😀漢".repeat(200);
        let parts = split_socket_frame(&frame, 64);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(part.len() <= 64);
        }
        for part in &parts[..parts.len() - 1] {
            assert!(part.starts_with(PART_PREFIX));
        }
        assert!(!parts.last().unwrap().starts_with(PART_PREFIX));

        let mut joiner = FramePartJoiner::new();
        let mut joined = None;
        for part in &parts {
            assert!(joined.is_none());
            joined = joiner.push(part);
        }
        assert_eq!(joined.as_deref(), Some(frame.as_str()));
        assert_eq!(joiner.push("next").as_deref(), Some("next"));
    }
}
