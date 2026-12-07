//! Host classification: which bind hosts stay on this machine and which are reachable remotely.

use std::net::{IpAddr, Ipv4Addr};

pub fn normalize_hostname(host: &str) -> String {
    let lower = host.to_lowercase();
    let unbracketed = lower.strip_prefix('[').unwrap_or(&lower);
    let unbracketed = unbracketed.strip_suffix(']').unwrap_or(unbracketed);
    unbracketed.trim_end_matches('.').to_owned()
}

fn is_loopback_ipv4_literal(address: &str) -> bool {
    address.parse::<Ipv4Addr>().is_ok() && address.starts_with("127.")
}

/// The loopback address a server given `host` listens on, or `None` when it may listen beyond
/// this machine. Unset means 127.0.0.1. Only a loopback literal or `localhost` counts: an empty
/// host listens on every interface, and any other name resolves through DNS.
pub fn loopback_bind_address(host: Option<&str>) -> Option<String> {
    let Some(host) = host else {
        return Some("127.0.0.1".to_owned());
    };
    let address = normalize_hostname(host);
    if address == "localhost" {
        return Some("127.0.0.1".to_owned());
    }
    (is_loopback_ipv4_literal(&address) || address == "::1").then_some(address)
}

pub fn is_remote_reachable_host(host: Option<&str>) -> bool {
    loopback_bind_address(host).is_none()
}

pub fn is_loopback_ip_address(address: &str) -> bool {
    is_loopback_ipv4_literal(address) || address == "::1"
}

pub fn is_local_loopback_host(host: &str) -> bool {
    let normalized = normalize_hostname(host);
    if normalized == "localhost" || normalized == "::1" {
        return true;
    }
    matches!(normalized.parse::<Ipv4Addr>(), Ok(address) if address.octets()[0] == 127)
}

pub fn is_ip_literal(value: &str) -> bool {
    value.parse::<IpAddr>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_bind_addresses() {
        assert_eq!(loopback_bind_address(None).as_deref(), Some("127.0.0.1"));
        assert_eq!(
            loopback_bind_address(Some("LOCALHOST.")).as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            loopback_bind_address(Some("127.0.0.5")).as_deref(),
            Some("127.0.0.5")
        );
        assert_eq!(loopback_bind_address(Some("[::1]")).as_deref(), Some("::1"));
        assert_eq!(loopback_bind_address(Some("")), None);
        assert_eq!(loopback_bind_address(Some("0.0.0.0")), None);
        assert_eq!(loopback_bind_address(Some("127.example.com")), None);
        assert!(is_remote_reachable_host(Some("192.168.1.4")));
        assert!(!is_remote_reachable_host(None));
    }
}
