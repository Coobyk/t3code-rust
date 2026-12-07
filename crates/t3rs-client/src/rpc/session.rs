//! One RPC session over one websocket.
//!
//! A supervisor attempt owns one session, and the session never reopens its
//! socket. It is ready only after the first server configuration snapshot.

use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use t3rs_contracts::generated::rpc::methods::{ServerProbe, SubscribeServerConfig};
use t3rs_contracts::{
    RpcDefinition, ServerConfig, ServerConfigStreamEvent, ServerConfigStreamSnapshotEvent,
    SubscribeServerConfigRpcPayload,
};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;
use url::Url;

use super::transport::{FrameSink, FrameStream, SocketConnector};
use super::wire::{decode_frame, encode, FromClient, FromServer, RawExit, CLIENT_PING_FRAME};
use crate::connection::driver::{SessionFactory, SupervisedSession};
use crate::connection::model::{
    environment_mismatch_error, ConnectionAttemptError, ConnectionBlockedReason, ConnectionHop,
    ConnectionTransientReason, ConnectionVia, PreparedConnection,
};
use crate::frame_parts::{
    is_byte_windowed_stream, resolve_ack_window, FramePartJoiner, DEFAULT_SOCKET_ACK_WINDOW,
    SOCKET_ACK_WINDOW_QUERY_PARAM, SOCKET_FRAME_PARTS_QUERY_PARAM,
};

pub const SOCKET_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(5);
pub const PING_TIMEOUT: Duration = Duration::from_secs(15);
// A subscriber this far behind gets a fresh snapshot instead of the missed events.
const CONFIG_EVENT_BUFFER: usize = 64;

/// Why a request or stream ended without its success value.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RpcError<E> {
    /// The server answered with the method's typed error.
    #[error("the server rejected the request")]
    Failure(E),
    #[error("the server failed unexpectedly")]
    Defect(Value),
    #[error("the request was interrupted")]
    Interrupted,
    /// The socket closed before the answer arrived. Mutations are never replayed.
    #[error("{0}")]
    Disconnected(ConnectionAttemptError),
    #[error("the server's answer could not be decoded: {0}")]
    Decode(String),
}

impl<E> RpcError<E> {
    /// Whether the transport, not the request, failed.
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Disconnected(_))
    }
}

#[derive(Clone)]
pub struct RpcSessionOptions {
    /// `None` disables client pings.
    pub ping_interval: Option<Duration>,
    pub ping_timeout: Duration,
    pub open_timeout: Duration,
    /// What the session asks of the server configuration stream.
    pub server_config_input: SubscribeServerConfigRpcPayload,
}

impl Default for RpcSessionOptions {
    fn default() -> Self {
        Self {
            ping_interval: Some(DEFAULT_PING_INTERVAL),
            ping_timeout: PING_TIMEOUT,
            open_timeout: SOCKET_OPEN_TIMEOUT,
            server_config_input: empty_config_input(),
        }
    }
}

fn empty_config_input() -> SubscribeServerConfigRpcPayload {
    serde_json::from_value(Value::Object(Default::default()))
        .expect("every server config subscription option is optional")
}

enum Reply {
    Unary(oneshot::Sender<Result<RawExit, ConnectionAttemptError>>),
    Stream(mpsc::UnboundedSender<StreamMessage>),
}

enum StreamMessage {
    Chunk(Vec<Value>),
    Exit(Result<RawExit, ConnectionAttemptError>),
}

enum Command {
    Request {
        id: String,
        tag: &'static str,
        payload: Value,
        reply: Reply,
    },
    Ack(String),
    Interrupt(String),
    SetAckWindow(u32),
    Close,
}

#[derive(Clone)]
enum ConfigState {
    Pending,
    Ready(Arc<ServerConfig>),
    Failed(ConnectionAttemptError),
}

