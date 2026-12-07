//! Output delivery: per-request flow-control windows and the bounded, coalescing event queue
//! between a terminal and one slow consumer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use tokio::sync::Notify;

use super::types::{TerminalAttachEvent, TerminalEvent, TerminalSnapshot};

pub const MAX_PENDING_CHUNKS: usize = 8;
pub const MAX_PENDING_BYTES: usize = 64 * 1024;
/// Charged per event so many tiny events cannot slip under the byte limits.
pub const EVENT_OVERHEAD: usize = 128;
pub const MAX_QUEUED_OUTPUT: usize = 8 * 1024 * 1024;
/// Output arriving within this window is delivered as one batch.
pub const OUTPUT_WINDOW: Duration = Duration::from_millis(10);

fn is_full(sizes: &VecDeque<usize>) -> bool {
    sizes.len() >= MAX_PENDING_CHUNKS || sizes.iter().sum::<usize>() >= MAX_PENDING_BYTES
}

/// An event that can wait in an output queue.
pub trait StreamEvent: Clone + Send + 'static {
    /// The bytes this event is charged while queued, including [`EVENT_OVERHEAD`].
    fn queued_size(&self) -> usize;
    /// `(thread id, terminal id)` when this is an output event.
    fn output_key(&self) -> Option<(&str, &str)>;
    /// Appends `next`'s output to this output event and adopts its sequence.
    fn merge_output(&mut self, next: &Self);
}

fn snapshot_size(snapshot: &TerminalSnapshot) -> usize {
    snapshot.thread_id.len()
        + snapshot.terminal_id.len()
        + snapshot.history.len()
        + snapshot.cwd.len()
        + snapshot.worktree_path.as_ref().map_or(0, String::len)
        + snapshot.label.len()
        + snapshot.session_generation.len()
}

impl StreamEvent for TerminalEvent {
    fn queued_size(&self) -> usize {
        EVENT_OVERHEAD
            + self.thread_id().len()
            + self.terminal_id().len()
            + match self {
                Self::Output { data, .. } => data.len(),
                Self::Error { message, .. } => message.len(),
                Self::Activity { label, .. } => label.len(),
                Self::Cleared {
                    pending_control_sequence,
                    ..
                } => pending_control_sequence.as_ref().map_or(0, String::len),
                Self::Started { snapshot, .. } | Self::Restarted { snapshot, .. } => {
                    snapshot_size(snapshot)
                }
                Self::Exited { .. } | Self::Closed { .. } => 0,
            }
    }

    fn output_key(&self) -> Option<(&str, &str)> {
        match self {
            Self::Output {
                thread_id,
                terminal_id,
                ..
            } => Some((thread_id, terminal_id)),
            _ => None,
        }
    }

    fn merge_output(&mut self, next: &Self) {
        if let (
            Self::Output { data, sequence, .. },
            Self::Output {
                data: more,
                sequence: latest,
                ..
            },
        ) = (self, next)
        {
            data.push_str(more);
            *sequence = *latest;
        }
    }
}

impl StreamEvent for TerminalAttachEvent {
    fn queued_size(&self) -> usize {
        match self {
            Self::Snapshot(snapshot) => EVENT_OVERHEAD + snapshot_size(snapshot),
            Self::Event(event) => event.queued_size(),
        }
    }

    fn output_key(&self) -> Option<(&str, &str)> {
        match self {
            Self::Event(event) => event.output_key(),
            Self::Snapshot(_) => None,
        }
    }

    fn merge_output(&mut self, next: &Self) {
        if let (Self::Event(event), Self::Event(next)) = (self, next) {
            event.merge_output(next);
        }
    }
}

/// The wire size charged for one stream chunk carrying `events`.
pub fn chunk_size<A: StreamEvent>(events: &[A]) -> usize {
    events.iter().map(StreamEvent::queued_size).sum::<usize>() + EVENT_OVERHEAD
}

/// Merges runs of consecutive output events for the same terminal into one event carrying the
/// latest sequence.
pub fn coalesce_batch<A: StreamEvent>(batch: Vec<A>) -> Vec<A> {
    let mut coalesced: Vec<A> = Vec::with_capacity(batch.len());
    for event in batch {
        if let (Some(last), Some(key)) = (coalesced.last_mut(), event.output_key()) {
            if last.output_key() == Some(key) {
                last.merge_output(&event);
                continue;
            }
        }
        coalesced.push(event);
    }
    coalesced
}

