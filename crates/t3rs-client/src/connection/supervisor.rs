//! The connection supervisor: the sole owner of transport retries for one
//! environment.
//!
//! One background task walks the phases `available`, `offline`,
//! `connecting`, `connected`, `backoff` and `blocked`. A live session is
//! probed before it is replaced, so a healthy socket survives a wrong
//! offline report, an app switch or an explicit retry.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::catalog::{ConnectionCatalogEntry, ConnectionRoute};
use super::driver::{
    ConnectionDriver, ConnectionDriverProgress, ProgressReporter, RouteCheck, RoutePreflight,
    SupervisedSession,
};
use super::model::{
    ConnectionAttemptError, ConnectionAttemptStage, ConnectionTarget, ConnectionTransientReason,
    NetworkStatus, PreparedConnection, SupervisorConnectionState, SupervisorPhase,
};
use super::routes::{
    connection_route_id, connection_route_kind, connection_routes, entry_with_label,
    entry_with_routes, insert_route, merge_refused_routes, usable_routes, ConnectionRouteKind,
};
use super::wakeups::ConnectionWakeup;

pub const RETRY_BASE_DELAY_MS: u64 = 1_000;
pub const RETRY_MAX_DELAY_MS: u64 = 300_000;
/// The first loss of a live session retries almost at once.
pub const SESSION_LOSS_RETRY_DELAY_MS: u64 = 250;
pub const APPROVAL_PENDING_RETRY_DELAY_MS: u64 = 4_000;
pub const APPROVAL_PENDING_FAST_RETRIES: u32 = 150;
pub const CONNECTION_ESTABLISHMENT_TIMEOUT: Duration = Duration::from_secs(15);
pub const CONNECTION_SYNCHRONIZATION_TIMEOUT: Duration = Duration::from_secs(75);
pub const CONNECTION_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
pub const QUICK_CONNECTION_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
pub const LONG_RESUME_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);
pub const SILENT_SOCKET_CHECK_AFTER: Duration = Duration::from_millis(500);
pub const SILENT_SOCKET_RECHECK_EVERY: Duration = Duration::from_secs(1);
pub const FRAME_CHECK_EVERY: Duration = Duration::from_millis(100);
pub const UNANSWERED_REQUEST_CHECK_EVERY: Duration = Duration::from_secs(1);
pub const REMOTE_SILENT_SOCKET_AFTER: Duration = Duration::from_millis(2_500);
pub const BACKOFF_RESET_AFTER: Duration = Duration::from_secs(30);
pub const BETTER_ROUTE_CHECK_INTERVAL_MS: u64 = 60_000;
pub const SILENT_ROUTE_BACKOFF_MAX_MS: u64 = 1_800_000;
/// A better route that answered the check but then failed to connect is not
/// tried again for this long, so a flaky LAN cannot bounce the connection.
pub const BETTER_ROUTE_COOLDOWN_MS: u64 = 300_000;

/// Full-jitter-on-the-upper-half exponential backoff. `random` is in `[0, 1)`.
pub fn retry_delay_ms(failure_count: u32, random: f64) -> u64 {
    let exponent = failure_count.saturating_add(1).min(32);
    let ceiling =
        RETRY_MAX_DELAY_MS.min(RETRY_BASE_DELAY_MS.saturating_mul(1u64 << exponent)) as f64;
    (ceiling / 2.0 + (ceiling / 2.0) * random).round() as u64
}

fn silent_route_backoff(failures: u32) -> Duration {
    let exponent = failures.min(32);
    Duration::from_millis(
        SILENT_ROUTE_BACKOFF_MAX_MS
            .min(BETTER_ROUTE_CHECK_INTERVAL_MS.saturating_mul(1u64 << exponent)),
    )
}

#[derive(Debug, Clone)]
enum Signal {
    ConnectRequested,
    DisconnectRequested,
    RetryRequested,
    NetworkChanged(NetworkStatus),
    Wakeup(ConnectionWakeup),
    BetterRouteAvailable(String),
}

/// A signal seen while a session is live.
#[derive(Debug, Clone)]
enum LeaseSignal {
    Signal(Signal),
    /// A request sent before one check still has no frame after the next.
    RequestUnanswered,
}

#[derive(Debug, Clone, Copy)]
struct Intent {
    desired: bool,
    network: NetworkStatus,
}

pub struct SupervisorOptions {
    pub initially_desired: bool,
    pub establishment_timeout: Duration,
    pub synchronization_timeout: Duration,
    /// Uniform random source in `[0, 1)` for retry jitter.
    pub random: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// Wall clock in epoch milliseconds, for `retry_at`.
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// The device's network status when the supervisor starts.
    pub initial_network: NetworkStatus,
}

impl Default for SupervisorOptions {
    fn default() -> Self {
        Self {
            initially_desired: false,
            establishment_timeout: CONNECTION_ESTABLISHMENT_TIMEOUT,
            synchronization_timeout: CONNECTION_SYNCHRONIZATION_TIMEOUT,
            random: Arc::new(default_random),
            now_ms: Arc::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as u64)
                    .unwrap_or(0)
            }),
            initial_network: NetworkStatus::Unknown,
        }
    }
}

// Jitter needs no cryptographic quality; the hasher's per-process keys suffice.
fn default_random() -> f64 {
    use std::hash::{BuildHasher, Hasher};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    (hasher.finish() >> 11) as f64 / (1u64 << 53) as f64
}

struct SilentRoutes {
    // Keeps a check that started before a reset from recording its stale failures after it.
    generation: u64,
    routes: HashMap<String, (u32, Instant)>,
}