struct Inner {
    label: String,
    via: ConnectionVia,
    commands: mpsc::UnboundedSender<Command>,
    next_request_id: AtomicU64,
    inbound_frames: AtomicU64,
    awaiting_reply: AtomicBool,
    ping_timed_out: AtomicBool,
    // Set once, when the socket is gone.
    disconnected: watch::Sender<Option<ConnectionAttemptError>>,
    config: watch::Sender<ConfigState>,
    config_events: broadcast::Sender<Arc<ServerConfigStreamEvent>>,
    closed: watch::Sender<Option<ConnectionAttemptError>>,
    server_time: Mutex<Option<String>>,
}

/// Over T3 Connect the relay already reached the host, so a socket that drops
/// failed between this device and the tunnel.
fn socket_failure_hop(via: ConnectionVia) -> ConnectionHop {
    match via {
        ConnectionVia::Relay => ConnectionHop::Tunnel,
        ConnectionVia::Direct => ConnectionHop::Server,
    }
}

impl Inner {
    fn located(&self, error: ConnectionAttemptError) -> ConnectionAttemptError {
        error.at(socket_failure_hop(self.via), Some(self.via))
    }

    fn socket_failure(&self) -> ConnectionAttemptError {
        let detail = if self.ping_timed_out.load(Ordering::SeqCst) {
            format!(
                "{} stopped responding for {}s.",
                self.label,
                PING_TIMEOUT.as_secs()
            )
        } else {
            format!("{} disconnected.", self.label)
        };
        self.located(ConnectionAttemptError::transient(
            ConnectionTransientReason::Transport,
            detail,
        ))
    }

    fn disconnect_error(&self) -> ConnectionAttemptError {
        self.disconnected
            .borrow()
            .clone()
            .unwrap_or_else(|| self.socket_failure())
    }

    fn send(&self, command: Command) -> Result<(), ConnectionAttemptError> {
        self.commands
            .send(command)
            .map_err(|_| self.disconnect_error())
    }

    fn next_id(&self) -> String {
        self.next_request_id
            .fetch_add(1, Ordering::SeqCst)
            .to_string()
    }

    /// Maps a failed session-level request to what the supervisor acts on.
    fn map_rpc_error(&self, error: RpcError<Value>) -> ConnectionAttemptError {
        let message = |value: &Value| {
            value
                .get("message")
                .or_else(|| value.get("detail"))
                .and_then(Value::as_str)
                .unwrap_or("The server rejected the request.")
                .to_string()
        };
        match error {
            RpcError::Disconnected(error) => error,
            RpcError::Failure(value) => {
                if value.get("_tag").and_then(Value::as_str)
                    == Some("EnvironmentAuthorizationError")
                {
                    ConnectionAttemptError::blocked(
                        ConnectionBlockedReason::Permission,
                        message(&value),
                    )
                    .at(ConnectionHop::Server, Some(self.via))
                } else {
                    ConnectionAttemptError::transient(
                        ConnectionTransientReason::RemoteUnavailable,
                        message(&value),
                    )
                    .at(ConnectionHop::Server, Some(self.via))
                }
            }
            RpcError::Defect(_) | RpcError::Interrupted | RpcError::Decode(_) => {
                self.located(ConnectionAttemptError::transient(
                    ConnectionTransientReason::Transport,
                    error.to_string(),
                ))
            }
        }
    }

    async fn request_raw(
        &self,
        tag: &'static str,
        payload: Value,
    ) -> Result<Value, RpcError<Value>> {
        let (reply, answer) = oneshot::channel();
        let id = self.next_id();
        self.send(Command::Request {
            id: id.clone(),
            tag,
            payload,
            reply: Reply::Unary(reply),
        })
        .map_err(RpcError::Disconnected)?;
        // Dropping this future before the answer tells the server to stop.
        let mut guard = InterruptOnDrop {
            commands: Some(self.commands.clone()),
            id,
        };
        let exit = answer.await;
        guard.commands = None;
        match exit {
            Err(_) => Err(RpcError::Disconnected(self.disconnect_error())),
            Ok(Err(error)) => Err(RpcError::Disconnected(error)),
            Ok(Ok(RawExit::Success(value))) => Ok(value),
            Ok(Ok(RawExit::Fail(error))) => Err(RpcError::Failure(error)),
            Ok(Ok(RawExit::Die(defect))) => Err(RpcError::Defect(defect)),
            Ok(Ok(RawExit::Interrupted)) => Err(RpcError::Interrupted),
        }
    }

