//! Splitting of large websocket text frames and Ack window negotiation.

/// Old clients omit these; old servers ignore them.
pub const SOCKET_FRAME_PARTS_QUERY_PARAM: &str = "frameParts";
pub const SOCKET_ACK_WINDOW_QUERY_PARAM: &str = "ackWindow";
pub const DEFAULT_SOCKET_ACK_WINDOW: usize = 4;
pub const MAX_SOCKET_ACK_WINDOW: usize = 4;

/// WebSocket messages arrive whole. At 4,000 bytes/s each part takes about
/// 12 seconds, leaving margin before the client's 15-second liveness timeout.
pub const SOCKET_FRAME_PART_BYTES: usize = 48 * 1024;

/// No JSON message starts with a record separator. It marks every part but the last.
pub const PART_PREFIX: char = '\u{1e}';

/// The frame a joining client reports for each held-back part.
pub const PART_RECEIVED_FRAME: &str = r#"{"_tag":"Pong"}"#;

/// Parses the negotiated Ack window: digits only, clamped to
/// `1..=MAX_SOCKET_ACK_WINDOW`; anything else means 1.
pub fn parse_socket_ack_window(value: Option<&str>) -> usize {
    let Some(value) = value else { return 1 };
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return 1;
    }
    // Longer digit runs overflow; they are above the cap either way.
    value
        .parse::<usize>()
        .unwrap_or(MAX_SOCKET_ACK_WINDOW)
        .clamp(1, MAX_SOCKET_ACK_WINDOW)
}

/// Splits a frame into parts of at most `part_bytes` UTF-8 bytes, never
/// inside a character. Every part but the last starts with [`PART_PREFIX`].
pub fn split_socket_frame(frame: &str, part_bytes: usize) -> Vec<String> {
    if frame.len() <= part_bytes {
        return vec![frame.to_owned()];
    }
    let mut parts = Vec::new();
    let mut start = 0;
    let mut bytes = PART_PREFIX.len_utf8();
    for (index, ch) in frame.char_indices() {
        let size = ch.len_utf8();
        if bytes + size > part_bytes && index > start {
            let mut part = String::with_capacity(index - start + 1);
            part.push(PART_PREFIX);
            part.push_str(&frame[start..index]);
            parts.push(part);
            start = index;
            bytes = PART_PREFIX.len_utf8();
        }
        bytes += size;
    }
    parts.push(frame[start..].to_owned());
    parts
}

/// Client side of [`split_socket_frame`]: joins parts back into whole frames.
#[derive(Debug, Default)]
pub struct FramePartJoiner {
    pending: String,
}

impl FramePartJoiner {
    /// Returns the frame to hand on: the placeholder while parts are held
    /// back, the whole frame once its last part arrives.
    pub fn join(&mut self, frame: &str) -> String {
        if let Some(part) = frame.strip_prefix(PART_PREFIX) {
            self.pending.push_str(part);
            return PART_RECEIVED_FRAME.to_owned();
        }
        if self.pending.is_empty() {
            return frame.to_owned();
        }
        let mut whole = std::mem::take(&mut self.pending);
        whole.push_str(frame);
        whole
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_window_is_clamped_and_strict() {
        assert_eq!(parse_socket_ack_window(None), 1);
        assert_eq!(parse_socket_ack_window(Some("")), 1);
        assert_eq!(parse_socket_ack_window(Some("-2")), 1);
        assert_eq!(parse_socket_ack_window(Some("2x")), 1);
        assert_eq!(parse_socket_ack_window(Some("0")), 1);
        assert_eq!(parse_socket_ack_window(Some("3")), 3);
        assert_eq!(parse_socket_ack_window(Some("99")), MAX_SOCKET_ACK_WINDOW);
        assert_eq!(
            parse_socket_ack_window(Some("99999999999999999999999999")),
            MAX_SOCKET_ACK_WINDOW
        );
    }

    #[test]
    fn small_frames_pass_through() {
        assert_eq!(split_socket_frame("{}", 16), vec!["{}".to_owned()]);
    }

    #[test]
    fn splits_on_character_boundaries_and_round_trips() {
        let frame = "aé😀b".repeat(40);
        let parts = split_socket_frame(&frame, 16);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(part.len() <= 16);
        }
        let (last, rest) = parts.split_last().unwrap();
        assert!(rest.iter().all(|part| part.starts_with(PART_PREFIX)));
        assert!(!last.starts_with(PART_PREFIX));

        let mut joiner = FramePartJoiner::default();
        let mut out = Vec::new();
        for part in &parts {
            out.push(joiner.join(part));
        }
        assert_eq!(out.last().unwrap(), &frame);
        assert!(out[..out.len() - 1]
            .iter()
            .all(|f| f == PART_RECEIVED_FRAME));
    }
}