struct Shared<D: ConnectionDriver> {
    target: ConnectionTarget,
    driver: Arc<D>,
    uses_relay: bool,
    intent: Mutex<Intent>,
    device_network: Mutex<NetworkStatus>,
    reset_retry: AtomicBool,
    probe_unanswered: AtomicBool,
    confirmed_resumes: AtomicU64,
    generation: AtomicU64,
    state: watch::Sender<SupervisorConnectionState>,
    session: watch::Sender<Option<Arc<D::Session>>>,
    opening_session: watch::Sender<Option<Arc<D::Session>>>,
    prepared: watch::Sender<Option<PreparedConnection>>,
    // Learned routes arrive while a session is live, so each attempt reads the list fresh.
    current_entry: Mutex<ConnectionCatalogEntry>,
    preferred_route: Mutex<Option<String>>,
    route_cooldowns: Mutex<HashMap<String, Instant>>,
    // Outlives sessions so a reconnect shows a refusal seen earlier.
    refused_routes: Mutex<Arc<[String]>>,
    silent_routes: Mutex<SilentRoutes>,
    better_route_check_running: AtomicBool,
    signals: mpsc::UnboundedSender<Signal>,
    random: Arc<dyn Fn() -> f64 + Send + Sync>,
    now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    establishment_timeout: Duration,
    synchronization_timeout: Duration,
}

struct Lease<D: ConnectionDriver> {
    prepared: PreparedConnection,
    session: Arc<D::Session>,
    generation: u64,
    active_route: Option<ConnectionRoute>,
}

impl<D: ConnectionDriver> Clone for Lease<D> {
    fn clone(&self) -> Self {
        Self {
            prepared: self.prepared.clone(),
            session: self.session.clone(),
            generation: self.generation,
            active_route: self.active_route.clone(),
        }
    }
}

fn no_refused_routes() -> Arc<[String]> {
    Arc::from(Vec::<String>::new())
}

impl<D: ConnectionDriver> Shared<D> {
    fn intent(&self) -> Intent {
        *self.intent.lock().unwrap()
    }

    // The primary environment served this client or runs beside it on loopback,
    // so the device reporting offline (often wrongly) never parks it.
    fn target_network(&self, network: NetworkStatus) -> NetworkStatus {
        if network == NetworkStatus::Offline && self.target.is_primary() {
            NetworkStatus::Unknown
        } else {
            network
        }
    }

    fn set_state(&self, mut next: SupervisorConnectionState) {
        next.confirmed_resumes = self.confirmed_resumes.load(Ordering::SeqCst);
        self.state.send_if_modified(|current| {
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        });
    }

    fn base_state(
        &self,
        intent: Intent,
        phase: SupervisorPhase,
        generation: u64,
    ) -> SupervisorConnectionState {
        SupervisorConnectionState {
            desired: intent.desired,
            network: intent.network,
            phase,
            stage: None,
            attempt: 0,
            generation,
            last_failure: None,
            retry_at: None,
            refused_route_ids: no_refused_routes(),
            confirmed_resumes: 0,
        }
    }

    fn connecting_state(
        &self,
        generation: u64,
        attempt: u32,
        last_failure: Option<ConnectionAttemptError>,
        stage: ConnectionAttemptStage,
    ) -> SupervisorConnectionState {
        SupervisorConnectionState {
            stage: Some(stage),
            attempt,
            last_failure,
            ..self.base_state(self.intent(), SupervisorPhase::Connecting, generation)
        }
    }

    fn set_session(&self, next: Option<Arc<D::Session>>) {
        set_arc(&self.session, next);
    }

    fn set_opening(&self, next: Option<Arc<D::Session>>) {
        set_arc(&self.opening_session, next);
    }

    fn set_prepared(&self, next: Option<PreparedConnection>) {
        self.prepared.send_if_modified(|current| {
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        });
    }

    fn clear_lease(&self) {
        self.set_session(None);
        self.set_opening(None);
        self.set_prepared(None);
    }

    fn is_live_lease(&self, lease: &Lease<D>) -> bool {
        self.session
            .borrow()
            .as_ref()
            .is_some_and(|live| Arc::ptr_eq(live, &lease.session))
    }

    fn signal(&self, signal: Signal) {
        // The loop only stops with the supervisor, when nothing listens anyway.
        let _ = self.signals.send(signal);
    }

    fn forget_silent_routes(&self) {
        let mut silent = self.silent_routes.lock().unwrap();
        silent.generation += 1;
        silent.routes.clear();
    }

    fn current_routes(&self) -> Vec<ConnectionRoute> {
        connection_routes(&self.current_entry.lock().unwrap())
    }

    fn route_index(&self, lease: &Lease<D>) -> Option<usize> {
        let routes = self.current_routes();
        let active_id = connection_route_id(&lease.prepared.target);
        let position =
            |routes: &[ConnectionRoute]| routes.iter().position(|route| route.id() == active_id);
        position(&routes).or_else(|| {
            let active = lease.active_route.clone()?;
            position(&insert_route(&routes, active, false))
        })
    }

    fn lease_route_kind(&self, lease: &Lease<D>) -> Option<ConnectionRouteKind> {
        let active_id = connection_route_id(&lease.prepared.target);
        self.current_routes()
            .iter()
            .find(|route| route.id() == active_id)
            .map(connection_route_kind)
    }

    // The entry for the next attempt, with a preferred route moved first.
    fn attempt_entry(&self) -> ConnectionCatalogEntry {
        let latest = self.current_entry.lock().unwrap().clone();
        let Some(preferred) = self.preferred_route.lock().unwrap().take() else {
            return latest;
        };
        let mut routes = connection_routes(&latest);
        let Some(index) = routes.iter().position(|route| route.id() == preferred) else {
            return latest;
        };
        let route = routes.remove(index);
        routes.insert(0, route);
        entry_with_routes(&latest, routes).unwrap_or(latest)
    }

    fn record_refused_routes(
        &self,
        lease: &Lease<D>,
        candidates: &[ConnectionRoute],
        results: &[RoutePreflight],
    ) {
        let refused: Vec<String> = candidates
            .iter()
            .zip(results)
            .filter(|(_, result)| **result == RoutePreflight::Refused)
            .map(|(route, _)| route.id().to_string())
            .collect();
        if refused.is_empty() {
            return;
        }
        let known = {
            let mut known = self.refused_routes.lock().unwrap();
            *known = merge_refused_routes(&known, &refused, |_| true);
            known.clone()
        };
        self.state.send_if_modified(|current| {
            if current.phase == SupervisorPhase::Connected
                && current.generation == lease.generation
                && !Arc::ptr_eq(&current.refused_route_ids, &known)
            {
                current.refused_route_ids = known.clone();
                true
            } else {
                false
            }
        });
    }
}

