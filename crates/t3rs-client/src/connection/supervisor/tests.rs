use std::collections::VecDeque;

use async_trait::async_trait;
use tokio::sync::Notify;

use super::*;
use crate::connection::driver::EnvironmentConnectionLease;
use crate::connection::model::{ConnectionBlockedReason, ConnectionHop};
use crate::connection::routes::test_support::{bearer_route, entry, relay_route};

#[derive(Clone, Copy, PartialEq)]
enum ProbeBehavior {
    Answer,
    Hang,
}

struct FakeSession {
    probe: Mutex<ProbeBehavior>,
    probes: AtomicU64,
    frames: AtomicU64,
    awaiting: AtomicBool,
    closed: AtomicBool,
    failure: Mutex<Option<ConnectionAttemptError>>,
    failed: Notify,
}

impl FakeSession {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            probe: Mutex::new(ProbeBehavior::Answer),
            probes: AtomicU64::new(0),
            frames: AtomicU64::new(0),
            awaiting: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            failure: Mutex::new(None),
            failed: Notify::new(),
        })
    }

    fn fail(&self, error: ConnectionAttemptError) {
        *self.failure.lock().unwrap() = Some(error);
        self.failed.notify_waiters();
    }
}

#[async_trait]
impl SupervisedSession for FakeSession {
    async fn ready(&self) -> Result<(), ConnectionAttemptError> {
        Ok(())
    }