#[derive(Debug)]
struct Window {
    bytes: bool,
    sizes: VecDeque<usize>,
}

/// Flow control for streamed responses: a stream stops being acknowledged once the client has
/// [`MAX_PENDING_CHUNKS`] chunks (or [`MAX_PENDING_BYTES`] for byte-windowed streams)
/// outstanding, and resumes when client acknowledgements reopen the window.
///
/// The transport calls [`OutputWindows::on_chunk`] for each chunk it sends and
/// [`OutputWindows::on_ack`] for each client acknowledgement; both return whether an
/// acknowledgement should be forwarded to the stream producer.
#[derive(Debug)]
pub struct OutputWindows {
    ack_window: usize,
    clients: HashMap<u64, HashMap<String, Window>>,
}

impl OutputWindows {
    /// `ack_window` is how many chunks one client acknowledgement covers on count-windowed
    /// streams, clamped to `1..=MAX_PENDING_CHUNKS / 2`.
    pub fn new(ack_window: usize) -> Self {
        Self {
            ack_window: ack_window.clamp(1, MAX_PENDING_CHUNKS / 2),
            clients: HashMap::new(),
        }
    }

    /// Opens the window for a windowed stream request, pruning clients that disconnected.
    pub fn open(&mut self, client: u64, request: &str, bytes: bool, connected: &HashSet<u64>) {
        self.clients.retain(|id, _| connected.contains(id));
        self.clients
            .entry(client)
            .or_default()
            .entry(request.to_string())
            .or_insert_with(|| Window {
                bytes,
                sizes: VecDeque::new(),
            });
    }

    /// The client interrupted the request, or the stream exited.
    pub fn close(&mut self, client: u64, request: &str) {
        if let Some(windows) = self.clients.get_mut(&client) {
            windows.remove(request);
        }
    }

    /// A client acknowledgement arrived. Returns whether to forward it to the producer:
    /// always for unwindowed requests, otherwise only when it reopens a full window.
    pub fn on_ack(&mut self, client: u64, request: &str) -> bool {
        let Some(window) = self
            .clients
            .get_mut(&client)
            .and_then(|w| w.get_mut(request))
        else {
            return true;
        };
        let was_full = is_full(&window.sizes);
        let acknowledged = if window.bytes { 1 } else { self.ack_window };
        for _ in 0..acknowledged.min(window.sizes.len()) {
            window.sizes.pop_front();
        }
        was_full && !is_full(&window.sizes)
    }

    /// A chunk of `size` bytes (see [`chunk_size`]) is being sent. Returns whether the
    /// transport should acknowledge it to the producer immediately, keeping the stream flowing.
    pub fn on_chunk(
        &mut self,
        client: u64,
        request: &str,
        size: usize,
        connected: &HashSet<u64>,
    ) -> bool {
        let known = self
            .clients
            .get(&client)
            .is_some_and(|w| w.contains_key(request));
        if !known {
            if self.ack_window <= 1 {
                return false;
            }
            self.open(client, request, false, connected);
        }
        let Some(window) = self
            .clients
            .get_mut(&client)
            .and_then(|w| w.get_mut(request))
        else {
            return false;
        };
        window.sizes.push_back(if window.bytes { size } else { 0 });
        !is_full(&window.sizes)
    }
}

type Cleanup = Box<dyn FnOnce() + Send>;

struct QueueState<A> {
    pending: VecDeque<(A, usize)>,
    queued: usize,
    lifecycle: usize,
    overflowed: bool,
    subscription: u64,
    unsubscribe: Option<Cleanup>,
    max_queued: usize,
}

impl<A> QueueState<A> {
    /// Drops the subscription and everything queued. Returns the cleanup to run unlocked.
    fn release(&mut self) -> Option<Cleanup> {
        self.subscription += 1;
        self.pending.clear();
        self.queued = 0;
        self.lifecycle = 0;
        self.unsubscribe.take()
    }

    fn urgent(&self) -> bool {
        self.lifecycle > 0 || self.queued >= MAX_PENDING_BYTES
    }
}

struct Shared<A> {
    state: Mutex<QueueState<A>>,
    ready: Notify,
}

/// Where a subscription delivers its events. Cheap to clone; `push` never blocks and may be
/// called while holding the producer's locks, provided the cleanup registered through
/// [`StreamSink::register_cleanup`] is itself non-blocking.
pub struct StreamSink<A> {
    shared: Arc<Shared<A>>,
    id: u64,
}

impl<A> Clone for StreamSink<A> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            id: self.id,
        }
    }
}

