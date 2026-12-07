//! Route identity, ordering and the rules for routes learned from a server.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use url::Url;

use super::catalog::{
    BearerConnectionProfile, ConnectionCatalogEntry, ConnectionProfile, ConnectionRoute,
    ProfileAuthorization, ProfileNetwork, SshTarget,
};
use super::model::ConnectionTarget;
use crate::hosts::{
    is_local_loopback_host, is_private_network_host, is_shared_address_space_host, is_tailnet_host,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConnectionRouteKind {
    Relay,
    Loopback,
    Lan,
    Tailnet,
    Vpn,
    Public,
    Ssh,
}

impl ConnectionRouteKind {
    fn rank(self) -> u8 {
        match self {
            Self::Loopback => 0,
            Self::Lan => 1,
            Self::Tailnet | Self::Vpn => 2,
            Self::Public => 3,
            Self::Ssh => 4,
            Self::Relay => 5,
        }
    }

    /// A loopback or LAN host answers within a few seconds or is not there.
    pub fn answers_quickly(self) -> bool {
        matches!(self, Self::Loopback | Self::Lan)
    }
}

pub const RELAY_ROUTE_ID: &str = "relay";

pub fn connection_route_id(target: &ConnectionTarget) -> &str {
    match target {
        ConnectionTarget::Primary { .. } => "primary",
        ConnectionTarget::Relay { .. } => RELAY_ROUTE_ID,
        ConnectionTarget::Bearer { connection_id, .. }
        | ConnectionTarget::Ssh { connection_id, .. } => connection_id,
    }
}

impl ConnectionRoute {
    pub fn id(&self) -> &str {
        connection_route_id(&self.target)
    }

    fn bearer(&self) -> Option<&BearerConnectionProfile> {
        self.profile.as_ref().and_then(ConnectionProfile::as_bearer)
    }
}

pub fn connection_routes(entry: &ConnectionCatalogEntry) -> Vec<ConnectionRoute> {
    let mut routes = Vec::with_capacity(1 + entry.alternate_routes.len());
    routes.push(ConnectionRoute {
        target: entry.target.clone(),
        profile: entry.profile.clone(),
    });
    routes.extend(entry.alternate_routes.iter().cloned());
    routes
}

/// Rebuilds the entry around `routes`. Returns `None` for an empty list: a
/// saved environment needs at least one route.
pub fn entry_with_routes(
    entry: &ConnectionCatalogEntry,
    routes: Vec<ConnectionRoute>,
) -> Option<ConnectionCatalogEntry> {
    let mut routes = routes.into_iter();
    let first = routes.next()?;
    Some(ConnectionCatalogEntry {
        target: first.target,
        profile: first.profile,
        alternate_routes: routes.collect(),
        ..entry.clone()
    })
}

/// The entry narrowed to one route.
pub fn route_entry(
    entry: &ConnectionCatalogEntry,
    route: &ConnectionRoute,
) -> ConnectionCatalogEntry {
    ConnectionCatalogEntry {
        target: route.target.clone(),
        profile: route.profile.clone(),
        alternate_routes: Vec::new(),
        ..entry.clone()
    }
}

/// Every route of an environment shows the name its server reports; `None` when all already do.
pub fn routes_with_label(routes: &[ConnectionRoute], label: &str) -> Option<Vec<ConnectionRoute>> {
    if routes.iter().all(|route| route.target.label() == label) {
        return None;
    }
    Some(
        routes
            .iter()
            .map(|route| ConnectionRoute {
                target: route.target.with_label(label),
                profile: route.profile.clone(),
            })
            .collect(),
    )
}

pub fn entry_with_label(entry: &ConnectionCatalogEntry, label: &str) -> ConnectionCatalogEntry {
    routes_with_label(&connection_routes(entry), label)
        .and_then(|routes| entry_with_routes(entry, routes))
        .unwrap_or_else(|| entry.clone())
}

pub fn route_http_base_url(route: &ConnectionRoute) -> Option<&str> {
    if let ConnectionTarget::Primary { http_base_url, .. } = &route.target {
        return Some(http_base_url);
    }
    route.bearer().map(|profile| profile.http_base_url.as_str())
}

fn url_hostname(url: &Url) -> String {
    url.host_str().unwrap_or("").to_string()
}

fn route_hostname(route: &ConnectionRoute) -> Option<String> {
    Url::parse(route_http_base_url(route)?)
        .ok()
        .map(|url| url_hostname(&url))
}

fn direct_address_kind(hostname: &str, tailscale: bool) -> ConnectionRouteKind {
    if is_local_loopback_host(hostname) {
        ConnectionRouteKind::Loopback
    } else if tailscale || is_tailnet_host(hostname) {
        ConnectionRouteKind::Tailnet
    } else if is_shared_address_space_host(hostname) {
        ConnectionRouteKind::Vpn
    } else if is_private_network_host(hostname) {
        ConnectionRouteKind::Lan
    } else {
        ConnectionRouteKind::Public
    }
}

pub fn connection_route_kind(route: &ConnectionRoute) -> ConnectionRouteKind {
    match &route.target {
        ConnectionTarget::Relay { .. } => ConnectionRouteKind::Relay,
        ConnectionTarget::Ssh { .. } => ConnectionRouteKind::Ssh,
        ConnectionTarget::Primary { .. } | ConnectionTarget::Bearer { .. } => {
            let Some(hostname) = route_hostname(route) else {
                return ConnectionRouteKind::Public;
            };
            let tailscale = route
                .bearer()
                .is_some_and(|profile| profile.network == Some(ProfileNetwork::Tailscale));
            direct_address_kind(&hostname, tailscale)
        }
    }
}

/// Whether the route's address reaches the same machine on every network: TLS
/// proves who answers, and loopback cannot move.
pub fn route_keeps_its_host(route: &ConnectionRoute) -> bool {
    route_http_base_url(route).is_some_and(|url| url.starts_with("https:"))
        || connection_route_kind(route) == ConnectionRouteKind::Loopback
}

pub fn is_nearby_address(http_base_url: &str) -> bool {
    Url::parse(http_base_url)
        .map(|url| direct_address_kind(&url_hostname(&url), false).answers_quickly())
        .unwrap_or(false)
}

/// Inserts a route ahead of slower kinds, keeping saved order within a kind.
pub fn insert_route(
    routes: &[ConnectionRoute],
    route: ConnectionRoute,
    ahead_of_same_kind: bool,
) -> Vec<ConnectionRoute> {
    let kind = connection_route_kind(&route);
    let index = routes.iter().position(|existing| {
        let existing_kind = connection_route_kind(existing);
        existing_kind.rank() > kind.rank() || (ahead_of_same_kind && existing_kind == kind)
    });
    let mut next = routes.to_vec();
    match index {
        Some(index) => next.insert(index, route),
        None => next.push(route),
    }
    next
}

pub fn upsert_route(routes: &[ConnectionRoute], route: ConnectionRoute) -> Vec<ConnectionRoute> {
    if routes.iter().any(|existing| existing.id() == route.id()) {
        return routes
            .iter()
            .map(|existing| {
                if existing.id() == route.id() {
                    route.clone()
                } else {
                    existing.clone()
                }
            })
            .collect();
    }
    // A route paired at a new address goes first among its kind so its fresh credential connects.
    insert_route(routes, route, true)
}

pub fn ssh_target_key(target: &SshTarget) -> String {
    serde_json::json!([target.alias, target.hostname, target.username, target.port]).to_string()
}

fn route_address_key(route: &ConnectionRoute) -> Option<String> {
    match route.profile.as_ref()? {
        ConnectionProfile::Bearer(profile) => Some(format!(
            "bearer:{}",
            profile.http_base_url.trim_end_matches('/')
        )),
        ConnectionProfile::Ssh(profile) => Some(format!("ssh:{}", ssh_target_key(&profile.target))),
    }
}

pub fn find_route_to_same_address<'a>(
    routes: &'a [ConnectionRoute],
    route: &ConnectionRoute,
) -> Option<&'a ConnectionRoute> {
    let key = route_address_key(route)?;
    routes
        .iter()
        .find(|existing| route_address_key(existing).as_deref() == Some(key.as_str()))
}

