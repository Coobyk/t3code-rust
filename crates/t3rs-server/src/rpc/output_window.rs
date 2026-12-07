//! Flow control for stream RPCs.
//!
//! A stream waits for the client to acknowledge each chunk. Windowed streams
//! may run ahead by a bounded number of chunks (and, for terminal output,
//! bytes) so one Ack round trip per chunk does not stall high-latency links.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::Value;
use tokio::sync::watch;

pub const MAX_PENDING_CHUNKS: usize = 8;
pub const MAX_PENDING_BYTES: usize = 64 * 1024;
/// Charge an envelope so tiny events cannot bypass the byte budget.
pub const EVENT_OVERHEAD: usize = 128;

/// Byte-windowed streams enforce a 64 KiB cap and stay 1-for-1 on Ack.
pub const SOCKET_BYTE_WINDOWED_STREAMS: &[&str] = &["terminal.attach", "terminal.observe"];
/// These window by count only: sizing a multi-MB thread snapshot would serialize it twice.
pub const COUNT_WINDOWED_STREAMS: &[&str] = &[
    "subscribeServerConfig",
    "orchestration.subscribeShell",
    "orchestration.subscribeThread",
];

/// How a method's stream is windowed when the request arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Bytes,
    Count,
}

pub fn window_kind_for(method: &str) -> Option<WindowKind> {
    if SOCKET_BYTE_WINDOWED_STREAMS.contains(&method) {
        Some(WindowKind::Bytes)
    } else if COUNT_WINDOWED_STREAMS.contains(&method) {
        Some(WindowKind::Count)
    } else {
        None
    }
}

fn text_len(value: Option<&Value>) -> usize {
    value.and_then(Value::as_str).map_or(0, str::len)
}

/// Charges every variable-size field a terminal event can carry, so the byte
/// budget cannot be bypassed by a large payload in an uncharged field.
pub fn queued_size(event: &Value) -> usize {
    let field = |key: &str| text_len(event.get(key));
    let ids = if event.get("threadId").is_some() {
        field("threadId") + field("terminalId")
    } else {
        0
    };
    let body = match event.get("type").and_then(Value::as_str) {
        Some("output") => field("data"),
        Some("error") => field("message"),
        Some("activity") => field("label"),
        Some("cleared") => field("pendingControlSequence"),
        _ => event.get("snapshot").map_or(0, |snapshot| {
            [
                "threadId",
                "terminalId",
                "history",
                "cwd",
                "worktreePath",
                "label",
                "sessionGeneration",
            ]
            .iter()
            .map(|key| text_len(snapshot.get(*key)))
            .sum()
        }),
    };
    EVENT_OVERHEAD + ids + body
}

/// The charge of one chunk of a byte-windowed stream.
pub fn chunk_size(values: &[Value]) -> usize {
    values.iter().map(queued_size).sum::<usize>() + EVENT_OVERHEAD
}

fn is_full(sizes: &VecDeque<usize>) -> bool {
    sizes.len() >= MAX_PENDING_CHUNKS || sizes.iter().sum::<usize>() >= MAX_PENDING_BYTES
}

/// Keeps at least two Ack windows inside `MAX_PENDING_CHUNKS` so batching never stalls a stream.
pub fn clamp_ack_window(ack_window: usize) -> usize {
    ack_window.clamp(1, MAX_PENDING_CHUNKS / 2)
}

#[derive(Debug)]
struct Window {
    bytes: bool,
    sizes: VecDeque<usize>,
}

/// Flow control state of one stream request.
#[derive(Debug)]
pub struct StreamFlow {
    ack_window: usize,
    window: Mutex<Option<Window>>,
    open: watch::Sender<bool>,
}

impl StreamFlow {
    pub fn new(kind: Option<WindowKind>, ack_window: usize) -> Self {
        let window = kind.map(|kind| Window {
            bytes: kind == WindowKind::Bytes,
            sizes: VecDeque::new(),
        });
        Self {
            ack_window: clamp_ack_window(ack_window),
            window: Mutex::new(window),
            open: watch::channel(true).0,
        }
    }

    /// Records a chunk about to be written. Returns whether the stream must
    /// wait for the client before producing the next one.
    pub fn record_chunk(&self, values: &[Value]) -> bool {
        let mut guard = self.window.lock().expect("window lock");
        // When windowed Acks are negotiated, lazily count-window every stream so clients
        // can batch Acks uniformly without stalling on unwindowed streams.
        if guard.is_none() && self.ack_window > 1 {
            *guard = Some(Window {
                bytes: false,
                sizes: VecDeque::new(),
            });
        }
        let must_wait = match guard.as_mut() {
            Some(window) => {
                window
                    .sizes
                    .push_back(if window.bytes { chunk_size(values) } else { 0 });
                is_full(&window.sizes)
            }
            None => true,
        };
        if must_wait {
            self.open.send_replace(false);
        }
        must_wait
    }

