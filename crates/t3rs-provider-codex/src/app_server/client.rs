//! Method-level client over [`Protocol`]: typed requests, per-method handler
//! registration for server requests and notifications, and child ownership.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{oneshot, watch};

use super::errors::{
    AppServerError, ParseOperation, ProtocolParseError, RequestError, RequestOperation,
};
use super::protocol::{BoxFuture, Protocol, ProtocolOptions, TerminationHook};
use super::stdio::{spawn_app_server, termination_error, SpawnOptions, StderrTail};

/// How long a closed app-server gets to exit before it is killed.
pub const FORCE_KILL_AFTER: Duration = Duration::from_secs(2);

type ServerRequestHandler =
    Arc<dyn Fn(Value) -> BoxFuture<Result<Value, AppServerError>> + Send + Sync>;
type ServerNotificationHandler = Arc<dyn Fn(Value) -> BoxFuture<()> + Send + Sync>;

#[derive(Default)]
struct Handlers {
    requests: RwLock<HashMap<String, ServerRequestHandler>>,
    notifications: RwLock<HashMap<String, ServerNotificationHandler>>,
}

struct ChildProcess {
    exit: watch::Receiver<Option<AppServerError>>,
    kill: Option<oneshot::Sender<()>>,
    pid: Option<u32>,
}

#[derive(Clone, Default)]
pub struct ClientOptions {
    pub on_termination: Option<TerminationHook>,
    pub logger: Option<super::protocol::ProtocolLogger>,
    pub log_incoming: bool,
    pub log_outgoing: bool,
}

pub struct CodexAppServerClient {
    protocol: Protocol,
    handlers: Arc<Handlers>,
    child: Option<ChildProcess>,
}

fn protocol_options(handlers: &Arc<Handlers>, options: ClientOptions) -> ProtocolOptions {
    let request_handlers = Arc::clone(handlers);
    let notification_handlers = Arc::clone(handlers);
    ProtocolOptions {
        on_request: Some(Arc::new(move |request| {
            let handler = request_handlers
                .requests
                .read()
                .unwrap()
                .get(&request.method)
                .cloned();
            Box::pin(async move {
                match handler {
                    Some(handler) => handler(request.params.unwrap_or(Value::Null)).await,
                    None => Err(RequestError::method_not_found(&request.method).into()),
                }
            })
        })),
        on_notification: Some(Arc::new(move |notification| {
            let handler = notification_handlers
                .notifications
                .read()
                .unwrap()
                .get(&notification.method)
                .cloned();
            Box::pin(async move {
                if let Some(handler) = handler {
                    handler(notification.params.unwrap_or(Value::Null)).await;
                }
            })
        })),
        on_termination: options.on_termination,
        logger: options.logger,
        log_incoming: options.log_incoming,
        log_outgoing: options.log_outgoing,
        ..ProtocolOptions::default()
    }
}

