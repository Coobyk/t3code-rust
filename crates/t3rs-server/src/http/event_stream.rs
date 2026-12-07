//! Server-sent event responses.

use std::time::Duration;

use axum::{
    body::Body,
    http::{header, HeaderValue},
    response::Response,
};
use futures::{Stream, StreamExt};
use serde::Serialize;

/// Cloudflare closes idle streams after about 100 seconds.
pub const EVENT_STREAM_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
pub const EVENT_STREAM_HEARTBEAT_FRAME: &str = ": ping\n\n";

/// Encodes one event, or `None` when it cannot be serialized: the reader
/// misses one update instead of the whole stream.
pub fn encode_event<A: Serialize>(event: &A) -> Option<String> {
    match serde_json::to_string(event) {
        Ok(json) => Some(format!("data: {json}\n\n")),
        Err(error) => {
            tracing::warn!(%error, "Dropped a stream event that failed to encode.");
            None
        }
    }
}

/// The SSE byte chunks: events interleaved with heartbeats, ending when the
/// events end.
pub fn event_stream_frames<A, S>(events: S) -> impl Stream<Item = String> + Send
where
    A: Serialize + Send,
    S: Stream<Item = A> + Send,
{
    futures::stream::unfold(
        (Box::pin(events), None::<tokio::time::Interval>),
        |(mut events, timer)| async move {
            // Created on first poll so building a response needs no runtime.
            let mut timer = timer.unwrap_or_else(heartbeat_timer);
            loop {
                tokio::select! {
                    biased;
                    event = events.next() => match event {
                        None => return None,
                        Some(event) => {
                            if let Some(frame) = encode_event(&event) {
                                return Some((frame, (events, Some(timer))));
                            }
                        }
                    },
                    _ = timer.tick() => {
                        return Some((EVENT_STREAM_HEARTBEAT_FRAME.to_owned(), (events, Some(timer))));
                    }
                }
            }
        },
    )
}

fn heartbeat_timer() -> tokio::time::Interval {
    let mut timer = tokio::time::interval_at(
        tokio::time::Instant::now() + EVENT_STREAM_HEARTBEAT_INTERVAL,
        EVENT_STREAM_HEARTBEAT_INTERVAL,
    );
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timer
}

/// Server-sent events with a heartbeat, never cached or buffered on the way.
pub fn event_stream_response<A, S>(events: S) -> Response
where
    A: Serialize + Send + 'static,
    S: Stream<Item = A> + Send + 'static,
{
    let body = Body::from_stream(
        event_stream_frames(events).map(|frame| Ok::<_, std::convert::Infallible>(frame)),
    );
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    // no-transform keeps compression middleware from buffering the stream.
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn events_and_heartbeats_interleave() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let events = futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|value| (value, rx))
        });
        let mut frames = Box::pin(event_stream_frames(events));
        tx.send(serde_json::json!({"a": 1})).unwrap();
        assert_eq!(frames.next().await.unwrap(), "data: {\"a\":1}\n\n");
        // Nothing queued: the next frame is the heartbeat after 20 s.
        let started = tokio::time::Instant::now();
        assert_eq!(frames.next().await.unwrap(), ": ping\n\n");
        assert_eq!(started.elapsed(), EVENT_STREAM_HEARTBEAT_INTERVAL);
        drop(tx);
        assert!(frames.next().await.is_none());
    }

    #[test]
    fn response_is_uncached_and_unbuffered() {
        let response = event_stream_response(futures::stream::empty::<u8>());
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "no-store, no-transform"
        );
        assert_eq!(response.headers()["x-accel-buffering"], "no");
    }
}