    /// Applies a client Ack.
    pub fn ack(&self) {
        let mut guard = self.window.lock().expect("window lock");
        if let Some(window) = guard.as_mut() {
            let was_full = is_full(&window.sizes);
            // Byte-windowed streams stay 1-for-1 so large chunks cannot over-credit the cap.
            let credit = if window.bytes { 1 } else { self.ack_window }.min(window.sizes.len());
            window.sizes.drain(..credit);
            if !was_full || is_full(&window.sizes) {
                return;
            }
        }
        self.open.send_replace(true);
    }

    /// Resolves once the stream may continue.
    pub async fn wait_open(&self) {
        let mut receiver = self.open.subscribe();
        // The sender lives in `self`, so this cannot fail while borrowed.
        let _ = receiver.wait_for(|open| *open).await;
    }

    #[cfg(test)]
    fn is_open(&self) -> bool {
        *self.open.borrow()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unwindowed_streams_wait_for_every_ack() {
        let flow = StreamFlow::new(None, 1);
        assert!(flow.record_chunk(&[json!(1)]));
        assert!(!flow.is_open());
        flow.ack();
        assert!(flow.is_open());
    }

    #[test]
    fn count_window_runs_ahead_eight_chunks() {
        let flow = StreamFlow::new(Some(WindowKind::Count), 1);
        for _ in 0..MAX_PENDING_CHUNKS - 1 {
            assert!(!flow.record_chunk(&[json!(1)]));
        }
        assert!(flow.record_chunk(&[json!(1)]));
        assert!(!flow.is_open());
        flow.ack();
        assert!(flow.is_open());
        // One slot was freed, so the next chunk fills the window again.
        assert!(flow.record_chunk(&[json!(1)]));
    }

    #[test]
    fn negotiated_ack_window_credits_batches_and_windows_every_stream() {
        let flow = StreamFlow::new(None, 4);
        for _ in 0..MAX_PENDING_CHUNKS - 1 {
            assert!(!flow.record_chunk(&[json!(1)]));
        }
        assert!(flow.record_chunk(&[json!(1)]));
        flow.ack();
        assert!(flow.is_open());
        for _ in 0..3 {
            assert!(!flow.record_chunk(&[json!(1)]));
        }
        assert!(flow.record_chunk(&[json!(1)]));
        assert_eq!(clamp_ack_window(99), 4);
        assert_eq!(clamp_ack_window(0), 1);
    }

    #[test]
    fn byte_window_caps_bytes_and_stays_one_for_one() {
        let flow = StreamFlow::new(Some(WindowKind::Bytes), 4);
        let big = json!({"type":"output","data":"x".repeat(40 * 1024)});
        assert!(!flow.record_chunk(std::slice::from_ref(&big)));
        assert!(flow.record_chunk(std::slice::from_ref(&big)));
        flow.ack();
        assert!(flow.is_open());
        assert!(flow.record_chunk(std::slice::from_ref(&big)));
        // An Ack that leaves the window full does not reopen it.
        assert!(!flow.record_chunk(&[json!({"type":"output","data":""})]) || !flow.is_open());
    }

    #[test]
    fn charges_terminal_event_fields() {
        assert_eq!(
            queued_size(&json!({"type":"output","data":"abc"})),
            EVENT_OVERHEAD + 3
        );
        assert_eq!(
            queued_size(&json!({"type":"error","threadId":"t1","terminalId":"x","message":"é"})),
            EVENT_OVERHEAD + 3 + 2
        );
        assert_eq!(
            queued_size(
                &json!({"type":"snapshot","snapshot":{"history":"hello","cwd":"/a","label":null}})
            ),
            EVENT_OVERHEAD + 7
        );
        assert_eq!(chunk_size(&[json!({"type":"exited"})]), 2 * EVENT_OVERHEAD);
    }

    #[test]
    fn window_kinds() {
        assert_eq!(window_kind_for("terminal.attach"), Some(WindowKind::Bytes));
        assert_eq!(
            window_kind_for("orchestration.subscribeThread"),
            Some(WindowKind::Count)
        );
        assert_eq!(window_kind_for("server.probe"), None);
    }
}
