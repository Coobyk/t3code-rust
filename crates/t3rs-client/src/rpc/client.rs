//! Requests and durable subscriptions against whichever session is live.
//!
//! Subscriptions follow session replacement and resubscribe after transport
//! or decode failures. Unary requests are never replayed.

use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use t3rs_contracts::RpcDefinition;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use super::session::{RpcError, RpcSession};

pub const MAX_EXPECTED_FAILURE_RETRY_DELAY: Duration = Duration::from_secs(30);
pub const STREAM_FAILURE_RETRY_DELAY: Duration = Duration::from_secs(1);
// Values wait here until the consumer takes them, which paces the server's acks.
const SUBSCRIPTION_BUFFER: usize = 16;

pub fn subscription_retry_delay(base: Duration, retries: u32) -> Duration {
    let factor = 1u128 << retries.min(64);
    let millis = base.as_millis().saturating_mul(factor);
    Duration::from_millis(millis.min(MAX_EXPECTED_FAILURE_RETRY_DELAY.as_millis()) as u64)
}

pub type SessionWatch = watch::Receiver<Option<Arc<RpcSession>>>;

/// The sessions a supervisor publishes.
#[derive(Clone)]
pub struct SessionSource {
    pub session: SessionWatch,
    /// The socket that is still synchronizing, for subscriptions that
    /// pipeline their open ahead of readiness.
    pub opening: Option<SessionWatch>,
}

impl SessionSource {
    pub fn new(session: SessionWatch) -> Self {
        Self {
            session,
            opening: None,
        }
    }

    pub fn with_opening(mut self, opening: SessionWatch) -> Self {
        self.opening = Some(opening);
        self
    }

    pub fn current(&self) -> Option<Arc<RpcSession>> {
        let live = self.session.borrow().clone();
        live.or_else(|| {
            self.opening
                .as_ref()
                .and_then(|opening| opening.borrow().clone())
        })
    }
}

/// A request could not be sent because no session is live.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RequestError<E> {
    #[error("the environment is not connected")]
    Unavailable,
    #[error(transparent)]
    Rpc(RpcError<E>),
}

/// Sends a unary request on the live session. A request that fails with the
/// socket is not replayed: the caller decides whether a mutation is safe to repeat.
pub async fn request<M: RpcDefinition>(
    sessions: &SessionWatch,
    payload: &M::Payload,
) -> Result<M::Success, RequestError<M::Error>> {
    let session = sessions.borrow().clone().ok_or(RequestError::Unavailable)?;
    session
        .request::<M>(payload)
        .await
        .map_err(RequestError::Rpc)
}

#[derive(Debug, Clone)]
pub struct SubscriptionOptions {
    /// Retries typed failures after this base delay, doubling to 30 s.
    /// `None` reports them and waits for the next session.
    pub retry_expected_failure_after: Option<Duration>,
    /// A finite stream such as a search must settle rather than restart, so
    /// it waits for the next session after a transport failure.
    pub resubscribes_on_same_session: bool,
    /// Reports defects and waits for the next session instead of ending.
    pub report_defects: bool,
    /// Reports typed failures instead of ending the subscription.
    pub report_expected_failures: bool,
}

impl Default for SubscriptionOptions {
    fn default() -> Self {
        Self {
            retry_expected_failure_after: None,
            resubscribes_on_same_session: true,
            report_defects: false,
            report_expected_failures: false,
        }
    }
}

pub enum SubscriptionEvent<M: RpcDefinition> {
    /// A value, tagged with the session that produced it so a consumer can
    /// tell a new session's first value from the old session's last.
    Value {
        session: Arc<RpcSession>,
        value: M::Success,
    },
    ExpectedFailure(M::Error),
    Defect(Value),
}

/// A subscription that outlives sessions. Dropping it interrupts the stream.
pub struct DurableSubscription<M: RpcDefinition> {
    events: mpsc::Receiver<Result<SubscriptionEvent<M>, RpcError<M::Error>>>,
    task: JoinHandle<()>,
    method: PhantomData<fn() -> M>,
}

impl<M: RpcDefinition> DurableSubscription<M> {
    /// The next event. `Some(Err(_))` is final; `None` means the supervisor is gone.
    pub async fn next(&mut self) -> Option<Result<SubscriptionEvent<M>, RpcError<M::Error>>> {
        self.events.recv().await
    }
}