    fn stream_raw(&self, tag: &'static str, payload: Value) -> RawStream {
        let (reply, messages) = mpsc::unbounded_channel();
        let id = self.next_id();
        let failed = self
            .send(Command::Request {
                id: id.clone(),
                tag,
                payload,
                reply: Reply::Stream(reply),
            })
            .err();
        RawStream {
            id,
            commands: self.commands.clone(),
            messages,
            buffered: std::collections::VecDeque::new(),
            finished: false,
            failed,
        }
    }
}

struct InterruptOnDrop {
    commands: Option<mpsc::UnboundedSender<Command>>,
    id: String,
}

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        if let Some(commands) = self.commands.take() {
            let _ = commands.send(Command::Interrupt(std::mem::take(&mut self.id)));
        }
    }
}

struct RawStream {
    id: String,
    commands: mpsc::UnboundedSender<Command>,
    messages: mpsc::UnboundedReceiver<StreamMessage>,
    buffered: std::collections::VecDeque<Value>,
    finished: bool,
    failed: Option<ConnectionAttemptError>,
}

impl RawStream {
    async fn next(&mut self) -> Option<Result<Value, RpcError<Value>>> {
        if let Some(error) = self.failed.take() {
            self.finished = true;
            return Some(Err(RpcError::Disconnected(error)));
        }
        loop {
            if let Some(value) = self.buffered.pop_front() {
                return Some(Ok(value));
            }
            if self.finished {
                return None;
            }
            match self.messages.recv().await {
                Some(StreamMessage::Chunk(values)) => {
                    // The consumer took the previous chunk, so the server may send another.
                    let _ = self.commands.send(Command::Ack(self.id.clone()));
                    self.buffered.extend(values);
                }
                Some(StreamMessage::Exit(exit)) => {
                    self.finished = true;
                    return match exit {
                        Ok(RawExit::Success(_)) => None,
                        Ok(RawExit::Fail(error)) => Some(Err(RpcError::Failure(error))),
                        Ok(RawExit::Die(defect)) => Some(Err(RpcError::Defect(defect))),
                        Ok(RawExit::Interrupted) => Some(Err(RpcError::Interrupted)),
                        Err(error) => Some(Err(RpcError::Disconnected(error))),
                    };
                }
                None => {
                    self.finished = true;
                    return Some(Err(RpcError::Interrupted));
                }
            }
        }
    }

    fn interrupt(&mut self) {
        if !self.finished {
            self.finished = true;
            let _ = self.commands.send(Command::Interrupt(self.id.clone()));
        }
    }
}

impl Drop for RawStream {
    fn drop(&mut self) {
        self.interrupt();
    }
}

fn typed_error<E: serde::de::DeserializeOwned>(error: RpcError<Value>) -> RpcError<E> {
    match error {
        RpcError::Failure(value) => match serde_json::from_value(value) {
            Ok(error) => RpcError::Failure(error),
            Err(error) => RpcError::Decode(error.to_string()),
        },
        RpcError::Defect(defect) => RpcError::Defect(defect),
        RpcError::Interrupted => RpcError::Interrupted,
        RpcError::Disconnected(error) => RpcError::Disconnected(error),
        RpcError::Decode(detail) => RpcError::Decode(detail),
    }
}

/// A server stream. Dropping it interrupts the request.
pub struct RpcStream<M: RpcDefinition> {
    raw: RawStream,
    method: PhantomData<fn() -> M>,
}

impl<M: RpcDefinition> RpcStream<M> {
    /// The next value; `None` once the server ended the stream.
    pub async fn next(&mut self) -> Option<Result<M::Success, RpcError<M::Error>>> {
        match self.raw.next().await? {
            Ok(value) => match serde_json::from_value(value) {
                Ok(value) => Some(Ok(value)),
                Err(error) => {
                    self.raw.interrupt();
                    Some(Err(RpcError::Decode(error.to_string())))
                }
            },
            Err(error) => Some(Err(typed_error(error))),
        }
    }
}