/// The connection's address as shown to the user.
pub fn connection_route_address(route: &ConnectionRoute) -> Option<String> {
    if let ConnectionTarget::Ssh { .. } = route.target {
        return match route.profile.as_ref()? {
            ConnectionProfile::Ssh(profile) => Some(profile.target.alias.clone()),
            ConnectionProfile::Bearer(_) => None,
        };
    }
    route_http_base_url(route).map(str::to_string)
}

pub fn connection_route_label_text(route: &ConnectionRoute) -> String {
    match connection_route_kind(route) {
        ConnectionRouteKind::Relay => "T3 Connect".into(),
        ConnectionRouteKind::Loopback => "This device".into(),
        ConnectionRouteKind::Lan => "LAN".into(),
        ConnectionRouteKind::Tailnet => {
            if route_http_base_url(route).is_some_and(|url| url.starts_with("https:")) {
                "Tailscale HTTPS".into()
            } else {
                "Tailscale".into()
            }
        }
        ConnectionRouteKind::Vpn => "VPN".into(),
        ConnectionRouteKind::Ssh => match route.profile.as_ref() {
            Some(ConnectionProfile::Ssh(profile)) => match &profile.target.username {
                Some(username) if !username.is_empty() => {
                    format!("SSH {username}@{}", profile.target.hostname)
                }
                _ => format!("SSH {}", profile.target.hostname),
            },
            _ => "SSH".into(),
        },
        ConnectionRouteKind::Public => {
            route_hostname(route).unwrap_or_else(|| "Remote link".into())
        }
    }
}