fn set_arc<T>(sender: &watch::Sender<Option<Arc<T>>>, next: Option<Arc<T>>) {
    sender.send_if_modified(|current| {
        let same = match (&*current, &next) {
            (None, None) => true,
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        };
        if !same {
            *current = next;
        }
        !same
    });
}

async fn check_better_routes<D: ConnectionDriver>(shared: Arc<Shared<D>>, lease: Lease<D>) {
    let latest = shared.current_entry.lock().unwrap().clone();
    let Some(current) = shared.route_index(&lease).filter(|index| *index > 0) else {
        return;
    };
    let now = Instant::now();
    let silent_generation = shared.silent_routes.lock().unwrap().generation;
    let better: Vec<ConnectionRoute> = {
        let cooldowns = shared.route_cooldowns.lock().unwrap();
        let silent = shared.silent_routes.lock().unwrap();
        connection_routes(&latest)
            .into_iter()
            .take(current)
            .filter(|route| {
                cooldowns.get(route.id()).is_none_or(|until| *until <= now)
                    && silent
                        .routes
                        .get(route.id())
                        .is_none_or(|(_, until)| *until <= now)
            })
            .collect()
    };
    let results = futures::future::join_all(
        better
            .iter()
            .map(|route| shared.driver.preflight(&latest, route)),
    )
    .await;
    {
        let mut silent = shared.silent_routes.lock().unwrap();
        if silent.generation == silent_generation {
            for (route, result) in better.iter().zip(&results) {
                if *result == RoutePreflight::Silent {
                    let failures = silent
                        .routes
                        .get(route.id())
                        .map_or(0, |(failures, _)| *failures)
                        + 1;
                    silent.routes.insert(
                        route.id().to_string(),
                        (failures, now + silent_route_backoff(failures)),
                    );
                } else {
                    silent.routes.remove(route.id());
                }
            }
        }
    }
    if !shared.is_live_lease(&lease) {
        return;
    }
    shared.record_refused_routes(&lease, &better, &results);
    if let Some(index) = results
        .iter()
        .position(|result| *result == RoutePreflight::Ready)
    {
        shared.signal(Signal::BetterRouteAvailable(better[index].id().to_string()));
    }
}

