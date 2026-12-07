//! Answers 503 until the server's routes are ready to serve.
//!
//! The listener accepts connections before migrations and service startup
//! finish; requests in between must not hang.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use t3rs_contracts::{DatabaseMigrationProgress, ServerStartupStatus};
use tokio::sync::watch;

type MigrationProgress = dyn Fn() -> Option<DatabaseMigrationProgress> + Send + Sync;

#[derive(Clone)]
pub struct StartupGuard {
    serving: watch::Receiver<bool>,
    migration_progress: Arc<MigrationProgress>,
    product_name: Arc<str>,
}

impl StartupGuard {
    /// `serving` turns true once every route can answer.
    pub fn new(serving: watch::Receiver<bool>, product_name: &str) -> Self {
        Self {
            serving,
            migration_progress: Arc::new(|| None),
            product_name: product_name.into(),
        }
    }

    pub fn with_migration_progress(
        mut self,
        progress: impl Fn() -> Option<DatabaseMigrationProgress> + Send + Sync + 'static,
    ) -> Self {
        self.migration_progress = Arc::new(progress);
        self
    }

    pub fn is_serving(&self) -> bool {
        *self.serving.borrow()
    }

    fn reject(&self, wants_html: bool, upgrade: bool) -> Response {
        let mut response = if upgrade {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        } else {
            let migration = (self.migration_progress)();
            let name = &*self.product_name;
            let body = if wants_html {
                let message = match &migration {
                    Some(progress) => format!(
                        "Upgrading database ({} of {})",
                        progress.current, progress.total
                    ),
                    None => format!("Starting {name}…"),
                };
                format!(
                    "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><meta http-equiv=\"refresh\" content=\"1\"><title>Starting {name}</title><style>:root{{color-scheme:light dark}}body{{margin:0;min-height:100vh;display:grid;place-content:center;text-align:center;font:16px system-ui}}h1{{font-size:20px}}p{{opacity:.7}}</style></head><body><h1>{message}</h1><p>The app will open when startup finishes.</p></body></html>"
                )
            } else {
                serde_json::to_string(&ServerStartupStatus {
                    status: Default::default(),
                    migration,
                })
                .unwrap_or_default()
            };
            let mut response = (StatusCode::SERVICE_UNAVAILABLE, body).into_response();
            let headers = response.headers_mut();
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(if wants_html {
                    "text/html; charset=utf-8"
                } else {
                    "application/json; charset=utf-8"
                }),
            );
            headers.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
                ),
            );
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            response
        };
        let headers = response.headers_mut();
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
        response
    }
}

pub async fn startup_guard_middleware(
    State(guard): State<StartupGuard>,
    request: Request,
    next: Next,
) -> Response {
    if guard.is_serving() {
        return next.run(request).await;
    }
    let headers = request.headers();
    let wants_html = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|accept| accept.contains("text/html"));
    guard.reject(wants_html, headers.contains_key(header::UPGRADE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    fn app(guard: StartupGuard) -> Router {
        Router::new().route("/", get(|| async { "ready" })).layer(
            axum::middleware::from_fn_with_state(guard, startup_guard_middleware),
        )
    }

    async fn get_with(
        app: &Router,
        headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut request = Request::builder().uri("/");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (
            parts.status,
            parts.headers,
            String::from_utf8(bytes.to_vec()).unwrap(),
        )
    }

    #[tokio::test]
    async fn rejects_until_serving_then_passes_through() {
        let (serving, receiver) = watch::channel(false);
        let app = app(
            StartupGuard::new(receiver, "T3RS").with_migration_progress(|| {
                Some(DatabaseMigrationProgress {
                    current: 3,
                    total: 9,
                })
            }),
        );

        let (status, headers, body) = get_with(&app, &[]).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers["retry-after"], "1");
        assert_eq!(headers["connection"], "close");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["content-type"], "application/json; charset=utf-8");
        assert_eq!(
            body,
            r#"{"status":"starting","migration":{"current":3,"total":9}}"#
        );

        let (_, headers, body) = get_with(&app, &[("accept", "text/html,*/*")]).await;
        assert_eq!(headers["content-type"], "text/html; charset=utf-8");
        assert!(body.contains("Upgrading database (3 of 9)"));

        let (status, headers, body) = get_with(&app, &[("upgrade", "websocket")]).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers["retry-after"], "1");
        assert!(body.is_empty());

        serving.send_replace(true);
        let (status, _, body) = get_with(&app, &[]).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "ready"));
    }
}
