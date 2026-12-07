use serde_json::{json, Value};

pub(crate) fn config_json(environment_id: &str) -> Value {
    json!({
        "environment": {
            "environmentId": environment_id,
            "label": "Box",
            "platform": {"os": "linux", "arch": "x64"},
            "serverVersion": "1.0.0",
            "capabilities": {},
        },
        "auth": {"policy": "loopback-browser", "bootstrapMethods": [], "sessionMethods": [], "sessionCookieName": "t3"},
        "cwd": "/work",
        "keybindingsConfigPath": "/work/keybindings.json",
        "keybindings": [],
        "issues": [],
        "providers": [],
        "availableEditors": [],
        "observability": {"logsDirectoryPath": "/logs", "localTracingEnabled": false, "otlpTracesEnabled": false, "otlpMetricsEnabled": false},
        "settings": {},
    })
}

#[test]
fn config_fixture_decodes() {
    let config: t3rs_contracts::ServerConfig = serde_json::from_value(config_json("env")).unwrap();
    assert_eq!(config.environment.environment_id.as_str(), "env");
}

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use t3rs_contracts::generated::rpc::methods::ServerProbe;
use t3rs_contracts::EnvironmentId;
use tokio::sync::mpsc;

use super::*;
use crate::connection::model::ConnectionTarget;
use crate::rpc::transport::{FrameSink, FrameStream, SocketConnector};

/// The server's end of an in-memory socket.
pub(crate) struct ServerEnd {
    pub url: String,
    to_client: mpsc::UnboundedSender<Result<String, String>>,
    from_client: mpsc::UnboundedReceiver<String>,
}

impl ServerEnd {
    pub fn send(&self, message: Value) {
        self.to_client.send(Ok(message.to_string())).unwrap();
    }

    pub fn send_raw(&self, frame: &str) {
        self.to_client.send(Ok(frame.to_string())).unwrap();
    }

    pub async fn recv(&mut self) -> Value {
        let frame = self
            .from_client
            .recv()
            .await
            .expect("client closed the socket");
        serde_json::from_str(&frame).unwrap()
    }

    /// The next frame if the client already wrote one.
    pub async fn try_recv(&mut self) -> Option<Value> {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        self.from_client
            .try_recv()
            .ok()
            .map(|frame| serde_json::from_str(&frame).unwrap())
    }

    pub async fn client_closed(&mut self) -> bool {
        self.from_client.recv().await.is_none()
    }

    /// Answers the configuration subscription with a snapshot.
    pub async fn accept_config(&mut self, environment_id: &str, capabilities: Value) -> String {
        let request = self.recv().await;
        assert_eq!(request["tag"], "subscribeServerConfig");
        let id = request["id"].as_str().unwrap().to_string();
        let mut config = config_json(environment_id);
        config["environment"]["capabilities"] = capabilities;
        self.send(json!({
            "_tag": "Chunk",
            "requestId": id,
            "values": [{"version": 1, "type": "snapshot", "config": config}],
        }));
        let ack = self.recv().await;
        assert_eq!(ack, json!({"_tag": "Ack", "requestId": id}));
        id
    }
}

#[derive(Default)]
pub(crate) struct FakeConnector {
    ends: Mutex<Option<mpsc::UnboundedSender<ServerEnd>>>,
}

impl FakeConnector {
    pub fn new() -> (Self, mpsc::UnboundedReceiver<ServerEnd>) {
        let (ends, receiver) = mpsc::unbounded_channel();
        (
            Self {
                ends: Mutex::new(Some(ends)),
            },
            receiver,
        )
    }
}

#[async_trait]
impl SocketConnector for FakeConnector {
    async fn open(
        &self,
        url: &str,
        _headers: &BTreeMap<String, String>,
    ) -> Result<(FrameSink, FrameStream), String> {
        let ends = self.ends.lock().unwrap().clone().ok_or("refused")?;
        let (to_client, client_frames) = mpsc::unbounded_channel();
        let (to_server, from_client) = mpsc::unbounded_channel::<String>();
        ends.send(ServerEnd {
            url: url.to_string(),
            to_client,
            from_client,
        })
        .map_err(|_| "refused".to_string())?;
        let sink = futures::sink::unfold(to_server, |to_server, frame: String| async move {
            to_server.send(frame).map_err(|_| "closed".to_string())?;
            Ok::<_, String>(to_server)
        });
        let stream = futures::stream::unfold(client_frames, |mut frames| async move {
            frames.recv().await.map(|frame| (frame, frames))
        });
        Ok((Box::pin(sink), Box::pin(stream)))
    }
}