// At most one check runs; a request during a running check is dropped.
fn request_better_route_check<D: ConnectionDriver>(shared: &Arc<Shared<D>>, lease: &Lease<D>) {
    if !shared.route_index(lease).is_some_and(|index| index > 0) {
        return;
    }
    if shared
        .better_route_check_running
        .swap(true, Ordering::SeqCst)
    {
        return;
    }
    let shared = shared.clone();
    let lease = lease.clone();
    tokio::spawn(async move {
        check_better_routes(shared.clone(), lease).await;
        shared
            .better_route_check_running
            .store(false, Ordering::SeqCst);
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketCheck {
    Silent,
    Alive,
}

// Ends `Silent` when the host answers a fresh request while the socket
// delivers nothing, as when a mobile OS kills a suspended socket without a
// close event, and `Alive` once the socket delivers a frame. A slow or
// unreachable host never ends it.
async fn await_silent_socket<D: ConnectionDriver>(
    driver: Arc<D>,
    lease: Lease<D>,
    route_kind: Option<ConnectionRouteKind>,
    long_resume: bool,
) -> SocketCheck {
    let started_at = Instant::now();
    tokio::time::sleep(SILENT_SOCKET_CHECK_AFTER).await;
    if lease.session.ready().await.is_err() {
        return std::future::pending().await;
    }
    // Frames that queued while the app was suspended have drained by now, so
    // a later frame shows the path still works.
    let frames_before = lease.session.inbound_frames();
    let socket_silent = || lease.session.inbound_frames() == frames_before;
    let frame_arrives = async {
        loop {
            tokio::time::sleep(FRAME_CHECK_EVERY).await;
            if !socket_silent() {
                return SocketCheck::Alive;
            }
        }
    };
    let host_answers_while_silent = async {
        // A radio still waking up or a stale pooled connection can fail one check.
        while driver.check_host(&lease.prepared).await != RouteCheck::Answered {
            tokio::time::sleep(SILENT_SOCKET_RECHECK_EVERY).await;
        }
        if !route_kind.is_some_and(ConnectionRouteKind::answers_quickly) && !long_resume {
            if let Some(remaining) = REMOTE_SILENT_SOCKET_AFTER.checked_sub(started_at.elapsed()) {
                tokio::time::sleep(remaining).await;
            }
        }
        if socket_silent() {
            SocketCheck::Silent
        } else {
            SocketCheck::Alive
        }
    };
    tokio::select! {
        check = host_answers_while_silent => check,
        check = frame_arrives => check,
    }
}

fn is_long_resume(signal: &LeaseSignal) -> bool {
    matches!(
        signal,
        LeaseSignal::Signal(Signal::Wakeup(ConnectionWakeup::ApplicationActiveLong))
    )
}

fn is_mobile_resume(signal: &LeaseSignal) -> bool {
    matches!(
        signal,
        LeaseSignal::Signal(Signal::Wakeup(
            ConnectionWakeup::ApplicationActiveProbe | ConnectionWakeup::ApplicationActiveLong
        ))
    )
}

fn is_foreground_probe(signal: &LeaseSignal) -> bool {
    matches!(
        signal,
        LeaseSignal::Signal(Signal::Wakeup(ConnectionWakeup::ApplicationActive))
    )
}

fn probe_timeout_for(
    signal: &LeaseSignal,
    route_kind: Option<ConnectionRouteKind>,
) -> Option<Duration> {
    let quick_route = route_kind.is_some_and(ConnectionRouteKind::answers_quickly);
    match signal {
        LeaseSignal::RequestUnanswered => Some(CONNECTION_PROBE_TIMEOUT),
        LeaseSignal::Signal(Signal::RetryRequested) => Some(QUICK_CONNECTION_PROBE_TIMEOUT),
        LeaseSignal::Signal(Signal::NetworkChanged(network)) => {
            (*network == NetworkStatus::Offline).then_some(QUICK_CONNECTION_PROBE_TIMEOUT)
        }
        LeaseSignal::Signal(Signal::Wakeup(reason)) => match reason {
            ConnectionWakeup::ApplicationActive => Some(CONNECTION_PROBE_TIMEOUT),
            // After a long suspension the data on screen is stale, so a slow
            // answer reconnects as quickly as a missing one.
            ConnectionWakeup::ApplicationActiveLong => Some(LONG_RESUME_PROBE_TIMEOUT),
            // Only loopback and LAN answer within 3 seconds reliably.
            ConnectionWakeup::ApplicationActiveProbe | ConnectionWakeup::NetworkChanged => {
                Some(if quick_route {
                    QUICK_CONNECTION_PROBE_TIMEOUT
                } else {
                    CONNECTION_PROBE_TIMEOUT
                })
            }
            ConnectionWakeup::ApplicationFocused | ConnectionWakeup::CredentialsChanged => None,
        },
        LeaseSignal::Signal(
            Signal::ConnectRequested
            | Signal::DisconnectRequested
            | Signal::BetterRouteAvailable(_),
        ) => None,
    }
}

enum LeaseEnd {
    End,
    /// Reconnect at once with a fresh retry ladder.
    Reset,
}

enum Outcome {
    Interrupted {
        established: bool,
        stable: bool,
        reset_retry: bool,
    },
    Failure {
        established: bool,
        stable: bool,
        error: ConnectionAttemptError,
    },
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// Closes the attempt's session and clears what it published, also when the
// supervisor's task is aborted mid-attempt.
struct AttemptGuard<D: ConnectionDriver> {
    shared: Arc<Shared<D>>,
    session: Option<Arc<D::Session>>,
}

impl<D: ConnectionDriver> Drop for AttemptGuard<D> {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.close();
        }
        self.shared.clear_lease();
    }
}

struct Runner<D: ConnectionDriver> {
    shared: Arc<Shared<D>>,
    signals: mpsc::UnboundedReceiver<Signal>,
}

impl<D: ConnectionDriver> Runner<D> {
    async fn take_signal(&mut self) -> Signal {
        match self.signals.recv().await {
            Some(signal) => signal,
            // Every sender is gone, so the supervisor is shutting down.
            None => std::future::pending().await,
        }
    }

    // Returns whether the retry ladder resets.
    async fn wait_for_signal(&mut self) -> bool {
        loop {
            match self.take_signal().await {
                Signal::BetterRouteAvailable(_) => continue,
                Signal::Wakeup(reason) => return reason.resets_retry_backoff(),
                _ => return false,
            }
        }
    }

    async fn wait_for_retry_signal(&mut self, delay: Duration) -> bool {
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => return false,
                signal = self.take_signal() => match signal {
                    Signal::Wakeup(reason) => return reason.resets_retry_backoff(),
                    Signal::BetterRouteAvailable(_) => continue,
                    _ => return false,
                },
            }
        }
    }

    // Returns whether the interrupted attempt restarts with a fresh ladder.
    async fn wait_for_establishment_interrupt(&mut self, ignore_offline: bool) -> bool {
        let shared = self.shared.clone();
        // A primary attempt keeps running through an offline report, so the
        // network returning restarts it in case it stalled meanwhile.
        let mut device_offline = *shared.device_network.lock().unwrap() == NetworkStatus::Offline;
        loop {
            match self.take_signal().await {
                Signal::DisconnectRequested => return false,
                Signal::RetryRequested => {
                    // Once the loop has taken this retry's flag, the running
                    // attempt is the one the retry asked for.
                    if shared.reset_retry.load(Ordering::SeqCst) {
                        return false;
                    }
                }
                Signal::NetworkChanged(network) => {
                    if !shared.target.is_primary() {
                        if network == NetworkStatus::Offline && !ignore_offline {
                            return false;
                        }
                    } else if network == NetworkStatus::Offline {
                        device_offline = true;
                    } else if device_offline {
                        return true;
                    }
                }
                Signal::ConnectRequested | Signal::BetterRouteAvailable(_) => {}
                Signal::Wakeup(reason) => {
                    // An attempt that ran into a long suspension is likely stuck.
                    if reason == ConnectionWakeup::ApplicationActiveLong {
                        return true;
                    }
                    if reason == ConnectionWakeup::CredentialsChanged && shared.uses_relay {
                        tracing::info!(
                            "Managed relay account changed; restarting the environment connection."
                        );
                        return false;
                    }
                }
            }
        }
    }

    fn connected_lease_end(&self, signal: &LeaseSignal, lease: &Lease<D>) -> Option<LeaseEnd> {
        match signal {
            LeaseSignal::Signal(Signal::DisconnectRequested) => Some(LeaseEnd::End),
            LeaseSignal::Signal(Signal::BetterRouteAvailable(route_id)) => {
                let still_usable = usable_routes(&self.shared.current_entry.lock().unwrap())
                    .iter()
                    .any(|route| route.id() == route_id);
                if !still_usable {
                    return None;
                }
                *self.shared.preferred_route.lock().unwrap() = Some(route_id.clone());
                Some(LeaseEnd::Reset)
            }
            // Only a session over T3 Connect holds the old account's credential.
            LeaseSignal::Signal(Signal::Wakeup(ConnectionWakeup::CredentialsChanged))
                if lease.prepared.target.is_relay() =>
            {
                tracing::info!(
                    "Managed relay account changed; restarting the environment connection."
                );
                Some(LeaseEnd::End)
            }
            _ => None,
        }
    }

    // A probe answers an explicit retry, so the retry must not also reset the
    // backoff of a later, unrelated failure.
    async fn take_lease_signal(&mut self) -> Signal {
        let signal = self.take_signal().await;
        if matches!(signal, Signal::RetryRequested) {
            self.shared.reset_retry.store(false, Ordering::SeqCst);
        }
        signal
    }

    /// Watches a live session. `Ok(reset)` ends the lease on request;
    /// `Err` ends it because its probe went unanswered.
    async fn monitor_connected_lease(
        &mut self,
        lease: &Lease<D>,
    ) -> Result<bool, ConnectionAttemptError> {
        let shared = self.shared.clone();
        let route_kind = shared.lease_route_kind(lease);
        // Ticks always run: the check skips the preferred route itself, and
        // the route list can grow while connected (learned routes).
        let mut better_route_tick = tokio::time::interval_at(
            Instant::now() + Duration::from_millis(BETTER_ROUTE_CHECK_INTERVAL_MS),
            Duration::from_millis(BETTER_ROUTE_CHECK_INTERVAL_MS),
        );
        loop {
            let next = {
                // An idle socket is never checked: only a request that stays
                // unanswered across two checks counts.
                let request_unanswered = async {
                    let mut awaiting_at_frames = None;
                    loop {
                        tokio::time::sleep(UNANSWERED_REQUEST_CHECK_EVERY).await;
                        let frames = lease.session.inbound_frames();
                        if awaiting_at_frames == Some(frames) {
                            return;
                        }
                        awaiting_at_frames = lease.session.awaiting_reply().then_some(frames);
                    }
                };
                tokio::pin!(request_unanswered);
                loop {
                    tokio::select! {
                        signal = self.take_lease_signal() => break LeaseSignal::Signal(signal),
                        _ = &mut request_unanswered => break LeaseSignal::RequestUnanswered,
                        _ = better_route_tick.tick() => request_better_route_check(&shared, lease),
                    }
                }
            };
            match self.connected_lease_end(&next, lease) {
                Some(LeaseEnd::End) => return Ok(false),
                Some(LeaseEnd::Reset) => return Ok(true),
                None => {}
            }
            let network_returned = matches!(
                &next,
                LeaseSignal::Signal(Signal::NetworkChanged(network)) if *network != NetworkStatus::Offline
            );
            let wakeup_resets = matches!(
                &next,
                LeaseSignal::Signal(Signal::Wakeup(reason)) if reason.resets_retry_backoff()
            );
            if network_returned || wakeup_resets {
                request_better_route_check(&shared, lease);
            }
            let Some(probe_timeout) = probe_timeout_for(&next, route_kind) else {
                continue;
            };
            if let Some(reset) = self
                .probe_lease(lease, route_kind, next, probe_timeout)
                .await?
            {
                return Ok(reset);
            }
        }
    }

    /// Probes the live socket. `Ok(None)` means it answered and the lease
    /// stays; `Ok(Some(reset))` ends the lease; `Err` fails it.
    async fn probe_lease(
        &mut self,
        lease: &Lease<D>,
        route_kind: Option<ConnectionRouteKind>,
        first: LeaseSignal,
        probe_timeout: Duration,
    ) -> Result<Option<bool>, ConnectionAttemptError> {
        let shared = self.shared.clone();
        shared.probe_unanswered.store(true, Ordering::SeqCst);
        let spawn_probe = || {
            let session = lease.session.clone();
            AbortOnDrop(tokio::spawn(async move { session.probe().await }))
        };
        let mut probe = spawn_probe();
        // A busy server can miss one foreground probe while the socket is
        // still healthy, so only the follow-up's miss replaces the session.
        let mut tolerates_miss = is_foreground_probe(&first);
        let mut long_resume = is_long_resume(&first);
        let mut mobile_resume = is_mobile_resume(&first);
        // A signal during a running check needs a fresh check only if the running one sees a frame.
        let mut recheck = false;
        let mut silent_socket: Option<BoxFuture<'static, SocketCheck>> = None;
        let start_silent_check = |long_resume: bool| -> BoxFuture<'static, SocketCheck> {
            Box::pin(await_silent_socket(
                shared.driver.clone(),
                lease.clone(),
                route_kind,
                long_resume,
            ))
        };
        // The foreground probe allows a busy host 15 seconds, and a busy host
        // can answer a fresh request before a queued probe.
        if !is_foreground_probe(&first) {
            silent_socket = Some(start_silent_check(long_resume));
        }
        let mut long_resume_started_at = Instant::now();
        let mut deadline = long_resume_started_at + probe_timeout;
        enum ProbeEvent {
            Completed(Result<(), ConnectionAttemptError>),
            Signal(Signal),
            TimedOut,
            Socket(SocketCheck),
        }
        loop {
            let event = tokio::select! {
                joined = &mut probe.0 => ProbeEvent::Completed(joined.unwrap_or_else(|_| Err(unexpected_failure(&shared.target)))),
                signal = self.take_lease_signal() => ProbeEvent::Signal(signal),
                _ = tokio::time::sleep_until(deadline) => ProbeEvent::TimedOut,
                check = async {
                    match silent_socket.as_mut() {
                        Some(check) => check.await,
                        None => std::future::pending().await,
                    }
                } => ProbeEvent::Socket(check),
            };
            match event {
                ProbeEvent::Socket(SocketCheck::Alive) => {
                    silent_socket = None;
                    // A frame shows the socket still works, so its probe gets the usual resume time.
                    if long_resume {
                        deadline =
                            deadline.max(long_resume_started_at + QUICK_CONNECTION_PROBE_TIMEOUT);
                    }
                    if recheck {
                        recheck = false;
                        silent_socket = Some(start_silent_check(long_resume));
                    }
                }
                // The host is reachable, so replace the socket at once, even
                // while the network reports offline.
                ProbeEvent::Socket(SocketCheck::Silent) => return Ok(Some(true)),
                ProbeEvent::TimedOut => {
                    if tolerates_miss {
                        tolerates_miss = false;
                        probe = spawn_probe();
                        deadline = Instant::now() + probe_timeout;
                        continue;
                    }
                    // A long suspension leaves the socket suspect even when
                    // the network reports offline, so it is replaced like a silent one.
                    if long_resume {
                        return Ok(Some(true));
                    }
                    return Err(ConnectionAttemptError::transient(
                        ConnectionTransientReason::Timeout,
                        format!(
                            "{} did not respond to a connection health check.",
                            shared.target.label()
                        ),
                    ));
                }
                ProbeEvent::Completed(result) => {
                    result?;
                    shared.probe_unanswered.store(false, Ordering::SeqCst);
                    if mobile_resume {
                        let confirmed = shared.confirmed_resumes.fetch_add(1, Ordering::SeqCst) + 1;
                        shared
                            .state
                            .send_modify(|current| current.confirmed_resumes = confirmed);
                    }
                    return Ok(None);
                }
                ProbeEvent::Signal(signal) => {
                    let signal = LeaseSignal::Signal(signal);
                    match self.connected_lease_end(&signal, lease) {
                        Some(LeaseEnd::End) => return Ok(Some(false)),
                        Some(LeaseEnd::Reset) => return Ok(Some(true)),
                        None => {}
                    }
                    mobile_resume |= is_mobile_resume(&signal);
                    if let Some(signal_timeout) = probe_timeout_for(&signal, route_kind) {
                        // A retry or network signal wants a definite answer,
                        // even when its own deadline lands after the foreground one.
                        if !is_foreground_probe(&signal) {
                            tolerates_miss = false;
                        }
                        if is_long_resume(&signal) && !long_resume {
                            long_resume = true;
                            long_resume_started_at = Instant::now();
                        }
                        if !is_foreground_probe(&signal) {
                            if silent_socket.is_some() {
                                recheck = true;
                            } else {
                                silent_socket = Some(start_silent_check(long_resume));
                            }
                        }
                        deadline = deadline.min(Instant::now() + signal_timeout);
                    }
                }
            }
        }
    }

    async fn run_attempt(
        &mut self,
        attempt: u32,
        next_generation: u64,
        last_failure: Option<ConnectionAttemptError>,
        ignore_offline: bool,
    ) -> Outcome {
        let shared = self.shared.clone();
        let switching_to = shared.preferred_route.lock().unwrap().clone();
        let mut guard = AttemptGuard {
            shared: shared.clone(),
            session: None,
        };
        shared.set_prepared(None);
        let synchronized_routes = Arc::new(AtomicU64::new(0));
        let report_progress: ProgressReporter<D::Session> = {
            let shared = shared.clone();
            let synchronized_routes = synchronized_routes.clone();
            let last_failure = last_failure.clone();
            Arc::new(move |progress| {
                let stage = match progress {
                    ConnectionDriverProgress::Preparing => {
                        shared.set_opening(None);
                        ConnectionAttemptStage::Preparing
                    }
                    ConnectionDriverProgress::Opening { prepared } => {
                        shared.set_prepared(Some(prepared));
                        shared.set_opening(None);
                        ConnectionAttemptStage::Opening
                    }
                    ConnectionDriverProgress::Synchronizing { prepared, session } => {
                        synchronized_routes.fetch_add(1, Ordering::SeqCst);
                        shared.set_prepared(Some(prepared));
                        shared.set_opening(Some(session));
                        ConnectionAttemptStage::Synchronizing
                    }
                };
                shared.set_state(shared.connecting_state(
                    next_generation,
                    attempt,
                    last_failure.clone(),
                    stage,
                ));
            })
        };
        enum Establishment<L> {
            Completed(Result<L, ConnectionAttemptError>),
            Interrupted(bool),
            TimedOut,
        }
        let establishment = {
            let entry = shared.attempt_entry();
            let route_count = connection_routes(&shared.current_entry.lock().unwrap()).len() as u32;
            let started_at = Instant::now();
            // Each route may use the full setup time before the next is tried,
            // and each route that reaches synchronizing adds its own snapshot
            // budget, so a route that fails late does not eat the next route's time.
            let budget = async {
                loop {
                    let synchronized = synchronized_routes.load(Ordering::SeqCst) as u32;
                    let total = shared.establishment_timeout * route_count
                        + shared.synchronization_timeout * synchronized;
                    match total.checked_sub(started_at.elapsed()) {
                        Some(remaining) if !remaining.is_zero() => {
                            tokio::time::sleep(remaining).await
                        }
                        _ => return,
                    }
                }
            };
            let driver = shared.driver.clone();
            let connect = driver.connect(entry, report_progress);
            tokio::select! {
                result = connect => Establishment::Completed(result),
                reset = self.wait_for_establishment_interrupt(ignore_offline) => Establishment::Interrupted(reset),
                _ = budget => Establishment::TimedOut,
            }
        };
        let active = match establishment {
            Establishment::Interrupted(reset_retry) => {
                return Outcome::Interrupted {
                    established: false,
                    stable: false,
                    reset_retry,
                }
            }
            Establishment::TimedOut => {
                return Outcome::Failure {
                    established: false,
                    stable: false,
                    error: ConnectionAttemptError::transient(
                        ConnectionTransientReason::Timeout,
                        format!(
                            "{} did not respond during connection setup.",
                            shared.target.label()
                        ),
                    ),
                }
            }
            Establishment::Completed(Err(error)) => {
                return Outcome::Failure {
                    established: false,
                    stable: false,
                    error,
                }
            }
            Establishment::Completed(Ok(lease)) => lease,
        };
        guard.session = Some(active.session.clone());
        let active_route_id = connection_route_id(&active.prepared.target).to_string();
        if let Some(switching_to) = switching_to {
            if active_route_id != switching_to {
                shared.route_cooldowns.lock().unwrap().insert(
                    switching_to,
                    Instant::now() + Duration::from_millis(BETTER_ROUTE_COOLDOWN_MS),
                );
            }
        }
        let intent = shared.intent();
        if !intent.desired || (intent.network == NetworkStatus::Offline && !ignore_offline) {
            return Outcome::Interrupted {
                established: false,
                stable: false,
                reset_retry: false,
            };
        }
        let routes = shared.current_routes();
        let lease = Lease::<D> {
            prepared: active.prepared,
            session: active.session,
            generation: next_generation,
            active_route: routes
                .iter()
                .find(|route| route.id() == active_route_id)
                .cloned(),
        };
        let refused_route_ids = {
            let mut known = shared.refused_routes.lock().unwrap();
            *known = merge_refused_routes(&known, &active.refused_route_ids, |id| {
                id != active_route_id && routes.iter().any(|route| route.id() == id)
            });
            known.clone()
        };
        let connected_at = Instant::now();
        shared.generation.store(next_generation, Ordering::SeqCst);
        shared.set_prepared(Some(lease.prepared.clone()));
        shared.set_session(Some(lease.session.clone()));
        shared.set_opening(None);
        shared.set_state(SupervisorConnectionState {
            desired: true,
            attempt,
            refused_route_ids,
            ..shared.base_state(intent, SupervisorPhase::Connected, next_generation)
        });

        let connected = tokio::select! {
            error = lease.session.closed() => Err(error),
            result = self.monitor_connected_lease(&lease) => result,
        };
        let stable = connected_at.elapsed() >= BACKOFF_RESET_AFTER;
        match connected {
            Ok(reset_retry) => Outcome::Interrupted {
                established: true,
                stable,
                reset_retry,
            },
            Err(error) => {
                tracing::info!(
                    environment_id = %shared.target.environment_id(),
                    connected_ms = connected_at.elapsed().as_millis() as u64,
                    detail = error.detail(),
                    "Connection lost."
                );
                Outcome::Failure {
                    established: true,
                    stable,
                    error,
                }
            }
        }
    }

    async fn run(mut self) {
        let shared = self.shared.clone();
        let mut failure_count: u32 = 0;
        // Approval waits count as attempts but not toward backoff, so a later outage starts low.
        let mut backoff_failures: u32 = 0;
        let mut approval_waits: u32 = 0;
        let mut latest_failure: Option<ConnectionAttemptError> = None;
        let mut replacing = false;
        macro_rules! reset_retry_ladder {
            () => {{
                failure_count = 0;
                backoff_failures = 0;
                approval_waits = 0;
            }};
        }
        loop {
            let generation = shared.generation.load(Ordering::SeqCst);
            let retry_requested = shared.reset_retry.swap(false, Ordering::SeqCst);
            if retry_requested {
                reset_retry_ladder!();
                latest_failure = None;
            }
            let intent = shared.intent();
            if !intent.desired {
                reset_retry_ladder!();
                latest_failure = None;
                shared.clear_lease();
                shared.set_state(shared.base_state(intent, SupervisorPhase::Available, generation));
                self.wait_for_signal().await;
                continue;
            }
            // The platform's offline report can stay wrong after the network is
            // back, so an explicit retry still tries instead of waiting for it.
            let ignore_offline = replacing || retry_requested;
            if intent.network == NetworkStatus::Offline && !ignore_offline {
                shared.clear_lease();
                shared.set_state(SupervisorConnectionState {
                    attempt: failure_count + 1,
                    last_failure: latest_failure.clone(),
                    ..shared.base_state(intent, SupervisorPhase::Offline, generation)
                });
                if self.wait_for_signal().await {
                    reset_retry_ladder!();
                }
                continue;
            }

            let attempt = failure_count + 1;
            let outcome = self
                .run_attempt(
                    attempt,
                    generation + 1,
                    latest_failure.clone(),
                    ignore_offline,
                )
                .await;
            let generation = shared.generation.load(Ordering::SeqCst);
            replacing = false;
            let failed_probe = shared.probe_unanswered.swap(false, Ordering::SeqCst);
            let (established, stable) = match &outcome {
                Outcome::Interrupted {
                    established,
                    stable,
                    ..
                }
                | Outcome::Failure {
                    established,
                    stable,
                    ..
                } => (*established, *stable),
            };
            if established {
                // A session came up, so no earlier failure describes the
                // connection. Losing a live session is not a failed connection
                // either: its replacement reports no failure until it fails itself.
                latest_failure = None;
                if stable {
                    reset_retry_ladder!();
                }
            }
            let error = match outcome {
                Outcome::Interrupted { reset_retry, .. } => {
                    if reset_retry {
                        reset_retry_ladder!();
                        replacing = true;
                    }
                    continue;
                }
                Outcome::Failure { error, .. } => error,
            };
            if !established {
                latest_failure = Some(error.clone());
            }
            if error.is_blocked() {
                shared.set_state(SupervisorConnectionState {
                    attempt,
                    last_failure: Some(error),
                    ..shared.base_state(shared.intent(), SupervisorPhase::Blocked, generation)
                });
                if self.wait_for_signal().await {
                    reset_retry_ladder!();
                }
                continue;
            }
            if failed_probe {
                reset_retry_ladder!();
                shared.set_state(shared.connecting_state(
                    generation,
                    1,
                    latest_failure.clone(),
                    ConnectionAttemptStage::Preparing,
                ));
                continue;
            }

            // The first loss of a live session retries almost at once; the
            // ladder still counts it, so a host that keeps dropping sessions backs off.
            let first_loss = established && failure_count == 0;
            failure_count += 1;
            let approval_pending =
                error.transient_reason() == Some(ConnectionTransientReason::ApprovalPending);
            if approval_pending {
                approval_waits += 1;
            }
            let awaiting_approval =
                approval_pending && approval_waits <= APPROVAL_PENDING_FAST_RETRIES;
            if !awaiting_approval {
                backoff_failures += 1;
            }
            let delay_ms = if awaiting_approval {
                APPROVAL_PENDING_RETRY_DELAY_MS
            } else if first_loss {
                (SESSION_LOSS_RETRY_DELAY_MS as f64 * (0.5 + (shared.random)() / 2.0)).round()
                    as u64
            } else {
                let delay = retry_delay_ms(backoff_failures - 1, (shared.random)());
                if approval_pending {
                    delay.max(APPROVAL_PENDING_RETRY_DELAY_MS)
                } else {
                    delay
                }
            };
            shared.set_state(SupervisorConnectionState {
                attempt,
                last_failure: latest_failure.clone(),
                retry_at: Some((shared.now_ms)() + delay_ms),
                ..shared.base_state(shared.intent(), SupervisorPhase::Backoff, generation)
            });
            if self
                .wait_for_retry_signal(Duration::from_millis(delay_ms))
                .await
            {
                reset_retry_ladder!();
            }
        }
    }
}