impl<M: RpcDefinition> Drop for DurableSubscription<M> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn is_authorization_failure<E: serde::Serialize>(error: &E) -> bool {
    serde_json::to_value(error)
        .ok()
        .and_then(|value| {
            value
                .get("_tag")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .as_deref()
        == Some("EnvironmentAuthorizationError")
}

enum AttemptEnd {
    /// Wait for the next session or an explicit resubscribe.
    Park,
    Retry(Duration),
    /// The consumer is gone or the failure is final.
    End,
}

fn same_session(left: &Option<Arc<RpcSession>>, right: &Option<Arc<RpcSession>>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        _ => false,
    }
}

/// Resolves with the session to use next, or `None` once the supervisor is gone.
async fn next_session(
    source: &mut SessionSource,
    resubscribe: &mut Option<mpsc::UnboundedReceiver<()>>,
    current: &Option<Arc<RpcSession>>,
) -> Option<Option<Arc<RpcSession>>> {
    loop {
        let opening_changed = async {
            match source.opening.as_mut() {
                Some(opening) => opening.changed().await,
                None => std::future::pending().await,
            }
        };
        let resubscribed = async {
            match resubscribe.as_mut() {
                Some(resubscribe) => resubscribe.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            changed = source.session.changed() => changed.ok()?,
            changed = opening_changed => changed.ok()?,
            signal = resubscribed => match signal {
                // An explicit resubscribe restarts the stream on the same session.
                Some(()) => return Some(source.current()),
                None => {
                    *resubscribe = None;
                    continue;
                }
            },
        }
        let next = source.current();
        if !same_session(&next, current) {
            return Some(next);
        }
    }
}

/// Subscribes to `M` on every session the supervisor publishes.
/// `make_input` runs once per attempt, so a resubscribe can resume from a
/// newer cursor. `resubscribe` restarts the stream on the current session.
pub fn subscribe<M, F>(
    mut source: SessionSource,
    make_input: F,
    options: SubscriptionOptions,
    mut resubscribe: Option<mpsc::UnboundedReceiver<()>>,
) -> DurableSubscription<M>
where
    M: RpcDefinition + 'static,
    M::Success: Send + 'static,
    M::Error: Send + 'static,
    M::Payload: Send,
    F: Fn(&RpcSession) -> M::Payload + Send + Sync + 'static,
{
    let (events, receiver) = mpsc::channel(SUBSCRIPTION_BUFFER);
    let task = tokio::spawn(async move {
        let mut current = source.current();
        loop {
            let Some(session) = current.clone() else {
                match next_session(&mut source, &mut resubscribe, &current).await {
                    Some(next) => current = next,
                    None => return,
                }
                continue;
            };
            let attempts = async {
                let mut expected_failure_retries = 0u32;
                // Not reset by a first value: a stream can emit before every chunk failure.
                let mut stream_failure_retries = 0u32;
                loop {
                    let end = run_attempt::<M>(
                        &session,
                        make_input(&session),
                        &events,
                        &options,
                        &mut expected_failure_retries,
                        &mut stream_failure_retries,
                    )
                    .await;
                    match end {
                        AttemptEnd::Retry(delay) => tokio::time::sleep(delay).await,
                        AttemptEnd::Park => std::future::pending::<()>().await,
                        AttemptEnd::End => return,
                    }
                }
            };
            tokio::select! {
                _ = attempts => return,
                next = next_session(&mut source, &mut resubscribe, &current) => match next {
                    Some(next) => current = next,
                    None => return,
                },
            }
        }
    });
    DurableSubscription {
        events: receiver,
        task,
        method: PhantomData,
    }
}

async fn run_attempt<M: RpcDefinition>(
    session: &Arc<RpcSession>,
    input: M::Payload,
    events: &mpsc::Sender<Result<SubscriptionEvent<M>, RpcError<M::Error>>>,
    options: &SubscriptionOptions,
    expected_failure_retries: &mut u32,
    stream_failure_retries: &mut u32,
) -> AttemptEnd {
    let stream_retry = |retries: &mut u32| {
        let delay = subscription_retry_delay(
            options
                .retry_expected_failure_after
                .unwrap_or(STREAM_FAILURE_RETRY_DELAY),
            *retries,
        );
        *retries += 1;
        AttemptEnd::Retry(delay)
    };
    let mut stream = match session.stream::<M>(&input) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = events.send(Err(error)).await;
            return AttemptEnd::End;
        }
    };
    let mut first = true;
    loop {
        let error = match stream.next().await {
            // A stream that completes is not restarted; the next session opens it again.
            None => return AttemptEnd::Park,
            Some(Ok(value)) => {
                if first {
                    first = false;
                    *expected_failure_retries = 0;
                }
                let event = SubscriptionEvent::Value {
                    session: session.clone(),
                    value,
                };
                if events.send(Ok(event)).await.is_err() {
                    return AttemptEnd::End;
                }
                continue;
            }
            Some(Err(error)) => error,
        };
        return match error {
            // A dead session is replaced by the supervisor, which interrupts
            // this retry. A session that stays healthy needs the retry.
            RpcError::Disconnected(_) if options.resubscribes_on_same_session => {
                stream_retry(stream_failure_retries)
            }
            RpcError::Disconnected(_) => AttemptEnd::Park,
            // One unreadable chunk ends only that request while the socket stays open.
            RpcError::Decode(detail) if !options.report_defects => {
                tracing::warn!(
                    method = M::METHOD,
                    detail,
                    "Durable subscription chunk failed to decode; resubscribing."
                );
                if options.resubscribes_on_same_session {
                    stream_retry(stream_failure_retries)
                } else {
                    AttemptEnd::Park
                }
            }
            RpcError::Failure(error) if options.report_expected_failures => {
                let authorization = is_authorization_failure(&error);
                if events
                    .send(Ok(SubscriptionEvent::ExpectedFailure(error)))
                    .await
                    .is_err()
                {
                    return AttemptEnd::End;
                }
                match options.retry_expected_failure_after {
                    // Retrying cannot grant a missing permission.
                    Some(base) if !authorization => {
                        let delay = subscription_retry_delay(base, *expected_failure_retries);
                        *expected_failure_retries += 1;
                        AttemptEnd::Retry(delay)
                    }
                    _ => AttemptEnd::Park,
                }
            }
            // Failing would end the whole subscription, so a mounted screen
            // would never sync again; a reported defect waits instead.
            RpcError::Defect(defect) if options.report_defects => {
                if events
                    .send(Ok(SubscriptionEvent::Defect(defect)))
                    .await
                    .is_err()
                {
                    return AttemptEnd::End;
                }
                AttemptEnd::Park
            }
            RpcError::Decode(detail) => {
                if events
                    .send(Ok(SubscriptionEvent::Defect(Value::String(detail))))
                    .await
                    .is_err()
                {
                    return AttemptEnd::End;
                }
                AttemptEnd::Park
            }
            // Closing a session (a failed opening route) interrupts its streams.
            RpcError::Interrupted => AttemptEnd::Park,
            error => {
                let _ = events.send(Err(error)).await;
                AttemptEnd::End
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::session::tests::{open, ServerEnd};
    use crate::rpc::session::RpcSessionOptions;
    use serde_json::json;
    use t3rs_contracts::generated::rpc::methods::{ServerProbe, SubscribeServerLifecycle};

    async fn session() -> (Arc<RpcSession>, ServerEnd) {
        let (session, mut server) = open(RpcSessionOptions {
            ping_interval: None,
            ..RpcSessionOptions::default()
        })
        .await;
        server.accept_config("env", json!({})).await;
        (Arc::new(session), server)
    }

    fn lifecycle(sequence: u64) -> Value {
        let environment = crate::rpc::session::tests::config_json("env")["environment"].clone();
        json!({
            "version": 1,
            "sequence": sequence,
            "type": "ready",
            "payload": {"at": "2026-01-01T00:00:00.000Z", "environment": environment},
        })
    }

    async fn expect_open(server: &mut ServerEnd) -> Value {
        loop {
            let frame = server.recv().await;
            if frame["_tag"] == "Request" {
                assert_eq!(frame["tag"], "subscribeServerLifecycle");
                return frame["id"].clone();
            }
        }
    }

    fn start(
        sessions: SessionWatch,
        options: SubscriptionOptions,
    ) -> DurableSubscription<SubscribeServerLifecycle> {
        subscribe::<SubscribeServerLifecycle, _>(
            SessionSource::new(sessions),
            |_| Default::default(),
            options,
            None,
        )
    }

    #[test]
    fn retry_delay_doubles_to_thirty_seconds() {
        let base = Duration::from_secs(1);
        assert_eq!(subscription_retry_delay(base, 0), Duration::from_secs(1));
        assert_eq!(subscription_retry_delay(base, 3), Duration::from_secs(8));
        assert_eq!(subscription_retry_delay(base, 5), Duration::from_secs(30));
        assert_eq!(subscription_retry_delay(base, 500), Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn requests_need_a_live_session_and_are_not_replayed() {
        let (publish, sessions) = watch::channel(None);
        assert_eq!(
            request::<ServerProbe>(&sessions, &Default::default()).await,
            Err(RequestError::Unavailable)
        );
        let (live, mut server) = session().await;
        publish.send_replace(Some(live));
        let pending =
            tokio::spawn(
                async move { request::<ServerProbe>(&sessions, &Default::default()).await },
            );
        server.recv().await;
        drop(server);
        assert!(matches!(
            pending.await.unwrap(),
            Err(RequestError::Rpc(RpcError::Disconnected(_)))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn follows_session_replacement() {
        let (publish, sessions) = watch::channel(None);
        let mut subscription = start(sessions, SubscriptionOptions::default());
        let (first, mut first_server) = session().await;
        publish.send_replace(Some(first.clone()));
        let id = expect_open(&mut first_server).await;
        first_server.send(json!({"_tag": "Chunk", "requestId": id, "values": [lifecycle(1)]}));
        let Some(Ok(SubscriptionEvent::Value { session: from, .. })) = subscription.next().await
        else {
            panic!("expected a value")
        };
        assert!(Arc::ptr_eq(&from, &first));

        let (second, mut second_server) = session().await;
        publish.send_replace(Some(second.clone()));
        let id = expect_open(&mut second_server).await;
        // The old session's stream is interrupted.
        loop {
            let frame = first_server.recv().await;
            if frame["_tag"] == "Interrupt" {
                break;
            }
        }
        second_server.send(json!({"_tag": "Chunk", "requestId": id, "values": [lifecycle(2)]}));
        let Some(Ok(SubscriptionEvent::Value { session: from, .. })) = subscription.next().await
        else {
            panic!("expected a value")
        };
        assert!(Arc::ptr_eq(&from, &second));
    }

    #[tokio::test(start_paused = true)]
    async fn resubscribes_after_an_unreadable_chunk_with_backoff() {
        let (live, mut server) = session().await;
        let (_publish, sessions) = watch::channel(Some(live));
        let _subscription = start(sessions, SubscriptionOptions::default());
        let mut waits = Vec::new();
        for _ in 0..3 {
            let started = tokio::time::Instant::now();
            let id = expect_open(&mut server).await;
            waits.push(started.elapsed());
            server.send(json!({"_tag": "Chunk", "requestId": id, "values": [{"nope": true}]}));
        }
        assert_eq!(
            waits,
            [
                Duration::ZERO,
                Duration::from_secs(1),
                Duration::from_secs(2)
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn authorization_failures_are_reported_and_not_retried() {
        let (live, mut server) = session().await;
        let (_publish, sessions) = watch::channel(Some(live));
        let mut subscription = start(
            sessions,
            SubscriptionOptions {
                report_expected_failures: true,
                retry_expected_failure_after: Some(Duration::from_secs(1)),
                ..SubscriptionOptions::default()
            },
        );
        let id = expect_open(&mut server).await;
        server.send(json!({
            "_tag": "Exit",
            "requestId": id,
            "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": {
                "_tag": "EnvironmentAuthorizationError", "message": "Not allowed.", "requiredScope": "environment:read"
            }}]},
        }));
        assert!(matches!(
            subscription.next().await,
            Some(Ok(SubscriptionEvent::ExpectedFailure(_)))
        ));
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(server.try_recv().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn unreported_failures_end_the_subscription() {
        let (live, mut server) = session().await;
        let (_publish, sessions) = watch::channel(Some(live));
        let mut subscription = start(sessions, SubscriptionOptions::default());
        let id = expect_open(&mut server).await;
        server.send(json!({
            "_tag": "Exit",
            "requestId": id,
            "exit": {"_tag": "Failure", "cause": [{"_tag": "Die", "defect": "boom"}]},
        }));
        assert!(matches!(
            subscription.next().await,
            Some(Err(RpcError::Defect(_)))
        ));
        assert!(subscription.next().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn explicit_resubscribe_restarts_on_the_same_session() {
        let (live, mut server) = session().await;
        let (_publish, sessions) = watch::channel(Some(live));
        let (resubscribe, signals) = mpsc::unbounded_channel();
        let _subscription = subscribe::<SubscribeServerLifecycle, _>(
            SessionSource::new(sessions),
            |_| Default::default(),
            SubscriptionOptions::default(),
            Some(signals),
        );
        let first = expect_open(&mut server).await;
        resubscribe.send(()).unwrap();
        let second = expect_open(&mut server).await;
        assert_ne!(first, second);
    }
}
