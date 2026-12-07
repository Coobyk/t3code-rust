//! The `GET /ws` route: protocol gate, authentication before upgrade, and the
//! socket loop that connects one client to an [`RpcConnection`].

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use serde_json::json;
use t3rs_contracts::{
    AuthEnvironmentScope, DpopFailureReason, EnvironmentAuthInvalidError,
    EnvironmentAuthInvalidReason, EnvironmentInternalError, EnvironmentInternalErrorReason,
    ORCHESTRATION_PROTOCOL_QUERY_PARAM, ORCHESTRATION_PROTOCOL_VERSION,
};
use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::http::request_url::{has_query_param, query_param, request_url};
use crate::rpc::frame_parts::{
    parse_socket_ack_window, split_socket_frame, SOCKET_ACK_WINDOW_QUERY_PARAM,
    SOCKET_FRAME_PARTS_QUERY_PARAM, SOCKET_FRAME_PART_BYTES,
};
use crate::rpc::message::FromServer;
use crate::rpc::server::{OnAuthorized, RpcConnection, RpcConnectionOptions, RpcRouter};
use crate::rpc::RpcAuthorizer;

/// Reverse proxies close a socket after 60 seconds without upstream bytes,
/// and a suspended client stops pinging.
pub const SOCKET_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);

/// RPC clients count any decoded frame as liveness and ignore unsolicited pongs.
pub const SOCKET_HEARTBEAT_FRAME: &str = r#"{"_tag":"Pong"}"#;

/// Frames buffered between the RPC engine and the socket writer.
const OUTGOING_BUFFER: usize = 64;

/// The authenticated session behind one socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsSession {
    pub session_id: String,
    pub subject: String,
    pub scopes: Vec<AuthEnvironmentScope>,
    pub proof_key_thumbprint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsAuthError {
    /// The client's credentials were missing or rejected: 401.
    Credential {
        reason: EnvironmentAuthInvalidReason,
        dpop_failure_reason: Option<DpopFailureReason>,
    },
    /// The server could not verify credentials: 500.
    Internal(String),
}

/// What the route needs from the auth and session stores.
#[async_trait]
pub trait WsSessions: Send + Sync + 'static {
    async fn authenticate_upgrade(
        &self,
        headers: &HeaderMap,
        uri: &Uri,
    ) -> Result<WsSession, WsAuthError>;
    async fn mark_connected(&self, session_id: &str);
    async fn mark_disconnected(&self, session_id: &str);
    /// Resolves once the session is revoked or expires; the socket is then closed.
    async fn await_invalidation(&self, session: &WsSession);
}

type MakeContext<C> = dyn Fn(&WsSession, &Uri, &HeaderMap) -> C + Send + Sync;
type MakeOnAuthorized = dyn Fn(&WsSession, &HeaderMap) -> Option<OnAuthorized> + Send + Sync;

pub struct WsRoute<C> {
    router: Arc<RpcRouter<C>>,
    sessions: Arc<dyn WsSessions>,
    make_context: Arc<MakeContext<C>>,
    make_on_authorized: Arc<MakeOnAuthorized>,
    listener_is_tls: bool,
    heartbeat: Duration,
}

impl<C> Clone for WsRoute<C> {
    fn clone(&self) -> Self {
        Self {
            router: Arc::clone(&self.router),
            sessions: Arc::clone(&self.sessions),
            make_context: Arc::clone(&self.make_context),
            make_on_authorized: Arc::clone(&self.make_on_authorized),
            listener_is_tls: self.listener_is_tls,
            heartbeat: self.heartbeat,
        }
    }
}