fn unexpected_failure(target: &ConnectionTarget) -> ConnectionAttemptError {
    ConnectionAttemptError::transient(
        ConnectionTransientReason::Transport,
        format!("{} connection failed unexpectedly.", target.label()),
    )
}

/// Handle to one environment's supervisor. Dropping it stops the loop and
/// closes the live session.
pub struct EnvironmentSupervisor<D: ConnectionDriver> {
    shared: Arc<Shared<D>>,
    state: watch::Receiver<SupervisorConnectionState>,
    session: watch::Receiver<Option<Arc<D::Session>>>,
    opening_session: watch::Receiver<Option<Arc<D::Session>>>,
    prepared: watch::Receiver<Option<PreparedConnection>>,
    task: JoinHandle<()>,
}

impl<D: ConnectionDriver> EnvironmentSupervisor<D> {
    /// Starts supervising `entry`. Must be called inside a tokio runtime.
    pub fn spawn(
        entry: ConnectionCatalogEntry,
        driver: Arc<D>,
        options: SupervisorOptions,
    ) -> Self {
        let target = entry.target.clone();
        let uses_relay = connection_routes(&entry)
            .iter()
            .any(|route| route.target.is_relay());
        let network = if options.initial_network == NetworkStatus::Offline && target.is_primary() {
            NetworkStatus::Unknown
        } else {
            options.initial_network
        };
        let intent = Intent {
            desired: options.initially_desired,
            network,
        };
        let phase = if !intent.desired {
            SupervisorPhase::Available
        } else if intent.network == NetworkStatus::Offline {
            SupervisorPhase::Offline
        } else {
            SupervisorPhase::Connecting
        };
        let connecting = phase == SupervisorPhase::Connecting;
        let (state_tx, state) = watch::channel(SupervisorConnectionState {
            desired: intent.desired,
            network: intent.network,
            phase,
            stage: connecting.then_some(ConnectionAttemptStage::Preparing),
            attempt: u32::from(connecting),
            generation: 0,
            last_failure: None,
            retry_at: None,
            refused_route_ids: no_refused_routes(),
            confirmed_resumes: 0,
        });
        let (session_tx, session) = watch::channel(None);
        let (opening_tx, opening_session) = watch::channel(None);
        let (prepared_tx, prepared) = watch::channel(None);
        let (signals_tx, signals_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            target,
            driver,
            uses_relay,
            intent: Mutex::new(intent),
            device_network: Mutex::new(options.initial_network),
            reset_retry: AtomicBool::new(false),
            probe_unanswered: AtomicBool::new(false),
            confirmed_resumes: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            state: state_tx,
            session: session_tx,
            opening_session: opening_tx,
            prepared: prepared_tx,
            current_entry: Mutex::new(entry),
            preferred_route: Mutex::new(None),
            route_cooldowns: Mutex::new(HashMap::new()),
            refused_routes: Mutex::new(no_refused_routes()),
            silent_routes: Mutex::new(SilentRoutes {
                generation: 0,
                routes: HashMap::new(),
            }),
            better_route_check_running: AtomicBool::new(false),
            signals: signals_tx,
            random: options.random,
            now_ms: options.now_ms,
            establishment_timeout: options.establishment_timeout,
            synchronization_timeout: options.synchronization_timeout,
        });
        let runner = Runner {
            shared: shared.clone(),
            signals: signals_rx,
        };
        let task = tokio::spawn(runner.run());
        Self {
            shared,
            state,
            session,
            opening_session,
            prepared,
            task,
        }
    }

    pub fn target(&self) -> &ConnectionTarget {
        &self.shared.target
    }

    pub fn state(&self) -> watch::Receiver<SupervisorConnectionState> {
        self.state.clone()
    }

    /// The live session, once its first configuration snapshot arrived.
    pub fn session(&self) -> watch::Receiver<Option<Arc<D::Session>>> {
        self.session.clone()
    }

    /// The socket that is synchronizing initial config, before `session` publishes.
    pub fn opening_session(&self) -> watch::Receiver<Option<Arc<D::Session>>> {
        self.opening_session.clone()
    }

    pub fn prepared(&self) -> watch::Receiver<Option<PreparedConnection>> {
        self.prepared.clone()
    }

    pub fn connect(&self) {
        self.shared.intent.lock().unwrap().desired = true;
        self.shared.signal(Signal::ConnectRequested);
    }

    pub fn disconnect(&self) {
        self.shared.intent.lock().unwrap().desired = false;
        self.shared.signal(Signal::DisconnectRequested);
    }

    /// Probes a live session, or retries now with a fresh ladder.
    pub fn retry_now(&self) {
        self.shared.reset_retry.store(true, Ordering::SeqCst);
        self.shared.signal(Signal::RetryRequested);
    }

    /// Reports the device's network status. Platform hooks call this on every change.
    pub fn set_network(&self, network: NetworkStatus) {
        *self.shared.device_network.lock().unwrap() = network;
        let next = self.shared.target_network(network);
        let changed = {
            let mut intent = self.shared.intent.lock().unwrap();
            let changed = intent.network != next;
            intent.network = next;
            changed
        };
        if !changed {
            return;
        }
        if network != NetworkStatus::Offline {
            self.shared.forget_silent_routes();
        }
        self.shared.signal(Signal::NetworkChanged(network));
    }

    /// Reports a platform wakeup. Timers stall while a mobile app is
    /// suspended, so the platform must report its return here.
    pub fn wakeup(&self, reason: ConnectionWakeup) {
        if !reason.reaches_connection_supervisor() {
            return;
        }
        // A mobile app switch can hide a network change even after a brief suspension.
        if matches!(
            reason,
            ConnectionWakeup::NetworkChanged
                | ConnectionWakeup::ApplicationActiveProbe
                | ConnectionWakeup::ApplicationActiveLong
        ) {
            self.shared.forget_silent_routes();
        }
        self.shared.signal(Signal::Wakeup(reason));
    }

    /// Replaces the saved routes, for example after the server reported new
    /// addresses. A live session keeps its route; a better one is checked.
    pub fn update_entry(&self, entry: ConnectionCatalogEntry) {
        *self.shared.current_entry.lock().unwrap() = entry;
    }

    /// Applies the name the server reports to every route.
    pub fn apply_label(&self, label: &str) {
        let mut entry = self.shared.current_entry.lock().unwrap();
        *entry = entry_with_label(&entry, label);
    }

    pub fn entry(&self) -> ConnectionCatalogEntry {
        self.shared.current_entry.lock().unwrap().clone()
    }
}

impl<D: ConnectionDriver> Drop for EnvironmentSupervisor<D> {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests;