pub(crate) fn prepared(environment_id: &str) -> PreparedConnection {
    let target = ConnectionTarget::Bearer {
        environment_id: EnvironmentId::new(environment_id),
        label: "Box".into(),
        connection_id: "c1".into(),
    };
    PreparedConnection {
        environment_id: EnvironmentId::new(environment_id),
        label: "Box".into(),
        http_base_url: "https://box.example.com/".into(),
        socket_url: "wss://box.example.com/ws?wsTicket=abc".into(),
        socket_headers: BTreeMap::new(),
        target,
        descriptor: None,
    }
}

pub(crate) async fn open(options: RpcSessionOptions) -> (RpcSession, ServerEnd) {
    let (connector, mut ends) = FakeConnector::new();
    let session = RpcSession::connect(&prepared("env"), &connector, options)
        .await
        .unwrap();
    let end = ends.recv().await.unwrap();
    (session, end)
}

fn no_pings() -> RpcSessionOptions {
    RpcSessionOptions {
        ping_interval: None,
        ..RpcSessionOptions::default()
    }
}

#[tokio::test(start_paused = true)]
async fn ready_only_after_the_first_snapshot() {
    let (session, mut server) = open(no_pings()).await;
    assert_eq!(
        server.url,
        "wss://box.example.com/ws?wsTicket=abc&frameParts=1&ackWindow=4"
    );
    assert!(session.config().is_none());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), session.ready())
            .await
            .is_err(),
        "an open socket alone is not ready"
    );
    assert!(session.awaiting_reply());
    server.accept_config("env", json!({})).await;
    session.ready().await.unwrap();
    assert_eq!(session.inbound_frames(), 1);
    assert!(!session.awaiting_reply());
    assert_eq!(session.config().unwrap().cwd, "/work");
}

#[tokio::test(start_paused = true)]
async fn refused_socket_is_a_transport_failure() {
    let connector = FakeConnector::default();
    let error = RpcSession::connect(&prepared("env"), &connector, no_pings())
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.transient_reason(),
        Some(ConnectionTransientReason::Transport)
    );
    assert_eq!(
        error.detail(),
        "Box could not establish a WebSocket connection."
    );
    assert_eq!(error.hop(), Some(ConnectionHop::Server));
}

#[tokio::test(start_paused = true)]
async fn a_different_environment_blocks_the_connection() {
    let (session, mut server) = open(no_pings()).await;
    server.accept_config("other", json!({})).await;
    let error = session.ready().await.unwrap_err();
    assert_eq!(
        error.blocked_reason(),
        Some(ConnectionBlockedReason::Configuration)
    );
    assert_eq!(session.closed().await, error);
}

#[tokio::test(start_paused = true)]
async fn unreadable_first_snapshot_is_unsupported_and_later_ones_are_transient() {
    let (session, mut server) = open(no_pings()).await;
    let request = server.recv().await;
    server.send(json!({
        "_tag": "Chunk",
        "requestId": request["id"],
        "values": [{"version": 1, "type": "snapshot", "config": {"cwd": 3}}],
    }));
    let error = session.ready().await.unwrap_err();
    assert_eq!(
        error.blocked_reason(),
        Some(ConnectionBlockedReason::Unsupported)
    );

    let (session, mut server) = open(no_pings()).await;
    let id = server.accept_config("env", json!({})).await;
    session.ready().await.unwrap();
    server.send(json!({
        "_tag": "Chunk",
        "requestId": id,
        "values": [{"version": 1, "type": "from-the-future"}],
    }));
    let error = session.closed().await;
    assert_eq!(
        error.transient_reason(),
        Some(ConnectionTransientReason::RemoteUnavailable)
    );
}

