//! Session cookie naming and client metadata derivation.

use t3rs_contracts::{
    AuthClientMetadata, AuthClientMetadataDeviceType, AuthClientPresentationMetadata,
};

use super::request::AuthRequest;
use crate::encoding::sha256_hex;
use crate::host::{is_ip_literal, is_loopback_ip_address, is_remote_reachable_host};

const SESSION_COOKIE_NAME: &str = "t3_session";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerMode {
    Web,
    Desktop,
}

#[derive(Debug, Clone)]
pub struct SessionCookieInput<'a> {
    pub mode: ServerMode,
    pub port: u16,
    pub host: Option<&'a str>,
    pub instance_key: &'a str,
    pub environment_id: &'a str,
    pub development: bool,
}

/// Cookies span ports; use separate names for servers sharing a hostname.
pub fn resolve_session_cookie_name(input: &SessionCookieInput<'_>) -> String {
    if input.mode == ServerMode::Desktop {
        return format!("{SESSION_COOKIE_NAME}_{}", input.port);
    }
    let remote = !input.development && is_remote_reachable_host(input.host);
    let key = if remote {
        input.environment_id
    } else {
        input.instance_key
    };
    let instance_hash = &sha256_hex(key)[..12];
    if remote {
        format!("{SESSION_COOKIE_NAME}_{instance_hash}")
    } else {
        format!("{SESSION_COOKIE_NAME}_{}_{instance_hash}", input.port)
    }
}

pub fn resolve_legacy_session_cookie_name(
    mode: ServerMode,
    host: Option<&str>,
    development: bool,
) -> Option<String> {
    (mode == ServerMode::Web && !development && is_remote_reachable_host(host))
        .then(|| SESSION_COOKIE_NAME.to_owned())
}

fn normalize_non_empty(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn normalize_ip_address(value: Option<&str>) -> Option<String> {
    let normalized = normalize_non_empty(value)?;
    Some(match normalized.strip_prefix("::ffff:") {
        Some(rest) => rest.to_owned(),
        None => normalized,
    })
}

fn infer_device_type(user_agent: Option<&str>) -> AuthClientMetadataDeviceType {
    let Some(user_agent) = user_agent else {
        return AuthClientMetadataDeviceType::UnknownValue;
    };
    let ua = user_agent.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| ua.contains(needle));
    if has(&["bot", "crawler", "spider", "slurp", "curl", "wget"]) {
        AuthClientMetadataDeviceType::Bot
    } else if has(&["ipad", "tablet"]) {
        AuthClientMetadataDeviceType::Tablet
    } else if has(&["iphone", "mobile"]) {
        AuthClientMetadataDeviceType::Mobile
    } else {
        AuthClientMetadataDeviceType::Desktop
    }
}

fn infer_browser(user_agent: Option<&str>) -> Option<String> {
    let ua = user_agent?.to_lowercase();
    // Upstream pattern: /edg(?:e|a|ios)?\//
    let is_edge = ["edg/", "edge/", "edga/", "edgios/"]
        .iter()
        .any(|needle| ua.contains(needle));
    let name = if is_edge {
        "Edge"
    } else if ua.contains("opr/") || ua.contains("opios/") {
        "Opera"
    } else if ua.contains("firefox/") || ua.contains("fxios/") {
        "Firefox"
    } else if ua.contains("electron/") {
        "Electron"
    } else if ua.contains("chrome/") || ua.contains("crios/") {
        "Chrome"
    } else if ua.contains("safari/") {
        "Safari"
    } else {
        return None;
    };
    Some(name.to_owned())
}

fn infer_os(user_agent: Option<&str>) -> Option<String> {
    let ua = user_agent?.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| ua.contains(needle));
    let name = if has(&["iphone", "ipad", "ipod"]) {
        "iOS"
    } else if has(&["android"]) {
        "Android"
    } else if has(&["mac os x", "macintosh"]) {
        "macOS"
    } else if has(&["windows nt"]) {
        "Windows"
    } else if has(&["linux"]) {
        "Linux"
    } else {
        return None;
    };
    Some(name.to_owned())
}

/// A loopback peer is a local reverse proxy (Tailscale Serve); trust only the entry it appended.
fn resolve_client_ip_address(request: &AuthRequest) -> Option<String> {
    let peer = normalize_ip_address(request.remote_address.as_deref())?;
    if !is_loopback_ip_address(&peer) {
        return Some(peer);
    }
    let forwarded = request
        .header("x-forwarded-for")
        .and_then(|value| normalize_ip_address(value.split(',').next_back()));
    match forwarded {
        Some(forwarded) if is_ip_literal(&forwarded) => Some(forwarded),
        _ => Some(peer),
    }
}