impl<A: StreamEvent> StreamSink<A> {
    pub fn push(&self, event: A) {
        let cleanup = {
            let mut state = self.shared.state.lock().unwrap();
            if self.id != state.subscription {
                return;
            }
            let was_empty = state.pending.is_empty();
            let size = event.queued_size();
            if event.output_key().is_none() {
                state.lifecycle += 1;
            }
            state.queued += size;
            state.pending.push_back((event, size));
            // One event larger than the budget is still delivered: the head is not counted.
            let head = state.pending.front().map_or(0, |(_, size)| *size);
            let mut cleanup = None;
            if state.queued - head > state.max_queued {
                cleanup = state.release();
                state.overflowed = true;
            }
            if was_empty || state.overflowed || state.urgent() {
                self.shared.ready.notify_one();
            }
            cleanup
        };
        if let Some(cleanup) = cleanup {
            cleanup();
        }
    }

    /// Hands the queue the subscription's stop function. Called synchronously while the
    /// listener is installed, so a queue released meanwhile stops it at once.
    pub fn register_cleanup(&self, stop: impl FnOnce() + Send + 'static) {
        let mut state = self.shared.state.lock().unwrap();
        if self.id == state.subscription {
            state.unsubscribe = Some(Box::new(stop));
        } else {
            drop(state);
            stop();
        }
    }
}

pub type SubscribeFuture<E> = Pin<Box<dyn Future<Output = Result<(), E>> + Send>>;
pub type Subscribe<A, E> = Box<dyn Fn(StreamSink<A>) -> SubscribeFuture<E> + Send + Sync>;

/// A pull-based stream of event batches for one consumer.
///
/// Events queue up to `max_queued` bytes. Output is batched for [`OUTPUT_WINDOW`] and
/// coalesced; lifecycle events and large backlogs flush at once. When the consumer falls too
/// far behind, the subscription is dropped and the next pull resubscribes through `resync`
/// (which starts from a fresh snapshot), or ends the stream when there is none.
pub struct TerminalOutputStream<A: StreamEvent, E> {
    shared: Arc<Shared<A>>,
    resync: Option<Subscribe<A, E>>,
    deadline: Instant,
}

impl<A: StreamEvent, E> TerminalOutputStream<A, E> {
    pub async fn open(
        subscribe: Subscribe<A, E>,
        resync: Option<Subscribe<A, E>>,
        max_queued: usize,
    ) -> Result<Self, E> {
        let stream = Self {
            shared: Arc::new(Shared {
                state: Mutex::new(QueueState {
                    pending: VecDeque::new(),
                    queued: 0,
                    lifecycle: 0,
                    overflowed: false,
                    subscription: 0,
                    unsubscribe: None,
                    max_queued,
                }),
                ready: Notify::new(),
            }),
            resync,
            deadline: Instant::now(),
        };
        stream.listen(&subscribe).await?;
        Ok(stream)
    }

    fn release(&self) {
        let cleanup = self.shared.state.lock().unwrap().release();
        if let Some(cleanup) = cleanup {
            cleanup();
        }
    }

    async fn listen(&self, from: &Subscribe<A, E>) -> Result<(), E> {
        let id = {
            let mut state = self.shared.state.lock().unwrap();
            state.subscription += 1;
            state.subscription
        };
        let result = from(StreamSink {
            shared: self.shared.clone(),
            id,
        })
        .await;
        if result.is_err() {
            self.release();
        }
        result
    }

    fn take_batch(state: &mut QueueState<A>) -> Vec<A> {
        let mut batch = Vec::new();
        let mut bytes = 0;
        while let Some((_, size)) = state.pending.front() {
            if !batch.is_empty() && bytes + size > MAX_PENDING_BYTES {
                break;
            }
            let (event, size) = state.pending.pop_front().unwrap();
            bytes += size;
            if event.output_key().is_none() {
                state.lifecycle -= 1;
            }
            batch.push(event);
        }
        state.queued -= bytes;
        coalesce_batch(batch)
    }

