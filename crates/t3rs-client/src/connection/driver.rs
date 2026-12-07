//! Connects an environment over its saved routes.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::{select_all, BoxFuture, Shared};
use futures::FutureExt;
use tokio::task::AbortHandle;

use super::catalog::{ConnectionCatalogEntry, ConnectionRoute};
use super::model::{
    ConnectionAttemptError, ConnectionBlockedReason, ConnectionHop, ConnectionTransientReason,
    PreparedConnection,
};
use super::routes::{
    connection_routes, route_entry, route_http_base_url, route_keeps_its_host,
    sends_token_in_clear, usable_routes,
};

/// What the supervisor needs from a live session.
#[async_trait]
pub trait SupervisedSession: Send + Sync + 'static {
    /// Resolves once the first server configuration snapshot arrived.
    async fn ready(&self) -> Result<(), ConnectionAttemptError>;
    /// Asks the server to answer over the live socket.
    async fn probe(&self) -> Result<(), ConnectionAttemptError>;
    /// Frames received so far: proof the socket is alive that needs no reply.
    fn inbound_frames(&self) -> u64;
    /// Whether a request went out after the last frame came in.
    fn awaiting_reply(&self) -> bool;
    /// Resolves with the failure that ended the session.
    async fn closed(&self) -> ConnectionAttemptError;
    /// Closes the socket. Idempotent.
    fn close(&self);
}

pub enum ConnectionDriverProgress<S> {
    Preparing,
    Opening {
        prepared: PreparedConnection,
    },
    Synchronizing {
        prepared: PreparedConnection,
        session: Arc<S>,
    },
}

pub struct RouteConnection<S> {
    pub prepared: PreparedConnection,
    pub session: Arc<S>,
}