#[tokio::test(start_paused = true)]
async fn authorization_failure_on_the_config_stream_blocks() {
    let (session, mut server) = open(no_pings()).await;
    let request = server.recv().await;
    server.send(json!({
        "_tag": "Exit",
        "requestId": request["id"],
        "exit": {"_tag": "Failure", "cause": [{"_tag": "Fail", "error": {
            "_tag": "EnvironmentAuthorizationError", "message": "Not allowed.", "requiredScope": "environment:read"
        }}]},
    }));
    let error = session.ready().await.unwrap_err();
    assert_eq!(
        error.blocked_reason(),
        Some(ConnectionBlockedReason::Permission)
    );
    assert_eq!(error.detail(), "Not allowed.");
    assert!(error.is_host_credential_refusal());
}

#[tokio::test(start_paused = true)]
async fn unary_requests_resolve_fail_and_disconnect() {
    let (session, mut server) = open(no_pings()).await;
    server.accept_config("env", json!({})).await;

    let probe = tokio::spawn({
        let session = std::sync::Arc::new(session);
        let session2 = session.clone();
        async move { (session2.probe_server().await, session) }
    });
    let request = server.recv().await;
    assert_eq!(request["tag"], "server.probe");
    assert_eq!(request["payload"], json!({}));
    server.send(json!({
        "_tag": "Exit",
        "requestId": request["id"],
        "exit": {"_tag": "Success", "value": {"serverTime": "2026-01-01T00:00:00.000Z"}},
    }));
    let (result, session) = probe.await.unwrap();
    assert_eq!(result.unwrap().as_deref(), Some("2026-01-01T00:00:00.000Z"));

    let pending = tokio::spawn({
        let session = session.clone();
        async move { session.request::<ServerProbe>(&Default::default()).await }
    });
    let request = server.recv().await;
    server.send(json!({
        "_tag": "Exit",
        "requestId": request["id"],
        "exit": {"_tag": "Failure", "cause": [{"_tag": "Die", "defect": "boom"}]},
    }));
    assert_eq!(pending.await.unwrap(), Err(RpcError::Defect(json!("boom"))));

    let pending = tokio::spawn({
        let session = session.clone();
        async move { session.request::<ServerProbe>(&Default::default()).await }
    });
    server.recv().await;
    drop(server);
    let error = pending.await.unwrap().unwrap_err();
    assert!(error.is_transport());
    let closed = session.closed().await;
    assert_eq!(closed.detail(), "Box disconnected.");
    // A request after the socket closed fails at once and is never replayed.
    assert!(session
        .request::<ServerProbe>(&Default::default())
        .await
        .unwrap_err()
        .is_transport());
}

#[tokio::test(start_paused = true)]
async fn acks_are_coalesced_to_the_advertised_window() {
    let (session, mut server) = open(no_pings()).await;
    server.accept_config("env", json!({"wsAckWindow": 4})).await;
    session.ready().await.unwrap();

    let mut stream = session
        .inner
        .stream_raw("subscribeServerLifecycle", json!({}));
    let request = server.recv().await;
    let id = request["id"].clone();
    for value in 0..5 {
        server.send(json!({"_tag": "Chunk", "requestId": id, "values": [value]}));
        assert_eq!(stream.next().await.unwrap().unwrap(), json!(value));
        let ack = server.try_recv().await;
        if value == 3 {
            assert_eq!(ack, Some(json!({"_tag": "Ack", "requestId": id})));
        } else {
            assert_eq!(ack, None, "chunk {value}");
        }
    }
    server.send(json!({"_tag": "Exit", "requestId": id, "exit": {"_tag": "Success"}}));
    assert!(stream.next().await.is_none());
    drop(stream);
    assert_eq!(
        server.try_recv().await,
        None,
        "a finished stream sends no interrupt"
    );
}

#[tokio::test(start_paused = true)]
async fn byte_windowed_streams_ack_every_chunk() {
    let (session, mut server) = open(no_pings()).await;
    server.accept_config("env", json!({"wsAckWindow": 4})).await;
    session.ready().await.unwrap();

    let mut stream = session.inner.stream_raw("terminal.attach", json!({}));
    let id = server.recv().await["id"].clone();
    for value in 0..3 {
        server.send(json!({"_tag": "Chunk", "requestId": id, "values": [value]}));
        stream.next().await.unwrap().unwrap();
        assert_eq!(server.recv().await, json!({"_tag": "Ack", "requestId": id}));
    }
    drop(stream);
    assert_eq!(
        server.recv().await,
        json!({"_tag": "Interrupt", "requestId": id})
    );
}

