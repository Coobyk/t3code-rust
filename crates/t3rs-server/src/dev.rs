//! A development composition of the server shell.
//!
//! This is intentionally small: it makes the websocket transport runnable before the
//! full domain service composition lands. Local development sessions receive every
//! scope; authenticated pairing and domain RPCs are composed by the full server runtime.

use std::future;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::{HeaderMap, Uri};
use axum::response::Json;
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};
use t3rs_contracts::AuthEnvironmentScope as Scope;

use crate::host::{HostConfig, ServerHost};
use crate::rpc::server::{RpcCall, RpcReply, RpcRouter};
use crate::runtime_state::RuntimeStateInput;
use crate::ws_route::{WsAuthError, WsRoute, WsSession, WsSessions};

#[derive(Debug, Default)]
struct DevSessions;

#[async_trait]
impl WsSessions for DevSessions {
    async fn authenticate_upgrade(
        &self,
        _headers: &HeaderMap,
        _uri: &Uri,
    ) -> Result<WsSession, WsAuthError> {
        Ok(WsSession {
            session_id: "dev-local".to_owned(),
            subject: "local-development".to_owned(),
            scopes: vec![
                Scope::OrchestrationRead,
                Scope::OrchestrationOperate,
                Scope::SettingsWrite,
                Scope::ProvidersManage,
                Scope::EnvironmentMaintain,
                Scope::PreviewOperate,
                Scope::DiagnosticsRead,
                Scope::TerminalRead,
                Scope::TerminalOperate,
                Scope::FilesystemRead,
                Scope::FilesystemWrite,
                Scope::ReviewWrite,
                Scope::SourceControlWrite,
                Scope::AccessRead,
                Scope::AccessWrite,
                Scope::RelayRead,
                Scope::RelayWrite,
                Scope::RelayConfigure,
            ],
            proof_key_thumbprint: None,
        })
    }

    async fn mark_connected(&self, _session_id: &str) {}

    async fn mark_disconnected(&self, _session_id: &str) {}

    async fn await_invalidation(&self, _session: &WsSession) {
        future::pending::<()>().await;
    }
}

/// A router with the infrastructure methods that do not require domain services yet.
pub fn dev_rpc_router() -> Arc<RpcRouter<()>> {
    let mut router = RpcRouter::new();
    router
        .register(
            "server.probe",
            |_call: RpcCall<()>, _payload: Value| async move {
                RpcReply::value(json!({
                    "serverTime": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                }))
            },
        )
        .expect("server.probe is a declared RPC");
    crate::projects::register(&mut router);
    crate::filesystem::register(&mut router);
    crate::terminals::register(&mut router, crate::terminals::TerminalManager::new());
    crate::vcs::register(&mut router);
    crate::server_config::register(
        &mut router,
        crate::server_config::ServerConfigManager::new(),
    );
    crate::workspace::register(&mut router);
    crate::review::register(&mut router);
    crate::orchestration::register(
        &mut router,
        crate::orchestration::OrchestrationStore::default(),
    );
    Arc::new(router)
}

/// Builds the development HTTP application.
pub fn dev_app() -> Router {
    let ws = WsRoute::new(dev_rpc_router(), Arc::new(DevSessions), |_, _, _| ()).into_router();
    Router::new()
        .route(
            "/",
            get(|| async {
                Json(json!({
                    "name": "T3RS development server",
                    "unofficial": true,
                    "orchestrationProtocolVersion": t3rs_contracts::ORCHESTRATION_PROTOCOL_VERSION,
                }))
            }),
        )
        .merge(ws)
}

/// Runs the development server until the process is interrupted.
pub async fn serve_dev(host: Option<String>, port: u16) -> Result<(), crate::host::HostError> {
    let config = HostConfig {
        host,
        port,
        runtime_state_path: None,
        runtime_state: RuntimeStateInput {
            host: None,
            private_network_only: true,
            dev_url: None,
            port,
            service_managed: false,
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
            managed_policy: Some(None),
        },
        cors: None,
    };
    let host = ServerHost::bind(config).await?;
    let guard = host.startup_guard("T3RS");
    let serving = host.serving_handle();
    serving.mark_serving();
    host.serve(dev_app(), guard, None, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}