    /// The next batch of events, or `None` once the stream overflowed with no way to resync.
    pub async fn next(&mut self) -> Result<Option<Vec<A>>, E> {
        loop {
            let overflowed = {
                let mut state = self.shared.state.lock().unwrap();
                std::mem::take(&mut state.overflowed)
            };
            if overflowed {
                match &self.resync {
                    Some(resync) => self.listen(resync).await?,
                    None => return Ok(None),
                }
                continue;
            }
            let notified = self.shared.ready.notified();
            let wait = {
                let mut state = self.shared.state.lock().unwrap();
                if state.overflowed {
                    continue;
                }
                if state.pending.is_empty() {
                    None
                } else {
                    let now = Instant::now();
                    if now >= self.deadline || state.urgent() {
                        self.deadline = now + OUTPUT_WINDOW;
                        return Ok(Some(Self::take_batch(&mut state)));
                    }
                    Some(self.deadline - now)
                }
            };
            match wait {
                None => notified.await,
                Some(wait) => {
                    tokio::select! {
                        _ = notified => {}
                        _ = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }
    }
}

impl<A: StreamEvent, E> Drop for TerminalOutputStream<A, E> {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn output(sequence: u64, data: &str) -> TerminalEvent {
        TerminalEvent::Output {
            thread_id: "t".into(),
            terminal_id: "term-1".into(),
            sequence,
            data: data.into(),
        }
    }

    fn exited(sequence: u64) -> TerminalEvent {
        TerminalEvent::Exited {
            thread_id: "t".into(),
            terminal_id: "term-1".into(),
            sequence,
            exit_code: Some(0),
            exit_signal: None,
        }
    }

    type Slot = Arc<Mutex<Option<StreamSink<TerminalEvent>>>>;

    fn capture(slot: Slot, stops: Arc<AtomicUsize>) -> Subscribe<TerminalEvent, String> {
        Box::new(move |sink| {
            let slot = slot.clone();
            let stops = stops.clone();
            Box::pin(async move {
                sink.register_cleanup(move || {
                    stops.fetch_add(1, Ordering::SeqCst);
                });
                *slot.lock().unwrap() = Some(sink);
                Ok(())
            })
        })
    }

    fn sink(slot: &Slot) -> StreamSink<TerminalEvent> {
        slot.lock().unwrap().clone().unwrap()
    }

    #[test]
    fn coalesces_consecutive_output_for_one_terminal() {
        let other = TerminalEvent::Output {
            thread_id: "t".into(),
            terminal_id: "term-2".into(),
            sequence: 9,
            data: "x".into(),
        };
        let batch = coalesce_batch(vec![
            output(1, "a"),
            output(2, "b"),
            other.clone(),
            output(3, "c"),
            exited(4),
            output(5, "d"),
        ]);
        assert_eq!(
            batch,
            vec![
                output(2, "ab"),
                other,
                output(3, "c"),
                exited(4),
                output(5, "d")
            ]
        );
    }

    #[test]
    fn charges_overhead_and_variable_fields() {
        assert_eq!(output(1, "héllo").queued_size(), EVENT_OVERHEAD + 1 + 6 + 6);
        assert_eq!(
            chunk_size(&[output(1, "a"), output(2, "b")]),
            EVENT_OVERHEAD * 3 + 2 * 8
        );
    }

    #[test]
    fn byte_window_acks_until_full_and_reopens_on_client_ack() {
        let connected = HashSet::from([1]);
        let mut windows = OutputWindows::new(1);
        windows.open(1, "r", true, &connected);
        // Small chunks: the eighth fills the chunk limit.
        for _ in 0..7 {
            assert!(windows.on_chunk(1, "r", 200, &connected));
        }
        assert!(!windows.on_chunk(1, "r", 200, &connected));
        // The client's ack reopens the window and is forwarded.
        assert!(windows.on_ack(1, "r"));
        // Acks while the window was not full are absorbed.
        assert!(!windows.on_ack(1, "r"));
        // A large chunk fills the byte limit on its own.
        let mut windows = OutputWindows::new(1);
        windows.open(1, "r", true, &connected);
        assert!(!windows.on_chunk(1, "r", MAX_PENDING_BYTES, &connected));
        assert!(windows.on_ack(1, "r"));
    }

    #[test]
    fn count_window_batches_acks_and_prunes_clients() {
        let mut windows = OutputWindows::new(99);
        let connected = HashSet::from([1]);
        // Unknown requests open a count window when acks are batched.
        for _ in 0..7 {
            assert!(windows.on_chunk(1, "r", 0, &connected));
        }
        assert!(!windows.on_chunk(1, "r", 0, &connected));
        // One ack covers four chunks (clamped to half the window).
        assert!(windows.on_ack(1, "r"));
        assert_eq!(windows.clients[&1]["r"].sizes.len(), 4);
        // Unwindowed requests pass acks through; with ack_window 1 chunks are not tracked.
        assert!(windows.on_ack(1, "other"));
        assert!(!OutputWindows::new(1).on_chunk(1, "r", 0, &connected));
        windows.close(1, "r");
        assert!(windows.clients[&1].is_empty());
        windows.open(2, "r", false, &HashSet::from([2]));
        assert!(!windows.clients.contains_key(&1));
    }

    #[tokio::test(start_paused = true)]
    async fn batches_output_within_the_window_and_flushes_lifecycle_events() {
        let slot: Slot = Arc::default();
        let stops = Arc::new(AtomicUsize::new(0));
        let mut stream = TerminalOutputStream::open(
            capture(slot.clone(), stops.clone()),
            None,
            MAX_QUEUED_OUTPUT,
        )
        .await
        .unwrap();
        let sink = sink(&slot);
        sink.push(output(1, "a"));
        assert_eq!(stream.next().await.unwrap().unwrap(), vec![output(1, "a")]);
        // Within the window, output waits and is coalesced.
        sink.push(output(2, "b"));
        let pusher = sink.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(3)).await;
            pusher.push(output(3, "c"));
        });
        let started = tokio::time::Instant::now();
        assert_eq!(stream.next().await.unwrap().unwrap(), vec![output(3, "bc")]);
        assert_eq!(started.elapsed(), OUTPUT_WINDOW);
        // A lifecycle event does not wait for the window.
        sink.push(output(4, "d"));
        sink.push(exited(5));
        let started = tokio::time::Instant::now();
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            vec![output(4, "d"), exited(5)]
        );
        assert_eq!(started.elapsed(), Duration::ZERO);
        drop(stream);
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        // A released queue ignores late events.
        sink.push(output(6, "late"));
    }

    #[tokio::test(start_paused = true)]
    async fn splits_batches_at_the_byte_limit() {
        let slot: Slot = Arc::default();
        let mut stream = TerminalOutputStream::open(
            capture(slot.clone(), Arc::default()),
            None,
            MAX_QUEUED_OUTPUT,
        )
        .await
        .unwrap();
        let sink = sink(&slot);
        let big = "x".repeat(40 * 1024);
        sink.push(output(1, &big));
        sink.push(output(2, &big));
        sink.push(output(3, "y"));
        assert_eq!(stream.next().await.unwrap().unwrap(), vec![output(1, &big)]);
        assert_eq!(
            stream.next().await.unwrap().unwrap(),
            vec![output(3, &format!("{big}y"))]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn overflow_releases_and_resyncs() {
        let slot: Slot = Arc::default();
        let resync_slot: Slot = Arc::default();
        let stops = Arc::new(AtomicUsize::new(0));
        let mut stream = TerminalOutputStream::open(
            capture(slot.clone(), stops.clone()),
            Some(capture(resync_slot.clone(), Arc::default())),
            1_000,
        )
        .await
        .unwrap();
        let first = sink(&slot);
        // One event over the budget is still delivered whole.
        first.push(output(1, &"x".repeat(5_000)));
        assert_eq!(stream.next().await.unwrap().unwrap().len(), 1);
        first.push(output(2, &"x".repeat(900)));
        assert_eq!(stops.load(Ordering::SeqCst), 0);
        first.push(output(3, &"x".repeat(900)));
        assert_eq!(stops.load(Ordering::SeqCst), 1);
        let pusher = resync_slot.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                if let Some(sink) = pusher.lock().unwrap().clone() {
                    sink.push(exited(9));
                    return;
                }
            }
        });
        // The backlog is gone; the stream continues from the resync subscription.
        assert_eq!(stream.next().await.unwrap().unwrap(), vec![exited(9)]);
        first.push(output(5, "stale"));
    }

    #[tokio::test(start_paused = true)]
    async fn overflow_without_resync_ends_the_stream() {
        let slot: Slot = Arc::default();
        let mut stream =
            TerminalOutputStream::open(capture(slot.clone(), Arc::default()), None, 100)
                .await
                .unwrap();
        let sink = sink(&slot);
        sink.push(output(1, "a"));
        sink.push(output(2, "b"));
        assert_eq!(stream.next().await.unwrap(), None);
    }

    #[tokio::test]
    async fn failed_subscribe_releases() {
        let result = TerminalOutputStream::<TerminalEvent, String>::open(
            Box::new(|sink| {
                Box::pin(async move {
                    sink.register_cleanup(|| {});
                    Err("nope".to_string())
                })
            }),
            None,
            100,
        )
        .await;
        assert_eq!(result.err().as_deref(), Some("nope"));
    }
}
