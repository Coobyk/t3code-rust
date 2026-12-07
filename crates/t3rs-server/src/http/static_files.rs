//! Serves the built web client, or sends loopback browsers to the dev server.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use tokio::io::AsyncReadExt;

use super::assets::{has_extension, mime_type_for_path};
use super::conditional::{matches_conditional_headers, weak_file_etag, ConditionalHeaders};
use super::request_url::request_url;

/// The dev proxy and this handler must share prefixes, or the proxy gets
/// index.html responses or redirect loops.
pub const DEV_PROXIED_PATH_PREFIXES: [&str; 5] = ["/api", "/oauth", "/.well-known", "/ws", "/mcp"];

pub fn is_dev_proxied_path(pathname: &str) -> bool {
    DEV_PROXIED_PATH_PREFIXES.iter().any(|prefix| {
        pathname == *prefix
            || pathname
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

pub fn is_loopback_hostname(hostname: &str) -> bool {
    let hostname = hostname.trim().to_ascii_lowercase();
    let hostname = hostname
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(&hostname);
    matches!(hostname, "127.0.0.1" | "::1" | "localhost")
}

/// Hostname of a `Host` header value, without the port.
fn host_name(host: &str) -> &str {
    if let Some(end) = host.find(']') {
        return &host[..=end];
    }
    host.rsplit_once(':').map_or(host, |(name, _)| name)
}

/// The dev server URL carrying the request's path and query.
pub fn resolve_dev_redirect_url(dev_url: &str, path_and_query: &str) -> String {
    let origin_end = dev_url
        .find("://")
        .map(|scheme| scheme + 3)
        .and_then(|start| {
            dev_url[start..]
                .find(['/', '?', '#'])
                .map(|end| start + end)
        })
        .unwrap_or(dev_url.len());
    format!("{}{path_and_query}", &dev_url[..origin_end])
}

#[derive(Debug, Clone, Default)]
pub struct StaticSiteConfig {
    pub static_dir: Option<PathBuf>,
    pub dev_url: Option<String>,
    pub listener_is_tls: bool,
}

/// State for [`static_and_dev_handler`].
#[derive(Debug, Clone, Default)]
pub struct StaticSite {
    config: StaticSiteConfig,
    /// Build outputs named by the bundler manifest. A hash-like name is not
    /// enough: custom static files can use the same naming pattern.
    immutable_assets: Arc<HashSet<String>>,
}

impl StaticSite {
    pub async fn load(config: StaticSiteConfig) -> Self {
        let immutable_assets = match &config.static_dir {
            Some(dir) => load_immutable_build_assets(dir).await,
            None => HashSet::new(),
        };
        Self {
            config,
            immutable_assets: Arc::new(immutable_assets),
        }
    }
}

async fn load_immutable_build_assets(static_dir: &Path) -> HashSet<String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        file: String,
        #[serde(default)]
        css: Vec<String>,
        #[serde(default)]
        assets: Vec<String>,
    }
    let manifest = static_dir.join(".vite").join("manifest.json");
    let Ok(raw) = tokio::fs::read_to_string(manifest).await else {
        return HashSet::new();
    };
    serde_json::from_str::<std::collections::HashMap<String, Entry>>(&raw)
        .map(|entries| {
            entries
                .into_values()
                .flat_map(|entry| {
                    std::iter::once(entry.file)
                        .chain(entry.css)
                        .chain(entry.assets)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `assets/<name>-<8 word chars>.<ext>`.
fn has_hashed_asset_name(relative: &str) -> bool {
    let Some(rest) = relative.strip_prefix("assets/") else {
        return false;
    };
    let Some((stem, extension)) = rest.rsplit_once('.') else {
        return false;
    };
    if extension.is_empty() || stem.len() < 10 {
        return false;
    }
    let (name, hash) = stem.split_at(stem.len() - 8);
    hash.is_char_boundary(0)
        && hash
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && name.len() >= 2
        && name.ends_with('-')
}

/// The path under the static root a request names, or `None` when invalid.
fn static_relative_path(pathname: &str) -> Option<PathBuf> {
    let request = if pathname == "/" {
        "/index.html"
    } else {
        pathname
    };
    let raw = request.trim_start_matches(['/', '\\']);
    if raw.is_empty() || raw.starts_with("..") || raw.contains('\0') {
        return None;
    }
    let mut normalized = PathBuf::new();
    for segment in raw.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                if !normalized.pop() {
                    return None;
                }
            }
            segment => normalized.push(segment),
        }
    }
    let plain = normalized
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    (plain && !normalized.as_os_str().is_empty()).then_some(normalized)
}

fn text(status: StatusCode, body: &'static str) -> Response {
    (status, body).into_response()
}

async fn open_static_file(path: &Path) -> Option<(tokio::fs::File, std::fs::Metadata)> {
    let file = tokio::fs::File::open(path).await.ok()?;
    let metadata = file.metadata().await.ok()?;
    metadata.is_file().then_some((file, metadata))
}

fn http_date(time: std::time::SystemTime) -> String {
    DateTime::<Utc>::from(time)
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}

fn file_body(file: tokio::fs::File, size: u64) -> Body {
    Body::from_stream(futures::stream::try_unfold(
        (file, size),
        |(mut file, remaining)| async move {
            if remaining == 0 {
                return Ok::<_, std::io::Error>(None);
            }
            let mut chunk = vec![0u8; remaining.min(64 * 1024) as usize];
            let read = file.read(&mut chunk).await?;
            if read == 0 {
                return Ok(None);
            }
            chunk.truncate(read);
            Ok(Some((chunk, (file, remaining - read as u64))))
        },
    ))
}

fn header_str<'a>(headers: &'a HeaderMap, name: header::HeaderName) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// `GET *` fallback: static files with SPA fallback, or the dev redirect.
pub async fn static_and_dev_handler(State(site): State<StaticSite>, request: Request) -> Response {
    let config = &site.config;
    let headers = request.headers();
    let uri = request.uri();
    if request_url(headers, uri, config.listener_is_tls).is_none() {
        return text(StatusCode::BAD_REQUEST, "Bad Request");
    }
    let pathname = uri.path();
    if let Some(dev_url) = &config.dev_url {
        if is_dev_proxied_path(pathname) {
            return text(StatusCode::NOT_FOUND, "Not Found");
        }
        let host = header_str(headers, header::HOST).unwrap_or_default();
        if is_loopback_hostname(host_name(host)) {
            let target = uri
                .path_and_query()
                .map_or(pathname, |value| value.as_str());
            return match HeaderValue::from_str(&resolve_dev_redirect_url(dev_url, target)) {
                Ok(location) => (StatusCode::FOUND, [(header::LOCATION, location)]).into_response(),
                Err(_) => text(StatusCode::BAD_REQUEST, "Bad Request"),
            };
        }
    }
    let Some(static_dir) = &config.static_dir else {
        if config.dev_url.is_some() {
            // A shared built dev server prints its URL before the first web
            // build lands. Reload until it does.
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CONTENT_TYPE, "text/html"), (header::RETRY_AFTER, "2")],
                "<!doctype html><meta http-equiv=\"refresh\" content=\"2\"><p>Waiting for the first web build. This page reloads by itself.</p>",
            )
                .into_response();
        }
        return text(
            StatusCode::SERVICE_UNAVAILABLE,
            "No static directory configured and no dev URL set.",
        );
    };
    let Some(relative) = static_relative_path(pathname) else {
        return text(StatusCode::BAD_REQUEST, "Invalid static file path");
    };
    let static_root = std::path::absolute(static_dir).unwrap_or_else(|_| static_dir.clone());
    let mut file_path = static_root.join(&relative);
    if !has_extension(&file_path) {
        file_path.push("index.html");
    }
    let (file, metadata) = match open_static_file(&file_path).await {
        Some(opened) => opened,
        None => {
            file_path = static_root.join("index.html");
            match open_static_file(&file_path).await {
                Some(opened) => opened,
                None => return text(StatusCode::NOT_FOUND, "Not Found"),
            }
        }
    };
    let mime =
        mime_type_for_path(&file_path.to_string_lossy()).unwrap_or("application/octet-stream");
    let is_html = mime == "text/html";
    let relative = file_path
        .strip_prefix(&static_root)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let immutable =
        !is_html && has_hashed_asset_name(&relative) && site.immutable_assets.contains(&relative);

    let mut response_headers = HeaderMap::new();
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }),
    );
    if is_html {
        // The app can approve agents and start threads in one click, so no
        // other site may frame it.
        response_headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("frame-ancestors 'none'"),
        );
        response_headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    }
    // Deployments can preserve HTML size and mtime while changing its bundle URLs.
    let modified = (!is_html).then(|| metadata.modified().ok()).flatten();
    let validators = modified.map(|modified| {
        let millis = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis());
        (
            weak_file_etag(metadata.len(), millis, ""),
            http_date(modified),
        )
    });
    if let Some((etag, last_modified)) = &validators {
        if let (Ok(etag), Ok(last_modified)) = (
            HeaderValue::from_str(etag),
            HeaderValue::from_str(last_modified),
        ) {
            response_headers.insert(header::ETAG, etag);
            response_headers.insert(header::LAST_MODIFIED, last_modified);
        }
    }
    let unchanged = matches_conditional_headers(ConditionalHeaders {
        if_none_match: header_str(headers, header::IF_NONE_MATCH),
        if_modified_since: header_str(headers, header::IF_MODIFIED_SINCE),
        etag: validators.as_ref().map(|(etag, _)| etag.as_str()),
        last_modified: validators.as_ref().map(|(_, modified)| modified.as_str()),
    });
    if !is_html && unchanged {
        response_headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        return (StatusCode::NOT_MODIFIED, response_headers).into_response();
    }
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(if is_html {
            "text/html; charset=utf-8"
        } else {
            mime
        }),
    );
    response_headers.insert(header::CONTENT_LENGTH, HeaderValue::from(metadata.len()));
    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        file_body(file, metadata.len())
    };
    (response_headers, body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;

    async fn site(dir: &Path, dev_url: Option<&str>) -> Router {
        let site = StaticSite::load(StaticSiteConfig {
            static_dir: Some(dir.to_owned()),
            dev_url: dev_url.map(str::to_owned),
            listener_is_tls: false,
        })
        .await;
        Router::new()
            .fallback(get(static_and_dev_handler))
            .with_state(site)
    }

    async fn send(app: &Router, path: &str, host: &str, extra: &[(&str, &str)]) -> Response {
        let mut request = Request::builder().uri(path).header("host", host);
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        app.clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    async fn body(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<html>app</html>").unwrap();
        std::fs::create_dir_all(dir.path().join("assets")).unwrap();
        std::fs::create_dir_all(dir.path().join(".vite")).unwrap();
        std::fs::write(dir.path().join("assets/app-abcd1234.js"), "built").unwrap();
        std::fs::write(dir.path().join("assets/own-abcd1234.js"), "custom").unwrap();
        std::fs::write(
            dir.path().join(".vite/manifest.json"),
            r#"{"index.html":{"file":"assets/app-abcd1234.js","css":["assets/app-abcd1234.css"]}}"#,
        )
        .unwrap();
        dir
    }

    #[test]
    fn path_helpers() {
        assert!(is_dev_proxied_path("/api"));
        assert!(is_dev_proxied_path("/ws/x"));
        assert!(!is_dev_proxied_path("/apiary"));
        assert!(is_loopback_hostname("[::1]"));
        assert!(is_loopback_hostname(" LOCALHOST "));
        assert!(!is_loopback_hostname("example.com"));
        assert_eq!(host_name("[::1]:3000"), "[::1]");
        assert_eq!(host_name("localhost:3000"), "localhost");
        assert_eq!(
            resolve_dev_redirect_url("http://localhost:5173/base?x=1", "/a/b?c=d"),
            "http://localhost:5173/a/b?c=d"
        );
        assert_eq!(static_relative_path("/"), Some("index.html".into()));
        assert_eq!(static_relative_path("/a/../b.js"), Some("b.js".into()));
        assert_eq!(static_relative_path("/../secret"), None);
        assert_eq!(static_relative_path("/a/../../secret"), None);
        assert_eq!(static_relative_path("/..hidden"), None);
        assert!(has_hashed_asset_name("assets/app-abcd1234.js"));
        assert!(!has_hashed_asset_name("assets/app.js"));
        assert!(!has_hashed_asset_name("other/app-abcd1234.js"));
    }

    #[tokio::test]
    async fn serves_files_with_spa_fallback_and_frame_protection() {
        let dir = fixture();
        let app = site(dir.path(), None).await;
        for path in ["/", "/threads/abc", "/missing.png"] {
            let response = send(&app, path, "example.com", &[]).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let headers = response.headers().clone();
            assert_eq!(headers["content-type"], "text/html; charset=utf-8");
            assert_eq!(headers["cache-control"], "no-cache");
            assert_eq!(headers["x-frame-options"], "DENY");
            assert!(headers.get("etag").is_none());
            assert_eq!(body(response).await, "<html>app</html>");
        }
        let response = send(&app, "/../etc/passwd", "example.com", &[]).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn only_manifest_assets_are_immutable_and_validators_revalidate() {
        let dir = fixture();
        let app = site(dir.path(), None).await;
        let built = send(&app, "/assets/app-abcd1234.js", "example.com", &[]).await;
        assert_eq!(
            built.headers()["cache-control"],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(built.headers()["content-type"], "text/javascript");
        let etag = built.headers()["etag"].to_str().unwrap().to_owned();
        assert_eq!(body(built).await, "built");

        let custom = send(&app, "/assets/own-abcd1234.js", "example.com", &[]).await;
        assert_eq!(custom.headers()["cache-control"], "no-cache");

        let cached = send(
            &app,
            "/assets/app-abcd1234.js",
            "example.com",
            &[("if-none-match", &etag)],
        )
        .await;
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()["vary"], "Accept-Encoding");

        // If-None-Match wins over a matching date.
        let stale = send(
            &app,
            "/assets/app-abcd1234.js",
            "example.com",
            &[
                ("if-none-match", "\"other\""),
                ("if-modified-since", "Fri, 01 Jan 2100 00:00:00 GMT"),
            ],
        )
        .await;
        assert_eq!(stale.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn dev_mode_redirects_loopback_and_hides_proxied_paths() {
        let dir = fixture();
        let app = site(dir.path(), Some("http://localhost:5173/")).await;
        let redirect = send(&app, "/threads/1?x=2", "localhost:3773", &[]).await;
        assert_eq!(redirect.status(), StatusCode::FOUND);
        assert_eq!(
            redirect.headers()["location"],
            "http://localhost:5173/threads/1?x=2"
        );
        let proxied = send(&app, "/api/unknown", "localhost:3773", &[]).await;
        assert_eq!(proxied.status(), StatusCode::NOT_FOUND);
        let remote = send(&app, "/", "box.tailnet.ts.net", &[]).await;
        assert_eq!(remote.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_static_dir_is_503() {
        let waiting = Router::new()
            .fallback(get(static_and_dev_handler))
            .with_state(
                StaticSite::load(StaticSiteConfig {
                    dev_url: Some("http://localhost:5173".into()),
                    ..Default::default()
                })
                .await,
            );
        let response = send(&waiting, "/", "box.example", &[]).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "2");
    }
}
