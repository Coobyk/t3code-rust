//! Runs the composed HTTP application: startup guard, CORS, runtime state
//! and graceful shutdown around one listener.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::http::cors::{browser_cors_middleware, BrowserCorsPolicy};
use crate::http::startup_guard::{startup_guard_middleware, StartupGuard};
use crate::runtime_state::{
    clear_persisted_server_runtime_state, make_persisted_server_runtime_state,
    persist_server_runtime_state, RuntimeStateInput,
};
use crate::startup::ServerRuntimeStartup;

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("failed to bind {address}: {source}")]
    Bind {
        address: String,
        source: std::io::Error,
    },
    #[error("http server failed: {0}")]
    Serve(#[source] std::io::Error),
}

pub struct HostConfig {
    /// Bind host; unset binds every interface.
    pub host: Option<String>,
    /// Port to bind; 0 picks a free one.
    pub port: u16,
    /// Where to advertise this process to local clients, if anywhere.
    pub runtime_state_path: Option<PathBuf>,
    /// Runtime-state fields other than host and port, which the listener decides.
    pub runtime_state: RuntimeStateInput,
    pub cors: Option<BrowserCorsPolicy>,
}

/// A bound listener that already answers "starting" to every request.
pub struct ServerHost {
    listener: TcpListener,
    config: HostConfig,
    serving: watch::Sender<bool>,
}

impl ServerHost {
    pub async fn bind(config: HostConfig) -> Result<Self, HostError> {
        let host = config
            .host
            .clone()
            .filter(|host| !host.is_empty())
            .unwrap_or_else(|| "0.0.0.0".to_owned());
        let address = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{}", config.port)
        } else {
            format!("{host}:{}", config.port)
        };
        let listener = TcpListener::bind(&address)
            .await
            .map_err(|source| HostError::Bind { address, source })?;
        Ok(Self {
            listener,
            config,
            serving: watch::channel(false).0,
        })
    }

    pub fn local_port(&self) -> u16 {
        self.listener
            .local_addr()
            .map_or(self.config.port, |address| address.port())
    }

    /// The guard to layer over routes; it rejects until [`ServerHost::mark_serving`].
    pub fn startup_guard(&self, product_name: &str) -> StartupGuard {
        StartupGuard::new(self.serving.subscribe(), product_name)
    }

    /// A handle that opens the guard once every route can answer.
    pub fn serving_handle(&self) -> ServingHandle {
        ServingHandle(self.serving.clone())
    }

    /// Serves `app` until `shutdown` resolves, then drains connections,
    /// clears the runtime state and shuts the runtime down.
    ///
    /// Layer order, outermost first: startup guard, CORS, routes.
    pub async fn serve(
        self,
        app: Router,
        guard: StartupGuard,
        startup: Option<Arc<ServerRuntimeStartup>>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), HostError> {
        let port = self.local_port();
        let Self {
            listener, config, ..
        } = self;
        let mut app = app;
        if let Some(policy) = config.cors {
            app = app.layer(axum::middleware::from_fn_with_state(
                Arc::new(policy),
                browser_cors_middleware,
            ));
        }
        let app = app.layer(axum::middleware::from_fn_with_state(
            guard,
            startup_guard_middleware,
        ));

        if let Some(path) = &config.runtime_state_path {
            let state = make_persisted_server_runtime_state(
                RuntimeStateInput {
                    host: config.host.clone(),
                    port,
                    ..config.runtime_state.clone()
                },
                chrono::Utc::now(),
            );
            // Local discovery is a convenience; the server still runs without it.
            if let Err(error) = persist_server_runtime_state(path, &state).await {
                error.warn();
            }
        }
        if let Some(startup) = &startup {
            startup.mark_http_listening();
        }

        let result = axum::serve(listener, app)
            .with_graceful_shutdown(shutdown)
            .await
            .map_err(HostError::Serve);

        if let Some(path) = &config.runtime_state_path {
            clear_persisted_server_runtime_state(path).await;
        }
        if let Some(startup) = &startup {
            startup.shutdown().await;
        }
        result
    }
}

#[derive(Clone)]
pub struct ServingHandle(watch::Sender<bool>);

impl ServingHandle {
    pub fn mark_serving(&self) {
        self.0.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime_state::read_persisted_server_runtime_state;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn http_get(port: u16, extra: &str) -> String {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        stream
            .write_all(
                format!(
                    "GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra}Connection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn guards_startup_advertises_itself_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("runtime").join("server.json");
        let host = ServerHost::bind(HostConfig {
            host: Some("127.0.0.1".into()),
            port: 0,
            runtime_state_path: Some(state_path.clone()),
            runtime_state: RuntimeStateInput {
                server_version: "1.2.3".into(),
                ..Default::default()
            },
            cors: Some(BrowserCorsPolicy::wildcard()),
        })
        .await
        .unwrap();
        let port = host.local_port();
        let guard = host.startup_guard("T3RS");
        let serving = host.serving_handle();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let app = Router::new().route("/", get(|| async { "hello" }));
        let server = tokio::spawn(host.serve(app, guard, None, async move {
            let _ = stopped.await;
        }));

        let starting = http_get(port, "").await;
        assert!(starting.starts_with("HTTP/1.1 503"), "{starting}");
        assert!(starting.contains(r#"{"status":"starting","migration":null}"#));

        let state = loop {
            if let Some(state) = read_persisted_server_runtime_state(&state_path).await {
                break state;
            }
            tokio::task::yield_now().await;
        };
        assert_eq!(state.port, i64::from(port));
        assert_eq!(state.origin, format!("http://127.0.0.1:{port}"));
        assert_eq!(state.server_version.as_deref(), Some("1.2.3"));

        serving.mark_serving();
        let ready = http_get(port, "Origin: https://app.example\r\n").await;
        assert!(ready.starts_with("HTTP/1.1 200"), "{ready}");
        assert!(ready
            .to_ascii_lowercase()
            .contains("access-control-allow-origin: *"));
        assert!(ready.ends_with("hello"));

        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
        assert!(!state_path.exists());
    }

    #[tokio::test]
    async fn bind_failure_names_the_address() {
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = taken.local_addr().unwrap().port();
        let error = ServerHost::bind(HostConfig {
            host: Some("127.0.0.1".into()),
            port,
            runtime_state_path: None,
            runtime_state: RuntimeStateInput::default(),
            cors: None,
        })
        .await
        .err()
        .expect("port is taken");
        assert!(error.to_string().contains(&format!("127.0.0.1:{port}")));
    }
}