pub fn is_learned(route: &ConnectionRoute) -> bool {
    route.bearer().is_some_and(|profile| profile.learned)
}

pub fn is_relay_learned_route(route: &ConnectionRoute) -> bool {
    route.bearer().is_some_and(|profile| {
        profile.learned && profile.authorization == Some(ProfileAuthorization::T3Connect)
    })
}

/// Learned routes alone must not make relay environments manually retryable.
pub fn has_saved_bearer_route(entry: &ConnectionCatalogEntry) -> bool {
    connection_routes(entry)
        .iter()
        .any(|route| !is_learned(route) && matches!(route.target, ConnectionTarget::Bearer { .. }))
}

pub fn has_relay_route(entry: &ConnectionCatalogEntry) -> bool {
    entry.target.is_relay()
        || entry
            .alternate_routes
            .iter()
            .any(|route| route.target.is_relay())
}

/// The id of the route whose credential a learned route borrows.
pub fn credential_connection_id(connection_id: &str) -> &str {
    match connection_id.find('@') {
        Some(at) if connection_id.starts_with("learned:") => &connection_id[at + 1..],
        _ => connection_id,
    }
}

fn learned_connection_id(environment_id: &str, origin: &str, shared: Option<&str>) -> String {
    match shared {
        None => format!("learned:{environment_id}:{origin}"),
        Some(shared) => format!("learned:{environment_id}:{origin}@{shared}"),
    }
}

// A paired token goes to a plain HTTP address outside the tailnet only when
// it was paired that way.
fn token_allows_plain_http(routes: &[ConnectionRoute], credential_id: &str) -> bool {
    routes
        .iter()
        .find(|route| route.id() == credential_id)
        .is_some_and(|route| {
            route_http_base_url(route).is_some_and(|url| url.starts_with("http:"))
                && matches!(
                    connection_route_kind(route),
                    ConnectionRouteKind::Lan | ConnectionRouteKind::Public
                )
        })
}

/// Whether connecting over `route` would send a paired token over plain HTTP
/// that it wasn't paired over.
pub fn sends_token_in_clear(
    routes: &[ConnectionRoute],
    route: &ConnectionRoute,
    tailscale: Option<bool>,
) -> bool {
    let Some(profile) = route.bearer() else {
        return false;
    };
    if profile.authorization == Some(ProfileAuthorization::T3Connect) {
        return false;
    }
    if tailscale.unwrap_or(profile.network == Some(ProfileNetwork::Tailscale))
        || !profile.http_base_url.starts_with("http:")
    {
        return false;
    }
    let credential_id = credential_connection_id(route.id());
    credential_id != route.id() && !token_allows_plain_http(routes, credential_id)
}

/// Routes a connect may use: none sends a paired token over plain HTTP it wasn't paired over.
pub fn usable_routes(entry: &ConnectionCatalogEntry) -> Vec<ConnectionRoute> {
    let routes = connection_routes(entry);
    routes
        .iter()
        .filter(|route| !sends_token_in_clear(&routes, route, None))
        .cloned()
        .collect()
}

/// An address the server reports it answers on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedEndpoint {
    pub http_base_url: String,
    pub kind: Option<String>,
}