struct Actor {
    inner: Arc<Inner>,
    sink: FrameSink,
    frames: FrameStream,
    commands: mpsc::UnboundedReceiver<Command>,
    pending: HashMap<String, Reply>,
    byte_windowed: HashSet<String>,
    acked_chunks: HashMap<String, u32>,
    ack_window: u32,
    joiner: FramePartJoiner,
    ping_interval: Option<Duration>,
    ping_timeout: Duration,
    last_inbound: Instant,
    first_ping: Option<Instant>,
    last_ping: Option<Instant>,
}

enum PingStep {
    Wait(Instant),
    Send,
    TimedOut,
}

impl Actor {
    // The timeout is armed only once a ping was actually sent, so a suspended
    // or throttled timer never times out a socket nobody probed.
    fn ping_step(&self, now: Instant) -> Option<PingStep> {
        let interval = self.ping_interval?;
        let Some(first) = self.first_ping else {
            let next = self.last_inbound + interval;
            return Some(if now < next {
                PingStep::Wait(next)
            } else {
                PingStep::Send
            });
        };
        let timeout_at =
            (self.last_inbound + self.ping_timeout).max(first + interval.min(self.ping_timeout));
        if now >= timeout_at {
            return Some(PingStep::TimedOut);
        }
        let next = self.last_ping.unwrap_or(first) + interval;
        Some(if now >= next {
            PingStep::Send
        } else {
            PingStep::Wait(timeout_at.min(next))
        })
    }

    async fn write(&mut self, message: &FromClient) -> bool {
        self.sink.send(encode(message)).await.is_ok()
    }

    async fn handle_command(&mut self, command: Command) -> bool {
        match command {
            Command::Close => false,
            Command::SetAckWindow(window) => {
                self.ack_window = window;
                true
            }
            Command::Request {
                id,
                tag,
                payload,
                reply,
            } => {
                self.inner.awaiting_reply.store(true, Ordering::SeqCst);
                if is_byte_windowed_stream(tag) {
                    self.byte_windowed.insert(id.clone());
                }
                self.pending.insert(id.clone(), reply);
                self.write(&FromClient::Request {
                    id,
                    tag: tag.to_string(),
                    payload,
                    headers: Vec::new(),
                })
                .await
            }
            Command::Interrupt(id) => {
                self.byte_windowed.remove(&id);
                self.acked_chunks.remove(&id);
                // An answer that already arrived needs no interrupt.
                if self.pending.remove(&id).is_none() {
                    return true;
                }
                self.write(&FromClient::Interrupt { request_id: id }).await
            }
            Command::Ack(id) => {
                if !self.byte_windowed.contains(&id) {
                    if self.ack_window <= 1 {
                        if let Some(acked) = self.acked_chunks.get_mut(&id) {
                            *acked = 0;
                        }
                    } else {
                        // The stream already ended, so nobody waits for this ack.
                        let Some(acked) = self.acked_chunks.get_mut(&id) else {
                            return true;
                        };
                        *acked += 1;
                        if *acked < self.ack_window {
                            return true;
                        }
                        *acked = 0;
                    }
                }
                self.write(&FromClient::Ack { request_id: id }).await
            }
        }
    }