impl<C: Send + Sync + 'static> WsRoute<C> {
    pub fn new(
        router: Arc<RpcRouter<C>>,
        sessions: Arc<dyn WsSessions>,
        make_context: impl Fn(&WsSession, &Uri, &HeaderMap) -> C + Send + Sync + 'static,
    ) -> Self {
        Self {
            router,
            sessions,
            make_context: Arc::new(make_context),
            make_on_authorized: Arc::new(|_, _| None),
            listener_is_tls: false,
            heartbeat: SOCKET_HEARTBEAT_INTERVAL,
        }
    }

    /// Per-connection callback run after each authorized call succeeds.
    pub fn on_authorized(
        mut self,
        make: impl Fn(&WsSession, &HeaderMap) -> Option<OnAuthorized> + Send + Sync + 'static,
    ) -> Self {
        self.make_on_authorized = Arc::new(make);
        self
    }

    pub fn listener_is_tls(mut self, tls: bool) -> Self {
        self.listener_is_tls = tls;
        self
    }

    pub fn heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat = interval;
        self
    }

    pub fn into_router(self) -> Router {
        Router::new()
            .route("/ws", get(upgrade::<C>))
            .with_state(self)
    }
}

fn has_compatible_orchestration_protocol(uri: &Uri) -> bool {
    query_param(uri, ORCHESTRATION_PROTOCOL_QUERY_PARAM).as_deref()
        == Some(ORCHESTRATION_PROTOCOL_VERSION.to_string().as_str())
}

pub fn protocol_incompatible_response() -> Response {
    (
        StatusCode::UPGRADE_REQUIRED,
        Json(json!({
            "code": "orchestration_protocol_incompatible",
            "message": format!(
                "Update this client to one that supports orchestration protocol {ORCHESTRATION_PROTOCOL_VERSION}."
            ),
            "orchestrationProtocolVersion": ORCHESTRATION_PROTOCOL_VERSION,
        })),
    )
        .into_response()
}

fn trace_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let state = std::collections::hash_map::RandomState::new();
    let mut id = String::with_capacity(32);
    for seed in 0u8..2 {
        let mut hasher = state.build_hasher();
        hasher.write_u8(seed);
        id.push_str(&format!("{:016x}", hasher.finish()));
    }
    id
}

fn auth_error_response(error: WsAuthError) -> Response {
    let trace_id = trace_id();
    match error {
        WsAuthError::Credential {
            reason,
            dpop_failure_reason,
        } => (
            StatusCode::UNAUTHORIZED,
            Json(EnvironmentAuthInvalidError {
                tag: Default::default(),
                code: Default::default(),
                reason,
                dpop_failure_reason,
                trace_id,
            }),
        )
            .into_response(),
        WsAuthError::Internal(cause) => {
            tracing::error!(%trace_id, %cause, reason = "internal_error", "environment api operation failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(EnvironmentInternalError {
                    tag: Default::default(),
                    code: Default::default(),
                    reason: EnvironmentInternalErrorReason::Unknown("internal_error".to_owned()),
                    detail: None,
                    trace_id,
                }),
            )
                .into_response()
        }
    }
}

async fn upgrade<C: Send + Sync + 'static>(
    State(route): State<WsRoute<C>>,
    request: Request,
) -> Response {
    let (mut parts, _) = request.into_parts();
    let (uri, headers) = (parts.uri.clone(), parts.headers.clone());
    if request_url(&headers, &uri, route.listener_is_tls).is_none()
        || !has_compatible_orchestration_protocol(&uri)
    {
        return protocol_incompatible_response();
    }
    let session = match route.sessions.authenticate_upgrade(&headers, &uri).await {
        Ok(session) => session,
        Err(error) => return auth_error_response(error),
    };
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    let options = RpcConnectionOptions {
        authorizer: RpcAuthorizer::new(session.scopes.iter().cloned()),
        ack_window: parse_socket_ack_window(
            query_param(&uri, SOCKET_ACK_WINDOW_QUERY_PARAM).as_deref(),
        ),
        on_authorized: (route.make_on_authorized)(&session, &headers),
    };
    let context = Arc::new((route.make_context)(&session, &uri, &headers));
    let split_frames = has_query_param(&uri, SOCKET_FRAME_PARTS_QUERY_PARAM);
    upgrade.on_upgrade(move |socket| async move {
        route.sessions.mark_connected(&session.session_id).await;
        serve_socket(&route, &session, socket, context, options, split_frames).await;
        route.sessions.mark_disconnected(&session.session_id).await;
    })
}

