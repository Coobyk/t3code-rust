//! Classifies hostnames by the network they are reachable on.

pub fn normalize_hostname(host: &str) -> String {
    let lower = host.to_lowercase();
    let lower = lower.strip_prefix('[').unwrap_or(&lower);
    let lower = lower.strip_suffix(']').unwrap_or(lower);
    lower.trim_end_matches('.').to_string()
}

fn parse_ipv4(host: &str) -> Option<[u8; 4]> {
    let normalized = normalize_hostname(host);
    let mut parts = [0u8; 4];
    let mut count = 0;
    for part in normalized.split('.') {
        if count == 4 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts[count] = part.parse::<u16>().ok().filter(|v| *v <= 255)? as u8;
        count += 1;
    }
    (count == 4).then_some(parts)
}

fn is_hextet(part: &str) -> bool {
    (1..=4).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_ipv4_mapped_ipv6(host: &str) -> Option<[u8; 4]> {
    let normalized = normalize_hostname(host);
    let suffix = normalized.strip_prefix("::ffff:")?;
    if let Some(dotted) = parse_ipv4(suffix) {
        return Some(dotted);
    }
    let hextets: Vec<&str> = suffix.split(':').collect();
    if hextets.len() != 2 || !hextets.iter().all(|part| is_hextet(part)) {
        return None;
    }
    let high = u16::from_str_radix(hextets[0], 16).ok()?;
    let low = u16::from_str_radix(hextets[1], 16).ok()?;
    Some([(high >> 8) as u8, high as u8, (low >> 8) as u8, low as u8])
}

fn parse_ipv6(host: &str) -> Option<[u16; 8]> {
    let normalized = normalize_hostname(host);
    if !normalized.contains(':') {
        return None;
    }
    let halves: Vec<&str> = normalized.split("::").collect();
    if halves.len() > 2 {
        return None;
    }
    let split = |half: &str| -> Vec<String> {
        if half.is_empty() {
            Vec::new()
        } else {
            half.split(':').map(str::to_string).collect()
        }
    };
    let head = split(halves[0]);
    let tail = halves.get(1).map(|half| split(half)).unwrap_or_default();
    if !head.iter().chain(tail.iter()).all(|part| is_hextet(part)) {
        return None;
    }
    let present = head.len() + tail.len();
    if present > 8 || (halves.len() == 1 && present != 8) || (halves.len() == 2 && present > 7) {
        return None;
    }
    let mut out = [0u16; 8];
    for (index, part) in head.iter().enumerate() {
        out[index] = u16::from_str_radix(part, 16).ok()?;
    }
    for (index, part) in tail.iter().enumerate() {
        out[8 - tail.len() + index] = u16::from_str_radix(part, 16).ok()?;
    }
    Some(out)
}

fn ipv6_prefix_matches(address: &[u16; 8], prefix: &[u16; 8], prefix_length: usize) -> bool {
    let full = prefix_length / 16;
    if address[..full] != prefix[..full] {
        return false;
    }
    let remaining = prefix_length % 16;
    if remaining == 0 {
        return true;
    }
    let mask = (0xffffu32 << (16 - remaining)) as u16;
    address[full] & mask == prefix[full] & mask
}

fn is_private_ipv4(parts: [u8; 4]) -> bool {
    parts[0] == 0
        || parts[0] == 10
        || parts[0] == 127
        || (parts[0] == 100 && (64..=127).contains(&parts[1]))
        || (parts[0] == 172 && (16..=31).contains(&parts[1]))
        || (parts[0] == 192 && parts[1] == 168)
        || (parts[0] == 169 && parts[1] == 254)
        || (parts[0] == 198 && (18..=19).contains(&parts[1]))
}

pub fn is_local_loopback_host(host: &str) -> bool {
    let normalized = normalize_hostname(host);
    if normalized == "localhost" || normalized == "::1" {
        return true;
    }
    parse_ipv4(&normalized).is_some_and(|parts| parts[0] == 127)
}

/// MagicDNS or fd7a:115c:a1e0::/48 identifies Tailscale; shared 100.64.0.0/10 addresses alone do not.
pub fn is_tailnet_host(host: &str) -> bool {
    let normalized = normalize_hostname(host);
    if normalized.ends_with(".ts.net") {
        return true;
    }
    parse_ipv6(&normalized).is_some_and(|address| {
        ipv6_prefix_matches(&address, &[0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 0], 48)
    })
}

pub fn is_shared_address_space_host(host: &str) -> bool {
    parse_ipv4(host).is_some_and(|parts| parts[0] == 100 && (64..=127).contains(&parts[1]))
}

pub fn is_private_network_host(host: &str) -> bool {
    let normalized = normalize_hostname(host);
    if normalized == "::"
        || is_local_loopback_host(&normalized)
        || normalized.ends_with(".localhost")
        || normalized.ends_with(".local")
        || normalized == "home.arpa"
        || normalized.ends_with(".home.arpa")
        || (!normalized.contains('.') && !normalized.contains(':'))
        || normalized.ends_with(".ts.net")
    {
        return true;
    }
    if let Some(parts) = parse_ipv4(&normalized).or_else(|| parse_ipv4_mapped_ipv6(&normalized)) {
        return is_private_ipv4(parts);
    }
    let first = normalized.split(':').next().unwrap_or("");
    if !normalized.contains(':') || !is_hextet(first) {
        return false;
    }
    u16::from_str_radix(first, 16)
        .is_ok_and(|hextet| hextet & 0xfe00 == 0xfc00 || hextet & 0xffc0 == 0xfe80)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_loopback() {
        for host in ["localhost", "LOCALHOST.", "127.0.0.1", "127.9.9.9", "[::1]"] {
            assert!(is_local_loopback_host(host), "{host}");
        }
        assert!(!is_local_loopback_host("128.0.0.1"));
        assert!(!is_local_loopback_host("example.com"));
    }

    #[test]
    fn classifies_tailnet_and_shared_space() {
        assert!(is_tailnet_host("box.tail1234.ts.net"));
        assert!(is_tailnet_host("fd7a:115c:a1e0::1"));
        assert!(!is_tailnet_host("fd7b:115c:a1e0::1"));
        assert!(!is_tailnet_host("100.100.1.1"));
        assert!(is_shared_address_space_host("100.64.0.1"));
        assert!(!is_shared_address_space_host("100.128.0.1"));
    }

    #[test]
    fn classifies_private_networks() {
        for host in [
            "10.0.0.2",
            "192.168.1.4",
            "172.16.0.1",
            "169.254.1.1",
            "mybox",
            "mybox.local",
            "a.home.arpa",
            "::ffff:10.0.0.1",
            "::ffff:c0a8:0101",
            "fc00::1",
            "fe80::1",
        ] {
            assert!(is_private_network_host(host), "{host}");
        }
        for host in [
            "8.8.8.8",
            "example.com",
            "172.32.0.1",
            "2001:db8::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_private_network_host(host), "{host}");
        }
    }
}