    async fn probe(&self) -> Result<(), ConnectionAttemptError> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        let behavior = *self.probe.lock().unwrap();
        match behavior {
            ProbeBehavior::Answer => Ok(()),
            ProbeBehavior::Hang => std::future::pending().await,
        }
    }

    fn inbound_frames(&self) -> u64 {
        self.frames.load(Ordering::SeqCst)
    }

    fn awaiting_reply(&self) -> bool {
        self.awaiting.load(Ordering::SeqCst)
    }

    async fn closed(&self) -> ConnectionAttemptError {
        loop {
            let notified = self.failed.notified();
            if let Some(error) = self.failure.lock().unwrap().clone() {
                return error;
            }
            notified.await;
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

enum Step {
    Connect(Arc<FakeSession>),
    Fail(ConnectionAttemptError),
    Hang,
}

struct FakeDriver {
    steps: Mutex<VecDeque<Step>>,
    attempts: AtomicU64,
    first_route_ids: Mutex<Vec<String>>,
    host: Mutex<RouteCheck>,
    preflight: Mutex<RoutePreflight>,
}

impl FakeDriver {
    fn new(steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            attempts: AtomicU64::new(0),
            first_route_ids: Mutex::new(Vec::new()),
            host: Mutex::new(RouteCheck::Silent),
            preflight: Mutex::new(RoutePreflight::Silent),
        })
    }

    fn attempts(&self) -> u64 {
        self.attempts.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ConnectionDriver for FakeDriver {
    type Session = FakeSession;

    async fn connect(
        &self,
        entry: ConnectionCatalogEntry,
        report_progress: ProgressReporter<FakeSession>,
    ) -> Result<EnvironmentConnectionLease<FakeSession>, ConnectionAttemptError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        self.first_route_ids
            .lock()
            .unwrap()
            .push(connection_route_id(&entry.target).to_string());
        report_progress(ConnectionDriverProgress::Preparing);
        let step = self.steps.lock().unwrap().pop_front().unwrap_or(Step::Hang);
        match step {
            Step::Connect(session) => Ok(EnvironmentConnectionLease {
                prepared: prepared(&entry.target),
                session,
                refused_route_ids: Vec::new(),
            }),
            Step::Fail(error) => Err(error),
            Step::Hang => std::future::pending().await,
        }
    }

    async fn preflight(
        &self,
        _entry: &ConnectionCatalogEntry,
        _route: &ConnectionRoute,
    ) -> RoutePreflight {
        *self.preflight.lock().unwrap()
    }

    async fn check_host(&self, _prepared: &PreparedConnection) -> RouteCheck {
        *self.host.lock().unwrap()
    }
}

fn prepared(target: &ConnectionTarget) -> PreparedConnection {
    PreparedConnection {
        environment_id: target.environment_id().clone(),
        label: target.label().to_string(),
        http_base_url: "https://box.example.com/".into(),
        socket_url: "wss://box.example.com/ws".into(),
        socket_headers: Default::default(),
        target: target.clone(),
        descriptor: None,
    }
}

fn options() -> SupervisorOptions {
    SupervisorOptions {
        initially_desired: true,
        random: Arc::new(|| 0.0),
        now_ms: Arc::new(|| 1_000_000),
        initial_network: NetworkStatus::Online,
        ..SupervisorOptions::default()
    }
}

fn remote_entry() -> ConnectionCatalogEntry {
    entry(vec![bearer_route("pub", "https://box.example.com/")])
}

fn transport(detail: &str) -> ConnectionAttemptError {
    ConnectionAttemptError::transient(ConnectionTransientReason::Transport, detail)
}

type Supervisor = EnvironmentSupervisor<FakeDriver>;

async fn wait_for(
    supervisor: &Supervisor,
    predicate: impl Fn(&SupervisorConnectionState) -> bool,
) -> SupervisorConnectionState {
    let mut state = supervisor.state();
    let found = tokio::time::timeout(
        Duration::from_secs(3_600),
        state.wait_for(|state| predicate(state)),
    )
    .await
    .expect("state not reached")
    .unwrap()
    .clone();
    found
}

async fn wait_for_phase(
    supervisor: &Supervisor,
    phase: SupervisorPhase,
) -> SupervisorConnectionState {
    wait_for(supervisor, |state| state.phase == phase).await
}

// Lets the supervisor task run until it is blocked again, without advancing time.
async fn settle() {
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
}

#[test]
fn retry_delay_doubles_to_the_cap_with_jitter_on_the_upper_half() {
    assert_eq!(retry_delay_ms(0, 0.0), 1_000);
    assert_eq!(retry_delay_ms(0, 1.0), 2_000);
    assert_eq!(retry_delay_ms(1, 0.5), 3_000);
    assert_eq!(retry_delay_ms(2, 0.0), 4_000);
    assert_eq!(retry_delay_ms(8, 0.0), 150_000);
    assert_eq!(retry_delay_ms(60, 1.0), 300_000);
    assert_eq!(retry_delay_ms(u32::MAX, 0.0), 150_000);
}

#[tokio::test(start_paused = true)]
async fn stays_available_until_asked_to_connect() {
    let driver = FakeDriver::new(vec![Step::Connect(FakeSession::new())]);
    let supervisor = Supervisor::spawn(
        remote_entry(),
        driver.clone(),
        SupervisorOptions {
            initially_desired: false,
            ..options()
        },
    );
    settle().await;
    assert_eq!(
        supervisor.state().borrow().phase,
        SupervisorPhase::Available
    );
    assert_eq!(driver.attempts(), 0);

    supervisor.connect();
    let state = wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    assert_eq!(state.generation, 1);
    assert!(supervisor.session().borrow().is_some());
    assert!(supervisor.prepared().borrow().is_some());

    supervisor.disconnect();
    wait_for_phase(&supervisor, SupervisorPhase::Available).await;
    assert!(supervisor.session().borrow().is_none());
    assert!(supervisor.prepared().borrow().is_none());
}

#[tokio::test(start_paused = true)]
async fn disconnect_closes_the_live_session() {
    let session = FakeSession::new();
    let driver = FakeDriver::new(vec![Step::Connect(session.clone())]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    supervisor.disconnect();
    wait_for_phase(&supervisor, SupervisorPhase::Available).await;
    assert!(session.closed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn failed_attempts_back_off_exponentially() {
    let driver = FakeDriver::new(vec![
        Step::Fail(transport("one")),
        Step::Fail(transport("two")),
        Step::Fail(transport("three")),
        Step::Connect(FakeSession::new()),
    ]);
    let supervisor = Supervisor::spawn(remote_entry(), driver.clone(), options());
    for (attempt, delay) in [(1, 1_000), (2, 2_000), (3, 4_000)] {
        let state = wait_for(&supervisor, |state| {
            state.phase == SupervisorPhase::Backoff && state.attempt == attempt
        })
        .await;
        assert_eq!(state.retry_at, Some(1_000_000 + delay));
        assert!(state.last_failure.is_some());
    }
    let state = wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    assert_eq!(state.attempt, 4);
    assert_eq!(state.last_failure, None);
    assert_eq!(driver.attempts(), 4);
}

#[tokio::test(start_paused = true)]
async fn first_loss_of_a_live_session_retries_quickly() {
    let first = FakeSession::new();
    let driver = FakeDriver::new(vec![
        Step::Connect(first.clone()),
        Step::Connect(FakeSession::new()),
    ]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    first.fail(transport("socket closed"));
    let state = wait_for_phase(&supervisor, SupervisorPhase::Backoff).await;
    // random = 0 gives half of the 250 ms loss delay.
    assert_eq!(state.retry_at, Some(1_000_000 + 125));
    // Losing a live session is not a failed connection.
    assert_eq!(state.last_failure, None);
    assert!(first.closed.load(Ordering::SeqCst));
    assert!(supervisor.session().borrow().is_none());
    let state = wait_for(&supervisor, |state| {
        state.phase == SupervisorPhase::Connected && state.generation == 2
    })
    .await;
    assert_eq!(state.attempt, 2);
}

#[tokio::test(start_paused = true)]
async fn a_stable_session_resets_the_ladder() {
    let first = FakeSession::new();
    let driver = FakeDriver::new(vec![
        Step::Fail(transport("one")),
        Step::Fail(transport("two")),
        Step::Connect(first.clone()),
        Step::Fail(transport("three")),
    ]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    tokio::time::sleep(BACKOFF_RESET_AFTER + Duration::from_secs(1)).await;
    first.fail(transport("lost"));
    let state = wait_for_phase(&supervisor, SupervisorPhase::Backoff).await;
    // The lost attempt keeps its number; the reset shows in the quick retry.
    assert_eq!(state.attempt, 3);
    assert_eq!(state.retry_at, Some(1_000_000 + 125));
}

#[tokio::test(start_paused = true)]
async fn blocked_failures_wait_for_a_signal() {
    let blocked =
        ConnectionAttemptError::blocked(ConnectionBlockedReason::Authentication, "pair again")
            .at(ConnectionHop::Server, None);
    let driver = FakeDriver::new(vec![
        Step::Fail(blocked.clone()),
        Step::Connect(FakeSession::new()),
    ]);
    let supervisor = Supervisor::spawn(remote_entry(), driver.clone(), options());
    let state = wait_for_phase(&supervisor, SupervisorPhase::Blocked).await;
    assert_eq!(state.last_failure, Some(blocked));
    assert_eq!(state.retry_at, None);
    tokio::time::sleep(Duration::from_secs(3_600)).await;
    assert_eq!(driver.attempts(), 1);
    supervisor.retry_now();
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
}

#[tokio::test(start_paused = true)]
async fn approval_pending_retries_every_four_seconds_without_backing_off() {
    let pending =
        ConnectionAttemptError::transient(ConnectionTransientReason::ApprovalPending, "waiting");
    let mut steps: Vec<Step> = (0..5).map(|_| Step::Fail(pending.clone())).collect();
    steps.push(Step::Fail(transport("down")));
    let driver = FakeDriver::new(steps);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    for attempt in 1..=5 {
        let state = wait_for(&supervisor, |state| {
            state.phase == SupervisorPhase::Backoff && state.attempt == attempt
        })
        .await;
        assert_eq!(
            state.retry_at,
            Some(1_000_000 + APPROVAL_PENDING_RETRY_DELAY_MS)
        );
    }
    // The outage after the approval waits starts at the bottom of the ladder.
    let state = wait_for(&supervisor, |state| {
        state.phase == SupervisorPhase::Backoff && state.attempt == 6
    })
    .await;
    assert_eq!(state.retry_at, Some(1_000_000 + 1_000));
}

#[tokio::test(start_paused = true)]
async fn offline_parks_a_remote_target_until_the_network_returns() {
    let driver = FakeDriver::new(vec![Step::Connect(FakeSession::new())]);
    let supervisor = Supervisor::spawn(
        remote_entry(),
        driver.clone(),
        SupervisorOptions {
            initial_network: NetworkStatus::Offline,
            ..options()
        },
    );
    settle().await;
    assert_eq!(supervisor.state().borrow().phase, SupervisorPhase::Offline);
    assert_eq!(driver.attempts(), 0);
    supervisor.set_network(NetworkStatus::Online);
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
}

#[tokio::test(start_paused = true)]
async fn explicit_retry_tries_through_an_offline_report() {
    let driver = FakeDriver::new(vec![Step::Connect(FakeSession::new())]);
    let supervisor = Supervisor::spawn(
        remote_entry(),
        driver,
        SupervisorOptions {
            initial_network: NetworkStatus::Offline,
            ..options()
        },
    );
    settle().await;
    supervisor.retry_now();
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
}

#[tokio::test(start_paused = true)]
async fn primary_target_ignores_an_offline_report() {
    let primary = ConnectionCatalogEntry::new(
        ConnectionTarget::Primary {
            environment_id: t3rs_contracts::EnvironmentId::new("env"),
            label: "This device".into(),
            http_base_url: "http://127.0.0.1:3773/".into(),
            ws_base_url: "ws://127.0.0.1:3773/".into(),
        },
        None,
    );
    let driver = FakeDriver::new(vec![Step::Connect(FakeSession::new())]);
    let supervisor = Supervisor::spawn(
        primary,
        driver,
        SupervisorOptions {
            initial_network: NetworkStatus::Offline,
            ..options()
        },
    );
    let state = wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    assert_eq!(state.network, NetworkStatus::Unknown);
}

#[tokio::test(start_paused = true)]
async fn healthy_socket_survives_retry_and_wakeups() {
    let session = FakeSession::new();
    let driver = FakeDriver::new(vec![Step::Connect(session.clone())]);
    let supervisor = Supervisor::spawn(remote_entry(), driver.clone(), options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;

    supervisor.retry_now();
    settle().await;
    assert_eq!(session.probes.load(Ordering::SeqCst), 1);
    supervisor.wakeup(ConnectionWakeup::ApplicationActive);
    settle().await;
    assert_eq!(session.probes.load(Ordering::SeqCst), 2);
    // Focus alone never probes.
    supervisor.wakeup(ConnectionWakeup::ApplicationFocused);
    settle().await;
    assert_eq!(session.probes.load(Ordering::SeqCst), 2);

    supervisor.wakeup(ConnectionWakeup::ApplicationActiveProbe);
    let state = wait_for(&supervisor, |state| state.confirmed_resumes == 1).await;
    assert_eq!(state.phase, SupervisorPhase::Connected);
    assert_eq!(state.generation, 1);
    assert_eq!(driver.attempts(), 1);
    assert!(!session.closed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn unanswered_probe_replaces_the_session_with_a_fresh_ladder() {
    let session = FakeSession::new();
    *session.probe.lock().unwrap() = ProbeBehavior::Hang;
    let driver = FakeDriver::new(vec![
        Step::Connect(session.clone()),
        Step::Connect(FakeSession::new()),
    ]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    let started = Instant::now();
    supervisor.retry_now();
    let state = wait_for(&supervisor, |state| {
        state.phase == SupervisorPhase::Connected && state.generation == 2
    })
    .await;
    assert_eq!(started.elapsed(), QUICK_CONNECTION_PROBE_TIMEOUT);
    assert_eq!(state.attempt, 1);
    assert!(session.closed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn foreground_probe_tolerates_one_miss() {
    let session = FakeSession::new();
    *session.probe.lock().unwrap() = ProbeBehavior::Hang;
    let driver = FakeDriver::new(vec![
        Step::Connect(session.clone()),
        Step::Connect(FakeSession::new()),
    ]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    let started = Instant::now();
    supervisor.wakeup(ConnectionWakeup::ApplicationActive);
    wait_for(&supervisor, |state| state.generation == 2).await;
    assert_eq!(started.elapsed(), CONNECTION_PROBE_TIMEOUT * 2);
    assert_eq!(session.probes.load(Ordering::SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn silent_socket_is_replaced_once_the_host_answers() {
    let session = FakeSession::new();
    *session.probe.lock().unwrap() = ProbeBehavior::Hang;
    let driver = FakeDriver::new(vec![
        Step::Connect(session.clone()),
        Step::Connect(FakeSession::new()),
    ]);
    *driver.host.lock().unwrap() = RouteCheck::Answered;
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    let started = Instant::now();
    supervisor.wakeup(ConnectionWakeup::ApplicationActiveProbe);
    wait_for(&supervisor, |state| state.generation == 2).await;
    // A remote route waits out the silent-socket threshold, well before the 15 s probe.
    assert_eq!(started.elapsed(), REMOTE_SILENT_SOCKET_AFTER);
}

#[tokio::test(start_paused = true)]
async fn long_resume_replaces_a_slow_socket() {
    let session = FakeSession::new();
    *session.probe.lock().unwrap() = ProbeBehavior::Hang;
    let driver = FakeDriver::new(vec![
        Step::Connect(session.clone()),
        Step::Connect(FakeSession::new()),
    ]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    let started = Instant::now();
    supervisor.wakeup(ConnectionWakeup::ApplicationActiveLong);
    wait_for(&supervisor, |state| state.generation == 2).await;
    assert_eq!(started.elapsed(), LONG_RESUME_PROBE_TIMEOUT);
}

#[tokio::test(start_paused = true)]
async fn unanswered_request_probes_the_socket() {
    let session = FakeSession::new();
    let driver = FakeDriver::new(vec![Step::Connect(session.clone())]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    // An idle socket is never probed.
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!(session.probes.load(Ordering::SeqCst), 0);
    session.awaiting.store(true, Ordering::SeqCst);
    tokio::time::sleep(UNANSWERED_REQUEST_CHECK_EVERY * 2 + Duration::from_millis(10)).await;
    assert_eq!(session.probes.load(Ordering::SeqCst), 1);
    assert_eq!(
        supervisor.state().borrow().phase,
        SupervisorPhase::Connected
    );
}

#[tokio::test(start_paused = true)]
async fn establishment_times_out() {
    let driver = FakeDriver::new(vec![Step::Hang, Step::Connect(FakeSession::new())]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    let started = Instant::now();
    let state = wait_for_phase(&supervisor, SupervisorPhase::Backoff).await;
    assert_eq!(started.elapsed(), CONNECTION_ESTABLISHMENT_TIMEOUT);
    assert_eq!(
        state
            .last_failure
            .and_then(|failure| failure.transient_reason()),
        Some(ConnectionTransientReason::Timeout)
    );
}

#[tokio::test(start_paused = true)]
async fn wakeup_cuts_backoff_short_and_resets_the_ladder() {
    let driver = FakeDriver::new(vec![
        Step::Fail(transport("one")),
        Step::Fail(transport("two")),
        Step::Fail(transport("three")),
        Step::Fail(transport("four")),
    ]);
    let supervisor = Supervisor::spawn(remote_entry(), driver.clone(), options());
    wait_for(&supervisor, |state| {
        state.phase == SupervisorPhase::Backoff && state.attempt == 3
    })
    .await;
    supervisor.wakeup(ConnectionWakeup::NetworkChanged);
    let state = wait_for(&supervisor, |state| {
        state.phase == SupervisorPhase::Backoff && state.attempt == 1
    })
    .await;
    assert_eq!(state.retry_at, Some(1_000_000 + 1_000));
    assert_eq!(driver.attempts(), 4);
}

#[tokio::test(start_paused = true)]
async fn switches_to_a_better_route_that_became_ready() {
    let saved = entry(vec![
        bearer_route("lan", "http://192.168.1.5:3773/"),
        relay_route(),
    ]);
    let relay_session = FakeSession::new();
    let driver = FakeDriver::new(vec![
        Step::Connect(relay_session.clone()),
        Step::Connect(FakeSession::new()),
    ]);
    let supervisor = Supervisor::spawn(saved, driver.clone(), options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    // Reorder so the live route is no longer first, as when a LAN route is learned.
    supervisor.update_entry(entry(vec![
        bearer_route("lan2", "http://192.168.1.9:3773/"),
        bearer_route("lan", "http://192.168.1.5:3773/"),
        relay_route(),
    ]));
    *driver.preflight.lock().unwrap() = RoutePreflight::Ready;
    tokio::time::sleep(Duration::from_millis(BETTER_ROUTE_CHECK_INTERVAL_MS + 10)).await;
    wait_for(&supervisor, |state| {
        state.phase == SupervisorPhase::Connected && state.generation == 2
    })
    .await;
    assert_eq!(*driver.first_route_ids.lock().unwrap(), ["lan", "lan2"]);
    assert!(relay_session.closed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn dropping_the_supervisor_closes_the_session() {
    let session = FakeSession::new();
    let driver = FakeDriver::new(vec![Step::Connect(session.clone())]);
    let supervisor = Supervisor::spawn(remote_entry(), driver, options());
    wait_for_phase(&supervisor, SupervisorPhase::Connected).await;
    drop(supervisor);
    settle().await;
    assert!(session.closed.load(Ordering::SeqCst));
}