pub struct EnvironmentConnectionLease<S> {
    pub prepared: PreparedConnection,
    pub session: Arc<S>,
    /// Saved routes whose host refused this device's credential before another route connected.
    pub refused_route_ids: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteCheck {
    Answered,
    Silent,
    Unchecked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutePreflight {
    Ready,
    /// The host refused this device's credential.
    Refused,
    /// The route answered its check but could not be prepared.
    Unprepared,
    Silent,
    Unchecked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RouteOrder {
    /// Direct routes share one head start; the first to answer connects.
    #[default]
    Responsive,
    /// Waits for each route's check in saved order.
    Saved,
}

pub const ROUTE_CHECK_TIMEOUT: Duration = Duration::from_millis(2_500);
// Preferred direct routes share one head start, so a relay connection does not
// wait the full probe timeout for a LAN the device has already left.
pub const ROUTE_CHECK_HEAD_START: Duration = Duration::from_millis(500);

pub type ProgressReporter<S> = Arc<dyn Fn(ConnectionDriverProgress<S>) + Send + Sync>;

#[async_trait]
pub trait ConnectionDriver: Send + Sync + 'static {
    type Session: SupervisedSession;

    async fn connect(
        &self,
        entry: ConnectionCatalogEntry,
        report_progress: ProgressReporter<Self::Session>,
    ) -> Result<EnvironmentConnectionLease<Self::Session>, ConnectionAttemptError>;

    async fn preflight(
        &self,
        entry: &ConnectionCatalogEntry,
        route: &ConnectionRoute,
    ) -> RoutePreflight;

    /// Asks the host behind a live session to answer a fresh request on the session's own origin.
    async fn check_host(&self, prepared: &PreparedConnection) -> RouteCheck;
}

struct AbortOnDrop(AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct RouteFailures {
    transient: Option<ConnectionAttemptError>,
    // Kept when `transient` is set aside, so a relay refusal never ends retries.
    first_transient: Option<ConnectionAttemptError>,
    blocked: Option<ConnectionAttemptError>,
    relay_refused: Option<ConnectionAttemptError>,
    refused_route_ids: Vec<String>,
}

impl RouteFailures {
    fn record(&mut self, route: &ConnectionRoute, failure: &ConnectionAttemptError) {
        if !failure.is_blocked() {
            self.transient.get_or_insert_with(|| failure.clone());
            self.first_transient.get_or_insert_with(|| failure.clone());
        } else if matches!(
            failure.hop(),
            Some(ConnectionHop::Relay | ConnectionHop::Tunnel)
        ) {
            // A T3 Connect refusal cannot explain why a direct route failed.
            self.relay_refused.get_or_insert_with(|| failure.clone());
        } else {
            self.blocked.get_or_insert_with(|| failure.clone());
        }
        if failure.is_host_credential_refusal() {
            self.refused_route_ids.push(route.id().to_string());
        }
    }
}

fn is_unsupported(failure: &ConnectionAttemptError) -> bool {
    failure.blocked_reason() == Some(ConnectionBlockedReason::Unsupported)
}

/// Tries the entry's usable routes: routes that answer their check connect
/// first in saved order, silent ones last. `connect_route` owns the cleanup
/// of a session it fails to finish.
pub async fn connect_over_routes<S, Check, Connect, ConnectFut>(
    entry: &ConnectionCatalogEntry,
    check_route: Check,
    connect_route: Connect,
    route_order: RouteOrder,
) -> Result<EnvironmentConnectionLease<S>, ConnectionAttemptError>
where
    Check: Fn(&ConnectionRoute) -> BoxFuture<'static, RouteCheck>,
    Connect: Fn(ConnectionRoute) -> ConnectFut,
    ConnectFut: Future<Output = Result<RouteConnection<S>, ConnectionAttemptError>>,
{
    let routes = usable_routes(entry);
    let mut failures = RouteFailures {
        transient: None,
        first_transient: None,
        blocked: None,
        relay_refused: None,
        refused_route_ids: Vec::new(),
    };
    macro_rules! attempt {
        ($route:expr) => {{
            let route: &ConnectionRoute = $route;
            match connect_route(route.clone()).await {
                Ok(connection) => {
                    return Ok(EnvironmentConnectionLease {
                        prepared: connection.prepared,
                        session: connection.session,
                        refused_route_ids: failures.refused_route_ids,
                    })
                }
                Err(failure) => {
                    failures.record(route, &failure);
                    failure
                }
            }
        }};
    }

    if routes.len() == 1 {
        return Err(attempt!(&routes[0]));
    }
    // Checks run concurrently from the start; each result can be read more than once.
    let mut running = Vec::with_capacity(routes.len());
    let checks: Vec<Shared<BoxFuture<'static, RouteCheck>>> = routes
        .iter()
        .map(|route| {
            let handle = tokio::spawn(check_route(route));
            running.push(AbortOnDrop(handle.abort_handle()));
            // A check that panicked says nothing about the route.
            let joined: BoxFuture<'static, RouteCheck> =
                Box::pin(async move { handle.await.unwrap_or(RouteCheck::Silent) });
            joined.shared()
        })
        .collect();
    let head_start = tokio::time::sleep(ROUTE_CHECK_HEAD_START);
    tokio::pin!(head_start);
    let mut silent: Vec<usize> = Vec::new();
    let mut still_silent: Vec<usize> = Vec::new();
    for index in 0..routes.len() {
        let check = match route_order {
            RouteOrder::Saved => checks[index].clone().await,
            RouteOrder::Responsive => tokio::select! {
                biased;
                check = checks[index].clone() => check,
                _ = &mut head_start => RouteCheck::Silent,
            },
        };
        if check == RouteCheck::Silent {
            match route_order {
                RouteOrder::Saved => still_silent.push(index),
                RouteOrder::Responsive => silent.push(index),
            }
            continue;
        }
        let failure = attempt!(&routes[index]);
        // An incompatible server is the same server on every route.
        if is_unsupported(&failure) {
            return Err(failure);
        }
    }
    while !silent.is_empty() {
        let (check, position, _) =
            select_all(silent.iter().map(|index| checks[*index].clone())).await;
        let index = silent.remove(position);
        if check == RouteCheck::Silent {
            still_silent.push(index);
            continue;
        }
        let failure = attempt!(&routes[index]);
        if is_unsupported(&failure) {
            return Err(failure);
        }
    }
    still_silent.sort_unstable();
    for index in still_silent {
        // A route still silent after its whole check can hold the attempt open
        // far longer than the check did. Once another route failed in a way
        // that retries, the retry reaches it sooner than waiting here would.
        if failures.transient.is_some() {
            break;
        }
        let failure = attempt!(&routes[index]);
        if is_unsupported(&failure) {
            return Err(failure);
        }
        // A route that never answered cannot explain why a host that answered refused.
        if failures.blocked.is_some() || failures.relay_refused.is_some() {
            failures.transient = None;
        }
    }
    Err(failures
        .transient
        .or(failures.blocked)
        .or(failures.first_transient)
        .or(failures.relay_refused)
        .unwrap_or_else(|| {
            ConnectionAttemptError::transient(
                ConnectionTransientReason::EndpointUnavailable,
                format!(
                    "{} did not answer on any saved route.",
                    entry.target.label()
                ),
            )
        }))
}

/// A route that answers its check is ready once it can also be prepared.
pub async fn preflight_route<P>(check: RouteCheck, prepare: P) -> RoutePreflight
where
    P: Future<Output = Result<(), ConnectionAttemptError>>,
{
    match check {
        RouteCheck::Silent => RoutePreflight::Silent,
        RouteCheck::Unchecked => RoutePreflight::Unchecked,
        RouteCheck::Answered => match prepare.await {
            Ok(()) => RoutePreflight::Ready,
            Err(error) if error.is_host_credential_refusal() => RoutePreflight::Refused,
            Err(_) => RoutePreflight::Unprepared,
        },
    }
}

/// Authorizes a route: reads credentials, checks the host's identity and
/// protocol compatibility, and builds the socket URL.
#[async_trait]
pub trait ConnectionResolver: Send + Sync + 'static {
    async fn prepare(
        &self,
        entry: &ConnectionCatalogEntry,
    ) -> Result<PreparedConnection, ConnectionAttemptError>;
}

#[async_trait]
pub trait SessionFactory: Send + Sync + 'static {
    type Session: SupervisedSession;

    async fn connect(
        &self,
        prepared: &PreparedConnection,
    ) -> Result<Arc<Self::Session>, ConnectionAttemptError>;
}

/// Reads a host's public descriptor. It sends no credential, so a saved LAN
/// address on a different network learns nothing.
#[async_trait]
pub trait HostChecker: Send + Sync + 'static {
    /// The environment id that answers at `http_base_url`, or `None` when nothing answers in time.
    async fn environment_at(
        &self,
        http_base_url: &str,
        timeout: Duration,
        keeps_its_host: bool,
    ) -> Option<String>;
}