pub fn derive_auth_client_metadata(
    request: &AuthRequest,
    presented: Option<&AuthClientPresentationMetadata>,
) -> AuthClientMetadata {
    let user_agent = normalize_non_empty(request.header("user-agent"));
    let presented = presented_fields(presented);
    AuthClientMetadata {
        label: presented.label.filter(|label| !label.is_empty()),
        ip_address: resolve_client_ip_address(request),
        device_type: presented
            .device_type
            .unwrap_or_else(|| infer_device_type(user_agent.as_deref())),
        os: presented.os.or_else(|| infer_os(user_agent.as_deref())),
        browser: infer_browser(user_agent.as_deref()),
        user_agent,
    }
}

struct Presented {
    label: Option<String>,
    device_type: Option<AuthClientMetadataDeviceType>,
    os: Option<String>,
}

/// Reads the presentation metadata through its wire form so this module does not depend on the
/// exact optionality the generated contract gives each field.
fn presented_fields(presented: Option<&AuthClientPresentationMetadata>) -> Presented {
    let value = presented.and_then(|presented| serde_json::to_value(presented).ok());
    let text = |key: &str| {
        value
            .as_ref()
            .and_then(|value| value.get(key))
            .and_then(|field| field.as_str())
            .map(str::to_owned)
    };
    Presented {
        label: text("label"),
        device_type: text("deviceType").map(AuthClientMetadataDeviceType::from),
        os: text("os"),
    }
}

pub fn default_client_metadata() -> AuthClientMetadata {
    AuthClientMetadata {
        label: None,
        ip_address: None,
        user_agent: None,
        device_type: AuthClientMetadataDeviceType::UnknownValue,
        os: None,
        browser: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(
        mode: ServerMode,
        host: Option<&'a str>,
        development: bool,
    ) -> SessionCookieInput<'a> {
        SessionCookieInput {
            mode,
            port: 3773,
            host,
            instance_key: "/state/a",
            environment_id: "env-1",
            development,
        }
    }

    #[test]
    fn cookie_names_follow_mode_and_reachability() {
        assert_eq!(
            resolve_session_cookie_name(&input(ServerMode::Desktop, None, false)),
            "t3_session_3773"
        );
        let local = resolve_session_cookie_name(&input(ServerMode::Web, None, false));
        assert_eq!(
            local,
            format!("t3_session_3773_{}", &sha256_hex("/state/a")[..12])
        );
        let remote = resolve_session_cookie_name(&input(ServerMode::Web, Some("0.0.0.0"), false));
        assert_eq!(remote, format!("t3_session_{}", &sha256_hex("env-1")[..12]));
        // Development servers always keep the per-port name.
        let dev = resolve_session_cookie_name(&input(ServerMode::Web, Some("0.0.0.0"), true));
        assert_eq!(dev, local);
        assert_eq!(
            resolve_legacy_session_cookie_name(ServerMode::Web, Some("0.0.0.0"), false).as_deref(),
            Some("t3_session")
        );
        assert_eq!(
            resolve_legacy_session_cookie_name(ServerMode::Web, None, false),
            None
        );
        assert_eq!(
            resolve_legacy_session_cookie_name(ServerMode::Desktop, Some("0.0.0.0"), false),
            None
        );
    }

    #[test]
    fn metadata_is_inferred_from_user_agent() {
        let request = AuthRequest::new("GET", "http://x/")
            .with_header(
                "User-Agent",
                "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605 Version/17.0 Mobile/15E148 Safari/604.1",
            )
            .with_remote_address("::ffff:10.0.0.9");
        let metadata = derive_auth_client_metadata(&request, None);
        assert_eq!(metadata.device_type, AuthClientMetadataDeviceType::Mobile);
        assert_eq!(metadata.os.as_deref(), Some("iOS"));
        assert_eq!(metadata.browser.as_deref(), Some("Safari"));
        assert_eq!(metadata.ip_address.as_deref(), Some("10.0.0.9"));
    }

    #[test]
    fn forwarded_for_is_trusted_only_from_a_loopback_peer() {
        let proxied = AuthRequest::new("GET", "http://x/")
            .with_header("x-forwarded-for", "6.6.6.6, 100.64.0.7")
            .with_remote_address("127.0.0.1");
        assert_eq!(
            derive_auth_client_metadata(&proxied, None)
                .ip_address
                .as_deref(),
            Some("100.64.0.7")
        );
        let direct = AuthRequest::new("GET", "http://x/")
            .with_header("x-forwarded-for", "6.6.6.6")
            .with_remote_address("192.168.1.2");
        assert_eq!(
            derive_auth_client_metadata(&direct, None)
                .ip_address
                .as_deref(),
            Some("192.168.1.2")
        );
        let garbage = AuthRequest::new("GET", "http://x/")
            .with_header("x-forwarded-for", "not-an-ip")
            .with_remote_address("127.0.0.1");
        assert_eq!(
            derive_auth_client_metadata(&garbage, None)
                .ip_address
                .as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            derive_auth_client_metadata(&garbage, None).device_type,
            AuthClientMetadataDeviceType::UnknownValue
        );
    }
}