impl CodexAppServerClient {
    /// Connects over arbitrary streams; used with in-memory pipes in tests.
    pub fn from_streams<R, W>(input: R, output: W, options: ClientOptions) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let handlers = Arc::new(Handlers::default());
        let protocol = Protocol::start(input, output, protocol_options(&handlers, options));
        Self {
            protocol,
            handlers,
            child: None,
        }
    }

    /// Spawns the app-server and speaks the protocol over its stdio.
    pub fn spawn(spawn: &SpawnOptions, options: ClientOptions) -> Result<Self, AppServerError> {
        let spawned = spawn_app_server(spawn)?;
        let pid = spawned.pid;
        let (exit_tx, exit_rx) = watch::channel(None);
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let mut child = spawned.child;
        let stderr: StderrTail = spawned.stderr;
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                _ = kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            stderr.await_drained().await;
            let _ = exit_tx.send(Some(termination_error(status, pid, &stderr.read())));
        });

        let handlers = Arc::new(Handlers::default());
        let mut protocol_options = protocol_options(&handlers, options);
        let probe_exit = exit_rx.clone();
        protocol_options.termination_error = Some(Arc::new(move || {
            let mut exit = probe_exit.clone();
            Box::pin(async move {
                let error = match exit.wait_for(Option::is_some).await {
                    Ok(error) => error.clone(),
                    Err(_) => None,
                };
                error.unwrap_or(AppServerError::InputStreamEnded)
            })
        }));
        let protocol = Protocol::start(spawned.stdout, spawned.stdin, protocol_options);
        Ok(Self {
            protocol,
            handlers,
            child: Some(ChildProcess {
                exit: exit_rx,
                kill: Some(kill_tx),
                pid,
            }),
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(|child| child.pid)
    }

    pub fn protocol(&self) -> &Protocol {
        &self.protocol
    }

    /// Sends a request with untyped params and result.
    pub async fn request_value(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, AppServerError> {
        self.protocol.request(method, params).await
    }

    /// Sends a request, encoding `params` and decoding the result.
    pub async fn request<P, R>(&self, method: &str, params: &P) -> Result<R, AppServerError>
    where
        P: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let params = serde_json::to_value(params).map_err(|cause| {
            RequestError::invalid_payload(
                method,
                RequestOperation::EncodePayload,
                &cause.to_string(),
            )
        })?;
        let result = self.protocol.request(method, Some(params)).await?;
        serde_json::from_value(result).map_err(|cause| {
            ProtocolParseError::from_serde(
                ParseOperation::DecodeResponsePayload,
                &cause,
                Some(method),
                None,
            )
            .into()
        })
    }

    pub fn notify<P: Serialize + ?Sized>(
        &self,
        method: &str,
        params: Option<&P>,
    ) -> Result<(), AppServerError> {
        let params = params
            .map(serde_json::to_value)
            .transpose()
            .map_err(|cause| {
                RequestError::invalid_payload(
                    method,
                    RequestOperation::EncodePayload,
                    &cause.to_string(),
                )
            })?;
        self.protocol.notify(method, params)
    }

    /// Registers the handler for a request Codex sends to this client. The
    /// payload is decoded as `P`; a payload that does not decode is answered
    /// with an invalid-params error.
    pub fn handle_server_request<P, R, F, Fut>(&self, method: &str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        R: Serialize + 'static,
        F: Fn(P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, AppServerError>> + Send + 'static,
    {
        let name = method.to_owned();
        let handler = Arc::new(handler);
        let wrapped: ServerRequestHandler = Arc::new(move |params| {
            let name = name.clone();
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let payload: P = serde_json::from_value(params).map_err(|cause| {
                    RequestError::invalid_payload(
                        &name,
                        RequestOperation::DecodePayload,
                        &cause.to_string(),
                    )
                })?;
                let result = handler(payload).await?;
                serde_json::to_value(result).map_err(|cause| {
                    RequestError::invalid_payload(
                        &name,
                        RequestOperation::EncodePayload,
                        &cause.to_string(),
                    )
                    .into()
                })
            })
        });
        self.handlers
            .requests
            .write()
            .unwrap()
            .insert(method.to_owned(), wrapped);
    }

    /// Registers the handler for a notification. Handlers run one at a time in
    /// arrival order; a payload that does not decode is logged and dropped.
    pub fn handle_server_notification<P, F, Fut>(&self, method: &str, handler: F)
    where
        P: DeserializeOwned + Send + 'static,
        F: Fn(P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let name = method.to_owned();
        let handler = Arc::new(handler);
        let wrapped: ServerNotificationHandler = Arc::new(move |params| {
            let name = name.clone();
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                match serde_json::from_value::<P>(params) {
                    Ok(payload) => handler(payload).await,
                    Err(cause) => tracing::warn!(
                        method = %name,
                        %cause,
                        "Dropping Codex notification with an undecodable payload"
                    ),
                }
            })
        });
        self.handlers
            .notifications
            .write()
            .unwrap()
            .insert(method.to_owned(), wrapped);
    }

    pub fn termination_failure(&self) -> Option<AppServerError> {
        self.protocol.termination_failure()
    }

    pub async fn terminated(&self) -> AppServerError {
        self.protocol.terminated().await
    }

    /// Closes stdin, then kills the process if it has not exited in time.
    pub async fn shutdown(&mut self) {
        self.protocol.close(AppServerError::InputStreamEnded);
        let Some(child) = &mut self.child else { return };
        let mut exit = child.exit.clone();
        let exited = tokio::time::timeout(FORCE_KILL_AFTER, exit.wait_for(Option::is_some))
            .await
            .is_ok();
        if !exited {
            if let Some(kill) = child.kill.take() {
                let _ = kill.send(());
            }
            let _ = exit.wait_for(Option::is_some).await;
        }
    }
}

impl Drop for CodexAppServerClient {
    fn drop(&mut self) {
        if let Some(kill) = self.child.as_mut().and_then(|child| child.kill.take()) {
            let _ = kill.send(());
        }
    }
}