    async fn handle_frame(&mut self, frame: String) -> bool {
        self.inner.inbound_frames.fetch_add(1, Ordering::SeqCst);
        self.inner.awaiting_reply.store(false, Ordering::SeqCst);
        self.last_inbound = Instant::now();
        self.first_ping = None;
        self.last_ping = None;
        let Some(whole) = self.joiner.push(&frame) else {
            return true;
        };
        let messages = match decode_frame(&whole) {
            Ok(messages) => messages,
            Err(error) => {
                tracing::warn!(%error, "Unreadable RPC frame; closing the session.");
                return false;
            }
        };
        for message in messages {
            match message {
                FromServer::Pong => {}
                FromServer::Chunk { request_id, values } => {
                    if !self.byte_windowed.contains(&request_id) {
                        self.acked_chunks.entry(request_id.clone()).or_insert(0);
                    }
                    let delivered = match self.pending.get(&request_id) {
                        Some(Reply::Stream(messages)) => {
                            messages.send(StreamMessage::Chunk(values)).is_ok()
                        }
                        _ => true,
                    };
                    if !delivered {
                        self.pending.remove(&request_id);
                        self.byte_windowed.remove(&request_id);
                        self.acked_chunks.remove(&request_id);
                        if !self.write(&FromClient::Interrupt { request_id }).await {
                            return false;
                        }
                    }
                }
                FromServer::Exit { request_id, exit } => {
                    self.byte_windowed.remove(&request_id);
                    self.acked_chunks.remove(&request_id);
                    match self.pending.remove(&request_id) {
                        Some(Reply::Unary(reply)) => {
                            let _ = reply.send(Ok(exit.into()));
                        }
                        Some(Reply::Stream(messages)) => {
                            let _ = messages.send(StreamMessage::Exit(Ok(exit.into())));
                        }
                        None => {}
                    }
                }
                FromServer::Defect { defect }
                | FromServer::ClientProtocolError { error: defect } => {
                    self.byte_windowed.clear();
                    self.acked_chunks.clear();
                    for (_, reply) in self.pending.drain() {
                        match reply {
                            Reply::Unary(reply) => {
                                let _ = reply.send(Ok(RawExit::Die(defect.clone())));
                            }
                            Reply::Stream(messages) => {
                                let _ = messages
                                    .send(StreamMessage::Exit(Ok(RawExit::Die(defect.clone()))));
                            }
                        }
                    }
                }
            }
        }
        true
    }

    async fn run(mut self) {
        loop {
            let ping = self.ping_step(Instant::now());
            match ping {
                Some(PingStep::TimedOut) => {
                    self.inner.ping_timed_out.store(true, Ordering::SeqCst);
                    break;
                }
                Some(PingStep::Send) => {
                    let now = Instant::now();
                    self.first_ping.get_or_insert(now);
                    self.last_ping = Some(now);
                    // A failed write shows up as the socket closing.
                    let _ = self.sink.send(CLIENT_PING_FRAME.to_string()).await;
                    continue;
                }
                _ => {}
            }
            let wake = async {
                match ping {
                    Some(PingStep::Wait(at)) => tokio::time::sleep_until(at).await,
                    _ => std::future::pending().await,
                }
            };
            let open = tokio::select! {
                command = self.commands.recv() => match command {
                    Some(command) => self.handle_command(command).await,
                    None => false,
                },
                frame = self.frames.next() => match frame {
                    Some(Ok(frame)) => self.handle_frame(frame).await,
                    _ => false,
                },
                _ = wake => true,
            };
            if !open {
                break;
            }
        }
        let error = self.inner.socket_failure();
        self.inner.disconnected.send_replace(Some(error.clone()));
        self.commands.close();
        for (_, reply) in self.pending.drain() {
            match reply {
                Reply::Unary(reply) => {
                    let _ = reply.send(Err(error.clone()));
                }
                Reply::Stream(messages) => {
                    let _ = messages.send(StreamMessage::Exit(Err(error.clone())));
                }
            }
        }
        let _ = self.sink.close().await;
    }
}

fn snapshot_event(config: &ServerConfig) -> Arc<ServerConfigStreamEvent> {
    Arc::new(ServerConfigStreamEvent::Snapshot(
        ServerConfigStreamSnapshotEvent {
            version: 1,
            r#type: Default::default(),
            config: config.clone(),
        },
    ))
}

/// Folds one event into the projected configuration. `None` when the event
/// does not change it.
fn apply_config_event(
    current: &ServerConfig,
    event: &ServerConfigStreamEvent,
) -> Option<ServerConfig> {
    let mut next = current.clone();
    match event {
        ServerConfigStreamEvent::Snapshot(event) => next = event.config.clone(),
        ServerConfigStreamEvent::KeybindingsUpdated(event) => {
            next.keybindings = event.payload.keybindings.clone();
            next.issues = event.payload.issues.clone();
        }
        ServerConfigStreamEvent::ProviderStatuses(event) => {
            next.providers = event.payload.providers.clone();
        }
        ServerConfigStreamEvent::SettingsUpdated(event) => {
            next.settings = event.payload.settings.clone();
        }
        // The session never opts into these delta forms, and the others are
        // not part of `ServerConfig`; subscribers still receive them.
        _ => return None,
    }
    Some(next)
}

