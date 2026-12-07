//! Which credential a request presents, and whether a browser may present it from that origin.

use url::Url;

use crate::auth::request::AuthRequest;

/// Origins of the desktop app's renderer.
pub const DESKTOP_RENDERER_ORIGINS: [&str; 2] = ["t3code://app", "t3code-dev://app"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialSource {
    Cookie,
    Bearer,
    Dpop,
    LegacyCookie,
    DevCookie,
}

impl CredentialSource {
    /// Cookies are sent by the browser on its own, so they need an origin check.
    pub fn is_browser_cookie(self) -> bool {
        matches!(self, Self::Cookie | Self::LegacyCookie | Self::DevCookie)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestCredential {
    pub token: String,
    pub source: CredentialSource,
}

fn parse_authorization(request: &AuthRequest, scheme: &str) -> Option<String> {
    let header = request.header("authorization")?;
    let prefix = header.get(..scheme.len() + 1)?;
    if !prefix[..scheme.len()].eq_ignore_ascii_case(scheme) || !prefix.ends_with(' ') {
        return None;
    }
    let token = header[prefix.len()..].trim();
    (!token.is_empty()).then(|| token.to_owned())
}

pub fn parse_bearer_token(request: &AuthRequest) -> Option<String> {
    parse_authorization(request, "Bearer")
}

pub fn parse_dpop_token(request: &AuthRequest) -> Option<String> {
    parse_authorization(request, "DPoP")
}

/// Session cookie, then Bearer, then DPoP, then the legacy cookie.
pub fn select_request_credential(
    request: &AuthRequest,
    cookie_name: &str,
    legacy_cookie_name: Option<&str>,
) -> Option<RequestCredential> {
    let credential = |token: &str, source| RequestCredential {
        token: token.to_owned(),
        source,
    };
    if let Some(token) = request
        .cookie(cookie_name)
        .filter(|token| !token.is_empty())
    {
        return Some(credential(token, CredentialSource::Cookie));
    }
    if let Some(token) = parse_bearer_token(request) {
        return Some(credential(&token, CredentialSource::Bearer));
    }
    if let Some(token) = parse_dpop_token(request) {
        return Some(credential(&token, CredentialSource::Dpop));
    }
    legacy_cookie_name
        .and_then(|name| request.cookie(name))
        .map(|token| credential(token, CredentialSource::LegacyCookie))
}

fn first_header_value(value: Option<&str>) -> Option<String> {
    let first = value?.split(',').next()?.trim().to_ascii_lowercase();
    (!first.is_empty()).then_some(first)
}

/// `host[:port]` of an origin, without the scheme's default port.
fn origin_host(origin: &str) -> Option<String> {
    let url = Url::parse(origin).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

/// A missing Origin covers same-origin reads and non-browser clients. Otherwise the request
/// must be same-origin, come from a trusted app origin, or name this server's own host.
pub fn is_browser_origin_allowed(request: &AuthRequest, trusted_origins: &[String]) -> bool {
    let Some(origin) = request.header("origin") else {
        return true;
    };
    if request.header("sec-fetch-site") == Some("same-origin") {
        return true;
    }
    if trusted_origins.iter().any(|trusted| trusted == origin) {
        return true;
    }
    let Some(host) = origin_host(origin) else {
        return false;
    };
    Some(&host) == first_header_value(request.header("host")).as_ref()
        || Some(&host) == first_header_value(request.header("x-forwarded-host")).as_ref()
}

/// `wsTicket` and `dpop` from a WebSocket upgrade URL; sockets cannot set headers.
pub(super) fn websocket_upgrade_query(request: &AuthRequest) -> (Option<String>, Option<String>) {
    let Some(url) = request.url.as_deref().and_then(|url| Url::parse(url).ok()) else {
        return (None, None);
    };
    let (mut ticket, mut dpop) = (None, None);
    // Like `Object.fromEntries`, the last occurrence of a name wins.
    for (name, value) in url.query_pairs() {
        match name.as_ref() {
            "wsTicket" => ticket = Some(value.into_owned()),
            "dpop" => dpop = Some(value.into_owned()),
            _ => {}
        }
    }
    (ticket, dpop)
}