/// The driver used outside tests: resolver, session factory and host checks.
pub struct StandardConnectionDriver<R, F, H> {
    resolver: Arc<R>,
    sessions: Arc<F>,
    hosts: Arc<H>,
    route_order: RouteOrder,
}

impl<R, F, H> StandardConnectionDriver<R, F, H>
where
    R: ConnectionResolver,
    F: SessionFactory,
    H: HostChecker,
{
    pub fn new(resolver: Arc<R>, sessions: Arc<F>, hosts: Arc<H>, route_order: RouteOrder) -> Self {
        Self {
            resolver,
            sessions,
            hosts,
            route_order,
        }
    }

    async fn check_descriptor(
        hosts: &H,
        http_base_url: &str,
        environment_id: &str,
        keeps_its_host: bool,
    ) -> RouteCheck {
        match hosts
            .environment_at(http_base_url, ROUTE_CHECK_TIMEOUT, keeps_its_host)
            .await
        {
            Some(actual) if actual == environment_id => RouteCheck::Answered,
            _ => RouteCheck::Silent,
        }
    }

    fn check_route(
        &self,
        entry: &ConnectionCatalogEntry,
        route: &ConnectionRoute,
    ) -> BoxFuture<'static, RouteCheck> {
        let Some(http_base_url) = route_http_base_url(route).map(str::to_string) else {
            return Box::pin(async { RouteCheck::Unchecked });
        };
        let hosts = self.hosts.clone();
        let environment_id = entry.target.environment_id().to_string();
        let keeps_its_host = route_keeps_its_host(route);
        Box::pin(async move {
            Self::check_descriptor(&hosts, &http_base_url, &environment_id, keeps_its_host).await
        })
    }
}

