//! Public request URL reconstruction behind TLS-terminating proxies.

use axum::http::{header::HOST, HeaderMap, Uri};

/// The scheme the client used: `https` when the listener is TLS or a proxy
/// (Tailscale Serve, tunnels) says so in `X-Forwarded-Proto`. OAuth, DPoP and
/// pairing URLs depend on it.
pub fn request_scheme(headers: &HeaderMap, listener_is_tls: bool) -> &'static str {
    let forwarded_https = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        == Some("https");
    if listener_is_tls || forwarded_https {
        "https"
    } else {
        "http"
    }
}

/// The absolute URL of the request, or `None` without a usable `Host`.
pub fn request_url(headers: &HeaderMap, uri: &Uri, listener_is_tls: bool) -> Option<String> {
    let host = uri
        .authority()
        .map(|authority| authority.as_str())
        .or_else(|| headers.get(HOST).and_then(|value| value.to_str().ok()))?;
    if host.is_empty() || host.contains(['/', '\\', ' ', '@']) {
        return None;
    }
    let path = uri.path_and_query().map_or("/", |value| value.as_str());
    Some(format!(
        "{}://{host}{path}",
        request_scheme(headers, listener_is_tls)
    ))
}

/// The decoded value of a query parameter, first occurrence.
pub fn query_param(uri: &Uri, name: &str) -> Option<String> {
    query_pairs(uri)
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

pub fn has_query_param(uri: &Uri, name: &str) -> bool {
    query_pairs(uri).any(|(key, _)| key == name)
}

fn query_pairs(uri: &Uri) -> impl Iterator<Item = (String, String)> + '_ {
    uri.query()
        .unwrap_or("")
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            let decoded = bytes
                .get(index + 1..index + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            if let Some(decoded) = decoded {
                out.push(decoded);
                index += 3;
                continue;
            }
        }
        out.push(if byte == b'+' { b' ' } else { byte });
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn forwarded_proto_upgrades_scheme() {
        let uri: Uri = "/ws?a=1".parse().unwrap();
        let plain = headers(&[("host", "example.test:3773")]);
        assert_eq!(
            request_url(&plain, &uri, false).unwrap(),
            "http://example.test:3773/ws?a=1"
        );
        let proxied = headers(&[("host", "example.test"), ("x-forwarded-proto", "https")]);
        assert_eq!(
            request_url(&proxied, &uri, false).unwrap(),
            "https://example.test/ws?a=1"
        );
        let other = headers(&[("host", "example.test"), ("x-forwarded-proto", "http")]);
        assert_eq!(request_scheme(&other, true), "https");
        assert_eq!(request_scheme(&other, false), "http");
    }

    #[test]
    fn missing_or_malformed_host_has_no_url() {
        let uri: Uri = "/".parse().unwrap();
        assert!(request_url(&HeaderMap::new(), &uri, false).is_none());
        assert!(request_url(&headers(&[("host", "a/b")]), &uri, false).is_none());
    }

    #[test]
    fn query_params_decode() {
        let uri: Uri = "/ws?orchestrationProtocol=2&frameParts&x=a%20b+c&bad=%zz"
            .parse()
            .unwrap();
        assert_eq!(
            query_param(&uri, "orchestrationProtocol").as_deref(),
            Some("2")
        );
        assert_eq!(query_param(&uri, "frameParts").as_deref(), Some(""));
        assert!(has_query_param(&uri, "frameParts"));
        assert!(!has_query_param(&uri, "missing"));
        assert_eq!(query_param(&uri, "x").as_deref(), Some("a b c"));
        assert_eq!(query_param(&uri, "bad").as_deref(), Some("%zz"));
    }
}