#[tokio::test(start_paused = true)]
async fn frame_parts_are_joined_before_decoding() {
    let (session, mut server) = open(no_pings()).await;
    let request = server.recv().await;
    let mut config = config_json("env");
    config["cwd"] = json!("é".repeat(40_000));
    let frame = json!({
        "_tag": "Chunk",
        "requestId": request["id"],
        "values": [{"version": 1, "type": "snapshot", "config": config}],
    })
    .to_string();
    let parts =
        crate::frame_parts::split_socket_frame(&frame, crate::frame_parts::SOCKET_FRAME_PART_BYTES);
    assert!(parts.len() > 1);
    for part in &parts {
        server.send_raw(part);
    }
    session.ready().await.unwrap();
    assert_eq!(session.inbound_frames(), parts.len() as u64);
    assert_eq!(session.config().unwrap().cwd.chars().count(), 40_000);
}

#[tokio::test(start_paused = true)]
async fn pings_only_when_idle_and_times_out_after_a_sent_ping() {
    let (session, mut server) = open(RpcSessionOptions::default()).await;
    server.accept_config("env", json!({})).await;
    session.ready().await.unwrap();
    let last_inbound = tokio::time::Instant::now();

    // Traffic within the interval suppresses the ping.
    tokio::time::sleep(Duration::from_secs(4)).await;
    server.send(json!({"_tag": "Pong"}));
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(server.try_recv().await, None);

    assert_eq!(server.recv().await, json!({"_tag": "Ping"}));
    assert_eq!(last_inbound.elapsed(), Duration::from_secs(9));
    server.send(json!({"_tag": "Pong"}));
    let answered = tokio::time::Instant::now();

    // Unanswered pings repeat every interval until the timeout since the last frame.
    for _ in 0..2 {
        assert_eq!(server.recv().await, json!({"_tag": "Ping"}));
    }
    let error = session.closed().await;
    assert_eq!(answered.elapsed(), PING_TIMEOUT);
    assert_eq!(error.detail(), "Box stopped responding for 15s.");
    assert_eq!(
        error.transient_reason(),
        Some(ConnectionTransientReason::Transport)
    );
}

#[tokio::test(start_paused = true)]
async fn config_subscribers_get_a_replay_then_updates() {
    let (session, mut server) = open(no_pings()).await;
    let id = server.accept_config("env", json!({})).await;
    let mut subscription = session.subscribe_server_config();
    let Some(event) = subscription.next().await else {
        panic!("no replay")
    };
    assert!(matches!(&*event, ServerConfigStreamEvent::Snapshot(_)));

    let mut next = config_json("env");
    next["cwd"] = json!("/elsewhere");
    server.send(json!({
        "_tag": "Chunk",
        "requestId": id,
        "values": [
            {"version": 1, "type": "keybindingsUpdated", "payload": {"keybindings": [], "issues": []}},
            {"version": 1, "type": "snapshot", "config": next},
        ],
    }));
    let event = subscription.next().await.unwrap();
    assert!(matches!(
        &*event,
        ServerConfigStreamEvent::KeybindingsUpdated(_)
    ));
    let event = subscription.next().await.unwrap();
    assert!(matches!(&*event, ServerConfigStreamEvent::Snapshot(_)));
    assert_eq!(session.config().unwrap().cwd, "/elsewhere");

    // A late subscriber replays the projected state, not the first snapshot.
    let mut late = session.subscribe_server_config();
    let ServerConfigStreamEvent::Snapshot(snapshot) = &*late.next().await.unwrap() else {
        panic!("expected a snapshot")
    };
    assert_eq!(snapshot.config.cwd, "/elsewhere");
}

#[tokio::test(start_paused = true)]
async fn dropping_the_session_closes_the_socket() {
    let (session, mut server) = open(no_pings()).await;
    server.accept_config("env", json!({})).await;
    drop(session);
    assert!(server.client_closed().await);
}