fn with_network(route: &ConnectionRoute, tailscale: bool) -> ConnectionRoute {
    let Some(profile) = route.bearer() else {
        return route.clone();
    };
    if (profile.network == Some(ProfileNetwork::Tailscale)) == tailscale {
        return route.clone();
    }
    ConnectionRoute {
        target: route.target.clone(),
        profile: Some(ConnectionProfile::Bearer(BearerConnectionProfile {
            network: tailscale.then_some(ProfileNetwork::Tailscale),
            ..profile.clone()
        })),
    }
}

fn origin_of(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// Merges the addresses a live server reports into the saved routes. Returns
/// `None` when nothing changes.
pub fn merge_learned_routes(
    entry: &ConnectionCatalogEntry,
    active_route: &ConnectionRoute,
    reported: &[ReportedEndpoint],
    // Plain HTTP routes are unusable from an HTTPS page (mixed content).
    allow_insecure: bool,
) -> Option<Vec<ConnectionRoute>> {
    let saved = connection_routes(entry);
    let authorization = match &active_route.target {
        ConnectionTarget::Relay { .. } => Some(ProfileAuthorization::T3Connect),
        ConnectionTarget::Bearer { .. } => active_route
            .bearer()
            .and_then(|profile| profile.authorization),
        _ => return None,
    };
    let shared_credential = match (&active_route.target, authorization) {
        (ConnectionTarget::Bearer { connection_id, .. }, None) => {
            Some(credential_connection_id(connection_id).to_string())
        }
        _ => None,
    };
    // Keyed by origin in report order.
    let mut reported_urls: Vec<(String, Url)> = Vec::new();
    let mut tailscale_origins = HashSet::new();
    for endpoint in reported {
        let Ok(url) = Url::parse(&endpoint.http_base_url) else {
            continue;
        };
        if url.scheme() != "http" && url.scheme() != "https" {
            continue;
        }
        if url.scheme() == "http" && !allow_insecure {
            continue;
        }
        // A loopback address names whichever device opens it, never the server.
        if is_local_loopback_host(&url_hostname(&url)) {
            continue;
        }
        let origin = origin_of(&url);
        if endpoint.kind.as_deref() == Some("tailnet") {
            tailscale_origins.insert(origin.clone());
        }
        match reported_urls.iter_mut().find(|(known, _)| *known == origin) {
            Some(existing) => existing.1 = url,
            None => reported_urls.push((origin, url)),
        }
    }
    let is_reported = |origin: &str| reported_urls.iter().any(|(known, _)| known == origin);
    let normalized = |url: &str| url.trim_end_matches('/').to_string();
    let mut known: BTreeSet<String> = saved
        .iter()
        .filter(|route| !is_learned(route))
        .filter_map(|route| route_http_base_url(route).map(normalized))
        .collect();
    let mut next = Vec::new();
    for route in &saved {
        let url = route_http_base_url(route).map(normalized);
        if !is_learned(route) {
            next.push(match &url {
                Some(url) if is_reported(url) => {
                    with_network(route, tailscale_origins.contains(url))
                }
                _ => route.clone(),
            });
            continue;
        }
        let Some(url) = url else { continue };
        if !is_reported(&url) || known.contains(&url) {
            continue;
        }
        let tailscale = tailscale_origins.contains(&url);
        if sends_token_in_clear(&saved, route, Some(tailscale)) {
            continue;
        }
        known.insert(url);
        next.push(with_network(route, tailscale));
    }
    let environment_id = entry.target.environment_id();
    for (origin, url) in &reported_urls {
        if known.contains(origin) {
            continue;
        }
        let tailscale = tailscale_origins.contains(origin);
        if url.scheme() == "http" && !tailscale {
            if let Some(shared) = &shared_credential {
                if !token_allows_plain_http(&saved, shared) {
                    continue;
                }
            }
        }
        let connection_id = learned_connection_id(
            environment_id.as_str(),
            origin,
            shared_credential.as_deref(),
        );
        let host = origin.split_once("://").map(|(_, host)| host).unwrap_or("");
        let ws_scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        next = insert_route(
            &next,
            ConnectionRoute {
                target: ConnectionTarget::Bearer {
                    environment_id: environment_id.clone(),
                    label: entry.target.label().to_string(),
                    connection_id: connection_id.clone(),
                },
                profile: Some(ConnectionProfile::Bearer(BearerConnectionProfile {
                    connection_id,
                    environment_id: environment_id.clone(),
                    label: entry.target.label().to_string(),
                    http_base_url: format!("{origin}/"),
                    ws_base_url: format!("{ws_scheme}://{host}/"),
                    learned: true,
                    authorization,
                    network: tailscale.then_some(ProfileNetwork::Tailscale),
                })),
            },
            false,
        );
    }
    let signature = |routes: &[ConnectionRoute]| {
        routes
            .iter()
            .map(|route| {
                format!(
                    "{} {} {:?}",
                    route.id(),
                    route_http_base_url(route).unwrap_or(""),
                    connection_route_kind(route)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    (signature(&saved) != signature(&next)).then_some(next)
}

/// A learned route borrows the credential of the route it was learned over,
/// so it cannot outlive that route.
pub fn routes_after_removing(routes: &[ConnectionRoute], removed_id: &str) -> Vec<ConnectionRoute> {
    let Some(removed_index) = routes.iter().position(|route| route.id() == removed_id) else {
        return routes.to_vec();
    };
    let removed = &routes[removed_index];
    routes
        .iter()
        .enumerate()
        .filter(|(index, route)| {
            if *index == removed_index {
                return false;
            }
            if !is_learned(route) {
                return true;
            }
            if is_relay_learned_route(route) {
                return !removed.target.is_relay();
            }
            credential_connection_id(route.id()) != removed_id
        })
        .map(|(_, route)| route.clone())
        .collect()
}

/// A route is offered for removal only when removing it leaves a route behind.
pub fn can_remove_route(routes: &[ConnectionRoute], route: &ConnectionRoute) -> bool {
    !is_learned(route) && !routes_after_removing(routes, route.id()).is_empty()
}

pub fn removed_with_relay(entry: &ConnectionCatalogEntry) -> bool {
    routes_after_removing(&connection_routes(entry), RELAY_ROUTE_ID).is_empty()
}

/// A dragged route order shows until the saved routes catch up with it;
/// `None` once it is stale.
pub fn pending_route_order<'a>(
    pending: Option<&'a [String]>,
    saved_ids: &[String],
) -> Option<&'a [String]> {
    let pending = pending?;
    if pending.len() != saved_ids.len() {
        return None;
    }
    let saved: BTreeMap<&str, ()> = saved_ids.iter().map(|id| (id.as_str(), ())).collect();
    if !pending.iter().all(|id| saved.contains_key(id.as_str())) {
        return None;
    }
    pending
        .iter()
        .zip(saved_ids)
        .any(|(left, right)| left != right)
        .then_some(pending)
}

/// Merges refused route ids, keeping the known list when nothing changes.
pub fn merge_refused_routes(
    known: &std::sync::Arc<[String]>,
    refused: &[String],
    keep: impl Fn(&str) -> bool,
) -> std::sync::Arc<[String]> {
    let mut next: Vec<String> = known.to_vec();
    for id in refused {
        if keep(id) && !next.contains(id) {
            next.push(id.clone());
        }
    }
    if next.len() == known.len() {
        known.clone()
    } else {
        next.into()
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use t3rs_contracts::EnvironmentId;

    pub fn bearer_route(id: &str, http: &str) -> ConnectionRoute {
        let ws = http.replacen("http", "ws", 1);
        ConnectionRoute {
            target: ConnectionTarget::Bearer {
                environment_id: EnvironmentId::new("env"),
                label: "Box".into(),
                connection_id: id.into(),
            },
            profile: Some(ConnectionProfile::Bearer(BearerConnectionProfile {
                connection_id: id.into(),
                environment_id: EnvironmentId::new("env"),
                label: "Box".into(),
                http_base_url: http.into(),
                ws_base_url: ws,
                learned: false,
                authorization: None,
                network: None,
            })),
        }
    }

    pub fn relay_route() -> ConnectionRoute {
        ConnectionRoute {
            target: ConnectionTarget::Relay {
                environment_id: EnvironmentId::new("env"),
                label: "Box".into(),
            },
            profile: None,
        }
    }

    pub fn entry(routes: Vec<ConnectionRoute>) -> ConnectionCatalogEntry {
        let first = routes[0].clone();
        entry_with_routes(
            &ConnectionCatalogEntry::new(first.target, first.profile),
            routes,
        )
        .unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn endpoint(url: &str, kind: Option<&str>) -> ReportedEndpoint {
        ReportedEndpoint {
            http_base_url: url.into(),
            kind: kind.map(str::to_string),
        }
    }

    #[test]
    fn classifies_route_kinds() {
        let kind = |url: &str| connection_route_kind(&bearer_route("a", url));
        assert_eq!(
            kind("http://127.0.0.1:3000/"),
            ConnectionRouteKind::Loopback
        );
        assert_eq!(kind("http://192.168.1.5:3000/"), ConnectionRouteKind::Lan);
        assert_eq!(
            kind("https://box.tail1.ts.net/"),
            ConnectionRouteKind::Tailnet
        );
        assert_eq!(kind("http://100.90.1.1:3000/"), ConnectionRouteKind::Vpn);
        assert_eq!(kind("https://example.com/"), ConnectionRouteKind::Public);
        assert_eq!(kind("not a url"), ConnectionRouteKind::Public);
        assert_eq!(
            connection_route_kind(&relay_route()),
            ConnectionRouteKind::Relay
        );
    }

    #[test]
    fn inserts_by_kind_rank() {
        let routes = vec![
            bearer_route("lan", "http://192.168.1.5:3000/"),
            relay_route(),
        ];
        let public = insert_route(&routes, bearer_route("pub", "https://example.com/"), false);
        assert_eq!(
            public.iter().map(ConnectionRoute::id).collect::<Vec<_>>(),
            ["lan", "pub", "relay"]
        );
        let behind = insert_route(
            &routes,
            bearer_route("lan2", "http://192.168.1.6:3000/"),
            false,
        );
        assert_eq!(
            behind.iter().map(ConnectionRoute::id).collect::<Vec<_>>(),
            ["lan", "lan2", "relay"]
        );
        let ahead = upsert_route(&routes, bearer_route("lan2", "http://192.168.1.6:3000/"));
        assert_eq!(
            ahead.iter().map(ConnectionRoute::id).collect::<Vec<_>>(),
            ["lan2", "lan", "relay"]
        );
        let replaced = upsert_route(&routes, bearer_route("lan", "http://192.168.1.9:3000/"));
        assert_eq!(replaced.len(), 2);
        assert_eq!(
            route_http_base_url(&replaced[0]),
            Some("http://192.168.1.9:3000/")
        );
    }

    #[test]
    fn learns_relay_routes_and_skips_loopback() {
        let saved = entry(vec![relay_route()]);
        let next = merge_learned_routes(
            &saved,
            &relay_route(),
            &[
                endpoint("http://192.168.1.5:3773", Some("lan")),
                endpoint("http://127.0.0.1:3773", None),
                endpoint("http://100.80.1.2:3773", Some("tailnet")),
                endpoint("ftp://example.com", None),
            ],
            true,
        )
        .unwrap();
        assert_eq!(
            next.iter().map(ConnectionRoute::id).collect::<Vec<_>>(),
            [
                "learned:env:http://192.168.1.5:3773",
                "learned:env:http://100.80.1.2:3773",
                "relay"
            ]
        );
        let lan = next[0].bearer().unwrap();
        assert!(lan.learned);
        assert_eq!(lan.authorization, Some(ProfileAuthorization::T3Connect));
        assert_eq!(lan.http_base_url, "http://192.168.1.5:3773/");
        assert_eq!(lan.ws_base_url, "ws://192.168.1.5:3773/");
        assert_eq!(
            next[1].bearer().unwrap().network,
            Some(ProfileNetwork::Tailscale)
        );
        assert_eq!(
            connection_route_kind(&next[1]),
            ConnectionRouteKind::Tailnet
        );

        // The same report again changes nothing.
        let learned = entry(next.clone());
        assert!(merge_learned_routes(
            &learned,
            &relay_route(),
            &[
                endpoint("http://192.168.1.5:3773", Some("lan")),
                endpoint("http://100.80.1.2:3773", Some("tailnet")),
            ],
            true
        )
        .is_none());
        // A route no longer reported is forgotten.
        let pruned = merge_learned_routes(
            &learned,
            &relay_route(),
            &[endpoint("http://192.168.1.5:3773", Some("lan"))],
            true,
        )
        .unwrap();
        assert_eq!(pruned.len(), 2);
    }

    #[test]
    fn insecure_reports_are_dropped_on_secure_pages() {
        let saved = entry(vec![relay_route()]);
        assert!(merge_learned_routes(
            &saved,
            &relay_route(),
            &[endpoint("http://192.168.1.5:3773", None)],
            false
        )
        .is_none());
    }

    #[test]
    fn paired_token_keeps_to_its_transport() {
        // Paired over HTTPS: a plain LAN address must not receive the token.
        let https = bearer_route("paired", "https://box.example.com/");
        let saved = entry(vec![https.clone()]);
        assert!(merge_learned_routes(
            &saved,
            &https,
            &[endpoint("http://192.168.1.5:3773", None)],
            true
        )
        .is_none());
        // A tailnet address and an HTTPS address are fine.
        let next = merge_learned_routes(
            &saved,
            &https,
            &[
                endpoint("http://100.80.1.2:3773", Some("tailnet")),
                endpoint("https://alt.example.com", None),
            ],
            true,
        )
        .unwrap();
        assert_eq!(next.len(), 3);
        assert!(next
            .iter()
            .any(|route| route.id() == "learned:env:http://100.80.1.2:3773@paired"));

        // Paired over plain LAN HTTP: other plain addresses may borrow it.
        let lan = bearer_route("paired", "http://192.168.1.5:3773/");
        let saved = entry(vec![lan.clone()]);
        let next = merge_learned_routes(
            &saved,
            &lan,
            &[endpoint("http://192.168.1.9:3773", None)],
            true,
        )
        .unwrap();
        assert_eq!(next.len(), 2);
    }

    #[test]
    fn unusable_routes_are_filtered() {
        let https = bearer_route("paired", "https://box.example.com/");
        let mut borrowed = bearer_route(
            "learned:env:http://192.168.1.5:3773@paired",
            "http://192.168.1.5:3773/",
        );
        if let Some(ConnectionProfile::Bearer(profile)) = &mut borrowed.profile {
            profile.learned = true;
        }
        let saved = entry(vec![borrowed.clone(), https.clone()]);
        assert!(sends_token_in_clear(
            &connection_routes(&saved),
            &borrowed,
            None
        ));
        assert_eq!(usable_routes(&saved), vec![https]);
        assert_eq!(credential_connection_id(borrowed.id()), "paired");
        assert_eq!(credential_connection_id("plain@id"), "plain@id");
    }

    #[test]
    fn removing_a_route_removes_what_borrowed_from_it() {
        let paired = bearer_route("paired", "https://box.example.com/");
        let mut borrowed = bearer_route(
            "learned:env:https://alt.example.com@paired",
            "https://alt.example.com/",
        );
        let mut relay_learned = bearer_route(
            "learned:env:https://r.example.com",
            "https://r.example.com/",
        );
        for route in [&mut borrowed, &mut relay_learned] {
            if let Some(ConnectionProfile::Bearer(profile)) = &mut route.profile {
                profile.learned = true;
            }
        }
        if let Some(ConnectionProfile::Bearer(profile)) = &mut relay_learned.profile {
            profile.authorization = Some(ProfileAuthorization::T3Connect);
        }
        let routes = vec![
            paired.clone(),
            borrowed.clone(),
            relay_learned.clone(),
            relay_route(),
        ];
        let without_paired = routes_after_removing(&routes, "paired");
        assert_eq!(
            without_paired
                .iter()
                .map(ConnectionRoute::id)
                .collect::<Vec<_>>(),
            ["learned:env:https://r.example.com", "relay"]
        );
        let without_relay = routes_after_removing(&routes, RELAY_ROUTE_ID);
        assert_eq!(without_relay.len(), 2);
        assert!(can_remove_route(&routes, &paired));
        assert!(!can_remove_route(&routes, &borrowed));
        assert!(!can_remove_route(&[paired.clone()], &paired));
        assert!(removed_with_relay(&entry(vec![
            relay_route(),
            relay_learned
        ])));
    }

    #[test]
    fn pending_order_goes_stale() {
        let ids = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let pending = ids(&["b", "a"]);
        assert!(pending_route_order(Some(&pending), &ids(&["a", "b"])).is_some());
        assert!(pending_route_order(Some(&pending), &ids(&["b", "a"])).is_none());
        assert!(pending_route_order(Some(&pending), &ids(&["a", "c"])).is_none());
        assert!(pending_route_order(Some(&pending), &ids(&["a"])).is_none());
        assert!(pending_route_order(None, &ids(&["a"])).is_none());
    }

    #[test]
    fn labels_follow_the_server() {
        let saved = entry(vec![
            bearer_route("a", "https://a.example.com/"),
            relay_route(),
        ]);
        assert_eq!(entry_with_label(&saved, "Box"), saved);
        let renamed = entry_with_label(&saved, "Studio");
        assert!(connection_routes(&renamed)
            .iter()
            .all(|route| route.target.label() == "Studio"));
    }
}