async fn serve_socket<C: Send + Sync + 'static>(
    route: &WsRoute<C>,
    session: &WsSession,
    socket: WebSocket,
    context: Arc<C>,
    options: RpcConnectionOptions,
    split_frames: bool,
) {
    let (mut sink, mut stream) = socket.split();
    let (outgoing, mut pending) = mpsc::channel::<FromServer>(OUTGOING_BUFFER);
    let connection = RpcConnection::new(Arc::clone(&route.router), context, options, outgoing);
    let heartbeat = route.heartbeat;

    let mut writer = tokio::spawn(async move {
        let mut last_write = Instant::now();
        loop {
            tokio::select! {
                message = pending.recv() => {
                    let Some(message) = message else { break };
                    let frame = message.encode();
                    let parts = if split_frames {
                        split_socket_frame(&frame, SOCKET_FRAME_PART_BYTES)
                    } else {
                        vec![frame]
                    };
                    for part in parts {
                        last_write = Instant::now();
                        if sink.send(Message::Text(part.into())).await.is_err() {
                            return;
                        }
                    }
                    last_write = Instant::now();
                }
                () = tokio::time::sleep_until(last_write + heartbeat) => {
                    // Stamped first so a failed write still waits a full interval.
                    last_write = Instant::now();
                    let _ = sink.send(Message::Text(SOCKET_HEARTBEAT_FRAME.into())).await;
                }
            }
        }
        let _ = sink.close().await;
    });

    let invalidated = route.sessions.await_invalidation(session);
    tokio::pin!(invalidated);
    loop {
        tokio::select! {
            frame = stream.next() => match frame {
                Some(Ok(Message::Text(text))) => connection.handle_frame(text.as_str()).await,
                Some(Ok(Message::Binary(bytes))) => match std::str::from_utf8(&bytes) {
                    Ok(text) => connection.handle_frame(text).await,
                    Err(_) => break,
                },
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
            },
            () = &mut invalidated => break,
            () = connection.finished() => break,
            _ = &mut writer => break,
        }
    }
    connection.disconnect();
    drop(connection);
    if !writer.is_finished() {
        // Dropping the connection closes the channel; the writer drains and closes.
        if tokio::time::timeout(Duration::from_secs(5), &mut writer)
            .await
            .is_err()
        {
            writer.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::server::{RpcCall, RpcReply};
    use serde_json::Value;
    use std::sync::Mutex;
    use tokio::sync::Notify;
    use tokio_tungstenite::tungstenite::Message as ClientMessage;

    #[derive(Default)]
    struct FakeSessions {
        reject: Option<WsAuthError>,
        log: Mutex<Vec<String>>,
        invalidate: Notify,
        disconnected: Notify,
    }

    #[async_trait]
    impl WsSessions for FakeSessions {
        async fn authenticate_upgrade(
            &self,
            _headers: &HeaderMap,
            _uri: &Uri,
        ) -> Result<WsSession, WsAuthError> {
            self.log.lock().unwrap().push("auth".into());
            match &self.reject {
                Some(error) => Err(error.clone()),
                None => Ok(WsSession {
                    session_id: "s1".into(),
                    subject: "owner".into(),
                    scopes: AuthEnvironmentScope::KNOWN
                        .iter()
                        .map(|scope| serde_json::from_value(json!(scope)).unwrap())
                        .collect(),
                    proof_key_thumbprint: None,
                }),
            }
        }
        async fn mark_connected(&self, id: &str) {
            self.log.lock().unwrap().push(format!("connected:{id}"));
        }
        async fn mark_disconnected(&self, id: &str) {
            self.log.lock().unwrap().push(format!("disconnected:{id}"));
            self.disconnected.notify_one();
        }
        async fn await_invalidation(&self, _session: &WsSession) {
            self.invalidate.notified().await;
        }
    }

    const METHOD: &str = "server.getConfig";

    async fn serve(sessions: Arc<FakeSessions>, heartbeat: Duration) -> String {
        let mut router = RpcRouter::<()>::new();
        router
            .register(METHOD, |_call: RpcCall<()>, _payload: Value| async move {
                RpcReply::value(json!({ "big": "é".repeat(40 * 1024) }))
            })
            .unwrap();
        let app = WsRoute::new(Arc::new(router), sessions, |_, _, _| ())
            .heartbeat_interval(heartbeat)
            .into_router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("127.0.0.1:{}", address.port())
    }

    async fn http_get(address: &str, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        stream
            .write_all(
                format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn incompatible_protocol_is_refused_before_authentication() {
        let sessions = Arc::new(FakeSessions::default());
        let address = serve(Arc::clone(&sessions), SOCKET_HEARTBEAT_INTERVAL).await;
        for path in ["/ws", "/ws?orchestrationProtocol=1"] {
            let response = http_get(&address, path).await;
            assert!(response.starts_with("HTTP/1.1 426"), "{response}");
            assert!(response.contains(r#""code":"orchestration_protocol_incompatible""#));
            assert!(response.contains(r#""orchestrationProtocolVersion":2"#));
        }
        assert!(sessions.log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejected_credentials_answer_401_without_upgrading() {
        let sessions = Arc::new(FakeSessions {
            reject: Some(WsAuthError::Credential {
                reason: EnvironmentAuthInvalidReason::MissingCredential,
                dpop_failure_reason: None,
            }),
            ..Default::default()
        });
        let address = serve(Arc::clone(&sessions), SOCKET_HEARTBEAT_INTERVAL).await;
        let response = http_get(&address, "/ws?orchestrationProtocol=2").await;
        assert!(response.starts_with("HTTP/1.1 401"), "{response}");
        assert!(response.contains(r#""_tag":"EnvironmentAuthInvalidError""#));
        assert!(response.contains(r#""reason":"missing_credential""#));
        assert_eq!(*sessions.log.lock().unwrap(), ["auth"]);
    }

    #[tokio::test]
    async fn serves_rpc_with_split_frames_and_tracks_the_session() {
        let sessions = Arc::new(FakeSessions::default());
        let address = serve(Arc::clone(&sessions), SOCKET_HEARTBEAT_INTERVAL).await;
        let (mut client, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/ws?orchestrationProtocol=2&frameParts=1"
        ))
        .await
        .unwrap();
        client
            .send(ClientMessage::Text(
                json!({"_tag":"Request","id":"1","tag":METHOD,"payload":{},"headers":[]})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let mut joiner = crate::rpc::frame_parts::FramePartJoiner::default();
        let mut parts = 0;
        let whole = loop {
            let ClientMessage::Text(frame) = client.next().await.unwrap().unwrap() else {
                panic!("expected text")
            };
            assert!(frame.len() <= SOCKET_FRAME_PART_BYTES + 4);
            parts += 1;
            let joined = joiner.join(frame.as_str());
            if joined != SOCKET_HEARTBEAT_FRAME {
                break joined;
            }
        };
        assert!(parts > 1);
        let reply: Value = serde_json::from_str(&whole).unwrap();
        assert_eq!(reply["_tag"], "Exit");
        assert_eq!(reply["exit"]["_tag"], "Success");

        client.close(None).await.unwrap();
        sessions.disconnected.notified().await;
        assert_eq!(
            *sessions.log.lock().unwrap(),
            ["auth", "connected:s1", "disconnected:s1"]
        );
    }

    #[tokio::test]
    async fn idle_sockets_get_heartbeats_and_invalidation_closes_them() {
        let sessions = Arc::new(FakeSessions::default());
        let address = serve(Arc::clone(&sessions), Duration::from_millis(20)).await;
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/ws?orchestrationProtocol=2"))
                .await
                .unwrap();
        for _ in 0..2 {
            let frame = client.next().await.unwrap().unwrap();
            assert_eq!(frame, ClientMessage::Text(SOCKET_HEARTBEAT_FRAME.into()));
        }
        sessions.invalidate.notify_one();
        loop {
            match client.next().await {
                Some(Ok(ClientMessage::Text(_))) => {}
                Some(Ok(ClientMessage::Close(_)) | Err(_)) | None => break,
                other => panic!("unexpected {other:?}"),
            }
        }
        sessions.disconnected.notified().await;
    }
}