#[async_trait]
impl<R, F, H> ConnectionDriver for StandardConnectionDriver<R, F, H>
where
    R: ConnectionResolver,
    F: SessionFactory,
    H: HostChecker,
{
    type Session = F::Session;

    async fn connect(
        &self,
        entry: ConnectionCatalogEntry,
        report_progress: ProgressReporter<F::Session>,
    ) -> Result<EnvironmentConnectionLease<F::Session>, ConnectionAttemptError> {
        report_progress(ConnectionDriverProgress::Preparing);
        connect_over_routes(
            &entry,
            |route| self.check_route(&entry, route),
            |route| {
                let report_progress = report_progress.clone();
                let entry = &entry;
                async move {
                    report_progress(ConnectionDriverProgress::Preparing);
                    let prepared = self.resolver.prepare(&route_entry(entry, &route)).await?;
                    report_progress(ConnectionDriverProgress::Opening {
                        prepared: prepared.clone(),
                    });
                    let session = self.sessions.connect(&prepared).await?;
                    // Dropping this future mid-sync must not leave the socket open.
                    let guard = CloseOnDrop(Some(session.clone()));
                    report_progress(ConnectionDriverProgress::Synchronizing {
                        prepared: prepared.clone(),
                        session: session.clone(),
                    });
                    session.ready().await?;
                    guard.disarm();
                    Ok(RouteConnection { prepared, session })
                }
            },
            self.route_order,
        )
        .await
    }

    async fn preflight(
        &self,
        entry: &ConnectionCatalogEntry,
        route: &ConnectionRoute,
    ) -> RoutePreflight {
        let check = if sends_token_in_clear(&connection_routes(entry), route, None) {
            RouteCheck::Silent
        } else {
            self.check_route(entry, route).await
        };
        preflight_route(check, async {
            self.resolver
                .prepare(&route_entry(entry, route))
                .await
                .map(|_| ())
        })
        .await
    }

    async fn check_host(&self, prepared: &PreparedConnection) -> RouteCheck {
        Self::check_descriptor(
            &self.hosts,
            &prepared.http_base_url,
            prepared.environment_id.as_str(),
            prepared.http_base_url.starts_with("https:"),
        )
        .await
    }
}

struct CloseOnDrop<S: SupervisedSession>(Option<Arc<S>>);

impl<S: SupervisedSession> CloseOnDrop<S> {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl<S: SupervisedSession> Drop for CloseOnDrop<S> {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::routes::test_support::{bearer_route, entry, relay_route};
    use std::sync::Mutex;

    struct NoSession;

    #[async_trait]
    impl SupervisedSession for NoSession {
        async fn ready(&self) -> Result<(), ConnectionAttemptError> {
            Ok(())
        }
        async fn probe(&self) -> Result<(), ConnectionAttemptError> {
            Ok(())
        }
        fn inbound_frames(&self) -> u64 {
            0
        }
        fn awaiting_reply(&self) -> bool {
            false
        }
        async fn closed(&self) -> ConnectionAttemptError {
            std::future::pending().await
        }
        fn close(&self) {}
    }