async fn run_config_stream(
    inner: Arc<Inner>,
    expected: t3rs_contracts::EnvironmentId,
    input: Value,
) {
    let mut stream = inner.stream_raw(SubscribeServerConfig::METHOD, input);
    let mut current: Option<Arc<ServerConfig>> = None;
    let failure = loop {
        let value = match stream.next().await {
            Some(Ok(value)) => value,
            Some(Err(error)) => break inner.map_rpc_error(error),
            None => break inner.socket_failure(),
        };
        let event: ServerConfigStreamEvent = match serde_json::from_value(value) {
            Ok(event) => event,
            Err(error) => {
                tracing::warn!(environment_id = %expected, %error, "Server configuration failed to decode.");
                // An unreadable first snapshot means the versions are
                // incompatible. A later unreadable update ends the session,
                // and the reconnect's snapshot decides.
                break if current.is_some() {
                    ConnectionAttemptError::transient(
                        ConnectionTransientReason::RemoteUnavailable,
                        format!(
                            "{} sent a configuration update this app could not read.",
                            inner.label
                        ),
                    )
                    .at(ConnectionHop::Server, Some(inner.via))
                } else {
                    ConnectionAttemptError::blocked(
                        ConnectionBlockedReason::Unsupported,
                        format!(
                            "{} sent configuration this app could not read. Update this app or the server so their versions match.",
                            inner.label
                        ),
                    )
                    .at(ConnectionHop::Server, Some(inner.via))
                };
            }
        };
        let Some(config) = current.as_ref() else {
            let ServerConfigStreamEvent::Snapshot(snapshot) = &event else {
                continue;
            };
            let actual = &snapshot.config.environment.environment_id;
            if *actual != expected {
                break environment_mismatch_error(&expected, actual)
                    .at(ConnectionHop::Server, Some(inner.via));
            }
            let window = snapshot.config.environment.capabilities.ws_ack_window;
            let _ = inner.send(Command::SetAckWindow(resolve_ack_window(
                window.map(|window| window as f64),
            )));
            *inner.server_time.lock().unwrap() = snapshot.config.server_time.clone();
            let config = Arc::new(snapshot.config.clone());
            current = Some(config.clone());
            inner.config.send_replace(ConfigState::Ready(config));
            continue;
        };
        if let Some(next) = apply_config_event(config, &event) {
            let next = Arc::new(next);
            current = Some(next.clone());
            inner.config.send_replace(ConfigState::Ready(next));
        }
        let _ = inner.config_events.send(Arc::new(event));
    };
    if current.is_none() {
        inner
            .config
            .send_replace(ConfigState::Failed(failure.clone()));
    }
    inner.closed.send_replace(Some(failure));
}

/// Replays the projected configuration, then follows its updates.
pub struct ServerConfigSubscription {
    config: watch::Receiver<ConfigState>,
    events: broadcast::Receiver<Arc<ServerConfigStreamEvent>>,
    replay: bool,
}

