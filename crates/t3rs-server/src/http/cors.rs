//! Browser CORS policy for the API routes.

use axum::http::{header, HeaderMap, HeaderValue, Method};
use t3rs_contracts::ORCHESTRATION_PROTOCOL_HEADER;

pub const BROWSER_API_CORS_ALLOWED_METHODS: [&str; 3] = ["GET", "POST", "OPTIONS"];
pub const BROWSER_API_CORS_ALLOWED_HEADERS: [&str; 9] = [
    "authorization",
    "b3",
    "traceparent",
    "content-type",
    "content-encoding",
    "dpop",
    "if-none-match",
    "if-modified-since",
    ORCHESTRATION_PROTOCOL_HEADER,
];
pub const BROWSER_API_CORS_EXPOSED_HEADERS: [&str; 1] = ["etag"];
pub const BROWSER_API_CORS_MAX_AGE_SECS: u32 = 600;

/// Origins of the packaged and development desktop renderers.
pub const DESKTOP_RENDERER_ORIGINS: [&str; 2] = ["t3code://app", "t3code-dev://app"];

/// MCP refuses every browser Origin with 403, so the browser CORS layer must not answer for it.
pub const MCP_HTTP_PATH: &str = "/mcp";

/// Which origins may make credentialed requests. Without a dev origin the
/// server answers every origin with the non-credentialed wildcard.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserCorsPolicy {
    credentialed_origins: Vec<String>,
}

/// What the CORS layer does with one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorsDecision {
    /// MCP paths: no CORS headers at all.
    Bypass,
    /// `Access-Control-Allow-Origin: *`, no credentials.
    Wildcard { vary_origin: bool },
    /// Dev mode with an `Origin` header: echo an allowed origin with
    /// credentials, or grant nothing to an origin that is not allowed.
    Credentialed { allow_origin: Option<String> },
}

impl BrowserCorsPolicy {
    pub fn wildcard() -> Self {
        Self::default()
    }

    /// Dev servers are single-origin: the dev origin, the desktop renderers
    /// and explicitly allowed origins get credentialed access.
    pub fn dev(dev_origin: &str, dev_allowed_origins: impl IntoIterator<Item = String>) -> Self {
        let mut credentialed_origins = vec![dev_origin.to_owned()];
        credentialed_origins.extend(DESKTOP_RENDERER_ORIGINS.iter().map(|o| (*o).to_owned()));
        credentialed_origins.extend(dev_allowed_origins);
        Self {
            credentialed_origins,
        }
    }

    pub fn decide(&self, path: &str, origin: Option<&str>) -> CorsDecision {
        let path = path.split('?').next().unwrap_or(path);
        if path == MCP_HTTP_PATH || path.starts_with("/mcp/up/") {
            return CorsDecision::Bypass;
        }
        if self.credentialed_origins.is_empty() {
            return CorsDecision::Wildcard { vary_origin: false };
        }
        match origin {
            // Originless desktop/native requests use the wildcard, but caches
            // must still key on Origin because browser requests differ.
            None => CorsDecision::Wildcard { vary_origin: true },
            Some(origin) => CorsDecision::Credentialed {
                allow_origin: self
                    .credentialed_origins
                    .iter()
                    .find(|allowed| allowed.as_str() == origin)
                    .cloned(),
            },
        }
    }

    /// Adds the decision's headers to a response. `preflight` adds the
    /// method/header/max-age grants an `OPTIONS` response carries.
    pub fn apply(&self, decision: &CorsDecision, preflight: bool, headers: &mut HeaderMap) {
        let allow_origin = match decision {
            CorsDecision::Bypass => return,
            CorsDecision::Wildcard { vary_origin } => {
                if *vary_origin {
                    append_vary_origin(headers);
                }
                Some(HeaderValue::from_static("*"))
            }
            CorsDecision::Credentialed { allow_origin } => {
                append_vary_origin(headers);
                allow_origin
                    .as_deref()
                    .and_then(|origin| HeaderValue::from_str(origin).ok())
                    .inspect(|_| {
                        headers.insert(
                            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                            HeaderValue::from_static("true"),
                        );
                    })
            }
        };
        let Some(allow_origin) = allow_origin else {
            return;
        };
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin);
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("etag"),
        );
        if preflight {
            let join = |values: &[&str]| HeaderValue::from_str(&values.join(", ")).ok();
            if let Some(value) = join(&BROWSER_API_CORS_ALLOWED_METHODS) {
                headers.insert(header::ACCESS_CONTROL_ALLOW_METHODS, value);
            }
            if let Some(value) = join(&BROWSER_API_CORS_ALLOWED_HEADERS) {
                headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, value);
            }
            headers.insert(
                header::ACCESS_CONTROL_MAX_AGE,
                HeaderValue::from(BROWSER_API_CORS_MAX_AGE_SECS),
            );
        }
    }
}