    fn prepared(route: &ConnectionRoute) -> PreparedConnection {
        PreparedConnection {
            environment_id: route.target.environment_id().clone(),
            label: route.target.label().to_string(),
            http_base_url: String::new(),
            socket_url: String::new(),
            socket_headers: Default::default(),
            target: route.target.clone(),
            descriptor: None,
        }
    }

    type Outcome = Result<(), ConnectionAttemptError>;

    async fn run(
        routes: Vec<ConnectionRoute>,
        checks: Vec<(&'static str, RouteCheck, u64)>,
        outcomes: Vec<(&'static str, Outcome)>,
        order: RouteOrder,
    ) -> (
        Result<(String, Vec<String>), ConnectionAttemptError>,
        Vec<String>,
    ) {
        let tried = Arc::new(Mutex::new(Vec::new()));
        let saved = entry(routes);
        let result = connect_over_routes(
            &saved,
            |route| {
                let (_, check, delay) = *checks.iter().find(|(id, ..)| *id == route.id()).unwrap();
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    check
                })
            },
            |route| {
                let tried = tried.clone();
                let outcome = outcomes
                    .iter()
                    .find(|(id, _)| *id == route.id())
                    .map(|(_, outcome)| outcome.clone())
                    .unwrap();
                async move {
                    tried.lock().unwrap().push(route.id().to_string());
                    outcome.map(|()| RouteConnection {
                        prepared: prepared(&route),
                        session: Arc::new(NoSession),
                    })
                }
            },
            order,
        )
        .await
        .map(|lease| {
            (
                crate::connection::routes::connection_route_id(&lease.prepared.target).to_string(),
                lease.refused_route_ids,
            )
        });
        let tried = tried.lock().unwrap().clone();
        (result, tried)
    }

    fn transient(detail: &str) -> ConnectionAttemptError {
        ConnectionAttemptError::transient(ConnectionTransientReason::Transport, detail)
    }

    fn refused() -> ConnectionAttemptError {
        ConnectionAttemptError::blocked(ConnectionBlockedReason::Authentication, "refused")
            .at(ConnectionHop::Server, None)
    }

    fn lan() -> ConnectionRoute {
        bearer_route("lan", "http://192.168.1.5:3000/")
    }

    #[tokio::test(start_paused = true)]
    async fn single_route_skips_checks() {
        let (result, tried) = run(
            vec![lan()],
            vec![],
            vec![("lan", Err(transient("down")))],
            RouteOrder::Responsive,
        )
        .await;
        assert_eq!(result.unwrap_err(), transient("down"));
        assert_eq!(tried, ["lan"]);
    }