impl ServerConfigSubscription {
    /// The next event; `None` once the session closed. A subscriber that
    /// fell behind receives a fresh snapshot in place of what it missed.
    pub async fn next(&mut self) -> Option<Arc<ServerConfigStreamEvent>> {
        loop {
            if self.replay {
                let ready = self
                    .config
                    .wait_for(|state| !matches!(state, ConfigState::Pending))
                    .await
                    .ok()?
                    .clone();
                let ConfigState::Ready(config) = ready else {
                    return None;
                };
                self.replay = false;
                return Some(snapshot_event(&config));
            }
            match self.events.recv().await {
                Ok(event) => return Some(event),
                Err(broadcast::error::RecvError::Lagged(_)) => self.replay = true,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

/// A live session. Dropping it closes the socket.
pub struct RpcSession {
    inner: Arc<Inner>,
}

impl RpcSession {
    /// Opens the socket and starts synchronizing the server configuration.
    /// The session is usable for requests at once and ready after the first snapshot.
    pub async fn connect(
        prepared: &PreparedConnection,
        connector: &dyn SocketConnector,
        options: RpcSessionOptions,
    ) -> Result<Self, ConnectionAttemptError> {
        let via = prepared.via();
        let open_failure = || {
            ConnectionAttemptError::transient(
                ConnectionTransientReason::Transport,
                format!(
                    "{} could not establish a WebSocket connection.",
                    prepared.label
                ),
            )
            .at(socket_failure_hop(via), Some(via))
        };
        let mut url = Url::parse(&prepared.socket_url).map_err(|_| open_failure())?;
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(name, _)| {
                name != SOCKET_FRAME_PARTS_QUERY_PARAM && name != SOCKET_ACK_WINDOW_QUERY_PARAM
            })
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        url.query_pairs_mut()
            .clear()
            .extend_pairs(kept)
            .append_pair(SOCKET_FRAME_PARTS_QUERY_PARAM, "1")
            .append_pair(
                SOCKET_ACK_WINDOW_QUERY_PARAM,
                &DEFAULT_SOCKET_ACK_WINDOW.to_string(),
            );
        let (sink, frames) = match tokio::time::timeout(
            options.open_timeout,
            connector.open(url.as_str(), &prepared.socket_headers),
        )
        .await
        {
            Ok(Ok(socket)) => socket,
            Ok(Err(error)) => {
                tracing::debug!(%error, "WebSocket failed to open.");
                return Err(open_failure());
            }
            Err(_) => return Err(open_failure()),
        };
        let (commands_tx, commands_rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            label: prepared.label.clone(),
            via,
            commands: commands_tx,
            next_request_id: AtomicU64::new(1),
            inbound_frames: AtomicU64::new(0),
            awaiting_reply: AtomicBool::new(false),
            ping_timed_out: AtomicBool::new(false),
            disconnected: watch::channel(None).0,
            config: watch::channel(ConfigState::Pending).0,
            config_events: broadcast::channel(CONFIG_EVENT_BUFFER).0,
            closed: watch::channel(None).0,
            server_time: Mutex::new(None),
        });
        let ack_window = resolve_ack_window(
            prepared
                .descriptor
                .as_ref()
                .and_then(|descriptor| descriptor.capabilities.ws_ack_window)
                .map(|window| window as f64),
        );
        tokio::spawn(
            Actor {
                inner: inner.clone(),
                sink,
                frames,
                commands: commands_rx,
                pending: HashMap::new(),
                byte_windowed: HashSet::new(),
                acked_chunks: HashMap::new(),
                ack_window,
                joiner: FramePartJoiner::new(),
                ping_interval: options.ping_interval.filter(|interval| !interval.is_zero()),
                ping_timeout: options.ping_timeout,
                last_inbound: Instant::now(),
                first_ping: None,
                last_ping: None,
            }
            .run(),
        );
        let input = serde_json::to_value(&options.server_config_input)
            .unwrap_or_else(|_| Value::Object(Default::default()));
        tokio::spawn(run_config_stream(
            inner.clone(),
            prepared.environment_id.clone(),
            input,
        ));
        Ok(Self { inner })
    }

    /// Sends a unary request. Dropping the future interrupts it.
    pub async fn request<M: RpcDefinition>(
        &self,
        payload: &M::Payload,
    ) -> Result<M::Success, RpcError<M::Error>> {
        let payload =
            serde_json::to_value(payload).map_err(|error| RpcError::Decode(error.to_string()))?;
        let value = self
            .inner
            .request_raw(M::METHOD, payload)
            .await
            .map_err(typed_error)?;
        serde_json::from_value(value).map_err(|error| RpcError::Decode(error.to_string()))
    }

    /// Opens a server stream.
    pub fn stream<M: RpcDefinition>(
        &self,
        payload: &M::Payload,
    ) -> Result<RpcStream<M>, RpcError<M::Error>> {
        let payload =
            serde_json::to_value(payload).map_err(|error| RpcError::Decode(error.to_string()))?;
        Ok(RpcStream {
            raw: self.inner.stream_raw(M::METHOD, payload),
            method: PhantomData,
        })
    }

    /// The first configuration snapshot, once it arrived and named the expected environment.
    pub async fn initial_config(&self) -> Result<Arc<ServerConfig>, ConnectionAttemptError> {
        let mut config = self.inner.config.subscribe();
        let state = config
            .wait_for(|state| !matches!(state, ConfigState::Pending))
            .await
            .map(|state| state.clone());
        match state {
            Ok(ConfigState::Ready(config)) => Ok(config),
            Ok(ConfigState::Failed(error)) => Err(error),
            _ => Err(self.inner.disconnect_error()),
        }
    }

    /// The configuration as projected from every event so far.
    pub fn config(&self) -> Option<Arc<ServerConfig>> {
        match &*self.inner.config.borrow() {
            ConfigState::Ready(config) => Some(config.clone()),
            _ => None,
        }
    }

    /// The `serverTime` of the first snapshot, for clock-skew estimates.
    pub fn initial_server_time(&self) -> Option<String> {
        self.inner.server_time.lock().unwrap().clone()
    }

    pub fn subscribe_server_config(&self) -> ServerConfigSubscription {
        ServerConfigSubscription {
            // Subscribing before the replay means no update is missed between the two.
            events: self.inner.config_events.subscribe(),
            config: self.inner.config.subscribe(),
            replay: true,
        }
    }

    pub async fn probe_server(&self) -> Result<Option<String>, ConnectionAttemptError> {
        self.initial_config().await?;
        let value = self
            .inner
            .request_raw(ServerProbe::METHOD, Value::Object(Default::default()))
            .await
            .map_err(|error| self.inner.map_rpc_error(error))?;
        Ok(value
            .get("serverTime")
            .and_then(Value::as_str)
            .map(str::to_string))
    }
}

#[async_trait]
impl SupervisedSession for RpcSession {
    async fn ready(&self) -> Result<(), ConnectionAttemptError> {
        self.initial_config().await.map(|_| ())
    }

    async fn probe(&self) -> Result<(), ConnectionAttemptError> {
        self.probe_server().await.map(|_| ())
    }

    fn inbound_frames(&self) -> u64 {
        self.inner.inbound_frames.load(Ordering::SeqCst)
    }

    fn awaiting_reply(&self) -> bool {
        self.inner.awaiting_reply.load(Ordering::SeqCst)
    }

    // The config stream also fails on disconnect, and only it can report a decode failure.
    async fn closed(&self) -> ConnectionAttemptError {
        let mut closed = self.inner.closed.subscribe();
        let result = closed
            .wait_for(Option::is_some)
            .await
            .map(|error| error.clone());
        match result {
            Ok(Some(error)) => error,
            _ => self.inner.disconnect_error(),
        }
    }

    fn close(&self) {
        let _ = self.inner.commands.send(Command::Close);
    }
}

impl Drop for RpcSession {
    fn drop(&mut self) {
        let _ = self.inner.commands.send(Command::Close);
    }
}

/// Opens sessions over a [`SocketConnector`].
pub struct RpcSessionFactory<C> {
    connector: C,
    options: RpcSessionOptions,
}

impl<C: SocketConnector> RpcSessionFactory<C> {
    pub fn new(connector: C, options: RpcSessionOptions) -> Self {
        Self { connector, options }
    }
}

#[async_trait]
impl<C: SocketConnector> SessionFactory for RpcSessionFactory<C> {
    type Session = RpcSession;

    async fn connect(
        &self,
        prepared: &PreparedConnection,
    ) -> Result<Arc<RpcSession>, ConnectionAttemptError> {
        RpcSession::connect(prepared, &self.connector, self.options.clone())
            .await
            .map(Arc::new)
    }
}

#[cfg(test)]
pub(crate) mod tests;