/// Adds `Origin` to `Vary` unless it is already listed.
pub fn append_vary_origin(headers: &mut HeaderMap) {
    let existing = headers
        .get(header::VARY)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let listed = existing.as_deref().is_some_and(|value| {
        value
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case("origin"))
    });
    if listed {
        return;
    }
    let value = match existing.as_deref() {
        Some(existing) if !existing.is_empty() => format!("{existing}, Origin"),
        _ => "Origin".to_owned(),
    };
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.insert(header::VARY, value);
    }
}

/// Middleware applying [`BrowserCorsPolicy`]; answers preflights itself.
pub async fn browser_cors_middleware(
    axum::extract::State(policy): axum::extract::State<std::sync::Arc<BrowserCorsPolicy>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let decision = policy.decide(request.uri().path(), origin.as_deref());
    if decision == CorsDecision::Bypass {
        return next.run(request).await;
    }
    let preflight = request.method() == Method::OPTIONS;
    let mut response = if preflight {
        let mut response = axum::response::Response::new(axum::body::Body::empty());
        *response.status_mut() = axum::http::StatusCode::NO_CONTENT;
        response
    } else {
        next.run(request).await
    };
    policy.apply(&decision, preflight, response.headers_mut());
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_servers_use_the_wildcard() {
        let policy = BrowserCorsPolicy::wildcard();
        let decision = policy.decide("/api/x?y=1", Some("https://app.example"));
        assert_eq!(decision, CorsDecision::Wildcard { vary_origin: false });
        let mut headers = HeaderMap::new();
        policy.apply(&decision, true, &mut headers);
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_METHODS],
            "GET, POST, OPTIONS"
        );
        assert_eq!(headers[header::ACCESS_CONTROL_MAX_AGE], "600");
        assert!(headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap()
            .contains(ORCHESTRATION_PROTOCOL_HEADER));
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
        assert!(!headers.contains_key(header::VARY));
    }

    #[test]
    fn mcp_paths_bypass_cors() {
        let policy = BrowserCorsPolicy::dev("http://localhost:5173", []);
        assert_eq!(
            policy.decide("/mcp", Some("http://x")),
            CorsDecision::Bypass
        );
        assert_eq!(policy.decide("/mcp/up/abc", None), CorsDecision::Bypass);
        assert_ne!(policy.decide("/mcpx", None), CorsDecision::Bypass);
    }

    #[test]
    fn dev_origins_are_credentialed() {
        let policy = BrowserCorsPolicy::dev("http://localhost:5173", ["http://extra".to_owned()]);
        for origin in ["http://localhost:5173", "t3code://app", "http://extra"] {
            let decision = policy.decide("/api", Some(origin));
            let mut headers = HeaderMap::new();
            policy.apply(&decision, false, &mut headers);
            assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], origin);
            assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
            assert_eq!(headers[header::VARY], "Origin");
        }
        let denied = policy.decide("/api", Some("http://evil"));
        let mut headers = HeaderMap::new();
        policy.apply(&denied, false, &mut headers);
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
    }

    #[test]
    fn dev_originless_requests_vary_on_origin() {
        let policy = BrowserCorsPolicy::dev("http://localhost:5173", []);
        let decision = policy.decide("/api", None);
        let mut headers = HeaderMap::new();
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        policy.apply(&decision, false, &mut headers);
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");
        assert_eq!(headers[header::VARY], "Accept-Encoding, Origin");
        append_vary_origin(&mut headers);
        assert_eq!(headers[header::VARY], "Accept-Encoding, Origin");
    }
}