    #[tokio::test(start_paused = true)]
    async fn answering_route_connects_in_saved_order() {
        let (result, tried) = run(
            vec![lan(), relay_route()],
            vec![
                ("lan", RouteCheck::Answered, 100),
                ("relay", RouteCheck::Unchecked, 0),
            ],
            vec![("lan", Ok(())), ("relay", Ok(()))],
            RouteOrder::Responsive,
        )
        .await;
        assert_eq!(result.unwrap().0, "lan");
        assert_eq!(tried, ["lan"]);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_direct_route_loses_its_head_start_to_relay() {
        let (result, tried) = run(
            vec![lan(), relay_route()],
            vec![
                ("lan", RouteCheck::Answered, 2_000),
                ("relay", RouteCheck::Unchecked, 0),
            ],
            vec![("lan", Ok(())), ("relay", Ok(()))],
            RouteOrder::Responsive,
        )
        .await;
        assert_eq!(result.unwrap().0, "relay");
        assert_eq!(tried, ["relay"]);
    }

    #[tokio::test(start_paused = true)]
    async fn saved_order_waits_for_each_check() {
        let (result, tried) = run(
            vec![lan(), relay_route()],
            vec![
                ("lan", RouteCheck::Answered, 2_000),
                ("relay", RouteCheck::Unchecked, 0),
            ],
            vec![("lan", Ok(())), ("relay", Ok(()))],
            RouteOrder::Saved,
        )
        .await;
        assert_eq!(result.unwrap().0, "lan");
        assert_eq!(tried, ["lan"]);
    }

    #[tokio::test(start_paused = true)]
    async fn late_answer_is_tried_after_relay_fails() {
        let (result, tried) = run(
            vec![lan(), relay_route()],
            vec![
                ("lan", RouteCheck::Answered, 2_000),
                ("relay", RouteCheck::Unchecked, 0),
            ],
            vec![("lan", Ok(())), ("relay", Err(transient("relay down")))],
            RouteOrder::Responsive,
        )
        .await;
        assert_eq!(result.unwrap().0, "lan");
        assert_eq!(tried, ["relay", "lan"]);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_route_is_skipped_once_another_failure_retries() {
        let (result, tried) = run(
            vec![lan(), relay_route()],
            vec![
                ("lan", RouteCheck::Silent, 100),
                ("relay", RouteCheck::Unchecked, 0),
            ],
            vec![("lan", Ok(())), ("relay", Err(transient("relay down")))],
            RouteOrder::Responsive,
        )
        .await;
        assert_eq!(result.unwrap_err(), transient("relay down"));
        assert_eq!(tried, ["relay"]);
    }

    #[tokio::test(start_paused = true)]
    async fn refusal_is_reported_with_the_route_that_connected() {
        let (result, tried) = run(
            vec![lan(), relay_route()],
            vec![
                ("lan", RouteCheck::Answered, 0),
                ("relay", RouteCheck::Unchecked, 0),
            ],
            vec![("lan", Err(refused())), ("relay", Ok(()))],
            RouteOrder::Responsive,
        )
        .await;
        let (route, refused_ids) = result.unwrap();
        assert_eq!(route, "relay");
        assert_eq!(refused_ids, ["lan"]);
        assert_eq!(tried, ["lan", "relay"]);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_route_cannot_hide_a_refusal() {
        let (result, tried) = run(
            vec![lan(), bearer_route("pub", "https://example.com/")],
            vec![
                ("lan", RouteCheck::Answered, 0),
                ("pub", RouteCheck::Silent, 0),
            ],
            vec![("lan", Err(refused())), ("pub", Err(transient("silent")))],
            RouteOrder::Responsive,
        )
        .await;
        assert_eq!(result.unwrap_err(), refused());
        assert_eq!(tried, ["lan", "pub"]);
    }

    #[tokio::test(start_paused = true)]
    async fn unsupported_server_ends_the_attempt() {
        let unsupported =
            ConnectionAttemptError::blocked(ConnectionBlockedReason::Unsupported, "too old");
        let (result, tried) = run(
            vec![lan(), relay_route()],
            vec![
                ("lan", RouteCheck::Answered, 0),
                ("relay", RouteCheck::Unchecked, 0),
            ],
            vec![("lan", Err(unsupported.clone())), ("relay", Ok(()))],
            RouteOrder::Responsive,
        )
        .await;
        assert_eq!(result.unwrap_err(), unsupported);
        assert_eq!(tried, ["lan"]);
    }

    #[tokio::test]
    async fn preflight_maps_prepare_failures() {
        assert_eq!(
            preflight_route(RouteCheck::Silent, async { Ok(()) }).await,
            RoutePreflight::Silent
        );
        assert_eq!(
            preflight_route(RouteCheck::Answered, async { Ok(()) }).await,
            RoutePreflight::Ready
        );
        assert_eq!(
            preflight_route(RouteCheck::Answered, async { Err(refused()) }).await,
            RoutePreflight::Refused
        );
        assert_eq!(
            preflight_route(RouteCheck::Answered, async { Err(transient("x")) }).await,
            RoutePreflight::Unprepared
        );
    }
}
