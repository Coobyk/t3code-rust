//! The connection supervisor as a pure state machine.
//!
//! `step` takes one event and the current time and returns the effects the host must
//! perform (open a socket, arm a timer, probe). Timers come back as events, and an
//! answer for a generation the supervisor no longer holds changes nothing.

use super::model::*;
use super::wakeups::Wakeup;

pub const RETRY_BASE_DELAY_MS: u64 = 1_000;
pub const RETRY_MAX_DELAY_MS: u64 = 300_000;
pub const SESSION_LOSS_RETRY_DELAY_MS: u64 = 250;
pub const APPROVAL_PENDING_RETRY_DELAY_MS: u64 = 4_000;
pub const APPROVAL_PENDING_FAST_RETRIES: u32 = 150;
pub const BACKOFF_RESET_AFTER_MS: u64 = 30_000;
pub const CONNECTION_ESTABLISHMENT_TIMEOUT_MS: u64 = 15_000;
pub const CONNECTION_PROBE_TIMEOUT_MS: u64 = 15_000;
pub const QUICK_CONNECTION_PROBE_TIMEOUT_MS: u64 = 3_000;
pub const LONG_RESUME_PROBE_TIMEOUT_MS: u64 = 1_500;

/// `random` is in `[0, 1)`. The delay is the upper half of the ladder step, jittered.
pub fn retry_delay_ms(failure_count: u32, random: f64) -> u64 {
    let step = RETRY_BASE_DELAY_MS.saturating_mul(1u64 << (failure_count + 1).min(32));
    let ceiling = step.min(RETRY_MAX_DELAY_MS) as f64;
    (ceiling / 2.0 + (ceiling / 2.0) * random.clamp(0.0, 1.0)).round() as u64
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The app wants (or no longer wants) this environment connected.
    SetDesired(bool),
    Network(NetworkStatus),
    Wakeup(Wakeup),
    /// The running attempt moved to its next stage.
    Stage {
        generation: u64,
        stage: AttemptStage,
    },
    /// The session received its first server-config snapshot.
    Established {
        generation: u64,
    },
    /// The attempt failed, or the live session was lost. `random` is in `[0, 1)`.
    Failed {
        generation: u64,
        failure: ConnectionFailure,
        random: f64,
    },
    RetryDue {
        generation: u64,
    },
    ProbeFinished {
        generation: u64,
        alive: bool,
        random: f64,
    },
    /// The user asked to try again from a blocked or waiting state.
    RetryNow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Open a session; report back with `Stage`, `Established` or `Failed`.
    StartAttempt {
        generation: u64,
        attempt: u32,
        timeout_ms: u64,
    },
    /// Drop the session of this generation, if any.
    CloseSession { generation: u64 },
    /// Deliver `RetryDue` at this time.
    WakeAt { generation: u64, at_ms: u64 },
    /// Ping the live socket; report back with `ProbeFinished`.
    Probe { generation: u64, timeout_ms: u64 },
    /// Restart durable subscriptions on the live session.
    Resubscribe { generation: u64 },
}

#[derive(Debug, Clone)]
pub struct Supervisor {
    target: TargetKind,
    state: ConnectionState,
    failure_count: u32,
    backoff_failures: u32,
    approval_waits: u32,
    /// When the live session became ready; `None` while not connected.
    connected_at: Option<u64>,
    probing: Option<ProbeKind>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeKind {
    Resume,
    Check,
}

impl Supervisor {
    pub fn new(target: TargetKind) -> Self {
        Self {
            target,
            state: ConnectionState::default(),
            failure_count: 0,
            backoff_failures: 0,
            approval_waits: 0,
            connected_at: None,
            probing: None,
        }
    }

    pub fn state(&self) -> &ConnectionState {
        &self.state
    }

    fn offline(&self) -> bool {
        self.target.trusts_offline_report() && self.state.network == NetworkStatus::Offline
    }

    fn reset_ladder(&mut self) {
        self.failure_count = 0;
        self.backoff_failures = 0;
        self.approval_waits = 0;
    }

    fn start_attempt(&mut self, effects: &mut Vec<Effect>) {
        let previous = self.state.generation;
        if matches!(self.state.phase, Phase::Connecting | Phase::Connected) {
            effects.push(Effect::CloseSession {
                generation: previous,
            });
        }
        self.connected_at = None;
        self.probing = None;
        self.state.generation += 1;
        self.state.attempt += 1;
        self.state.phase = Phase::Connecting;
        self.state.stage = Some(AttemptStage::Preparing);
        self.state.retry_at = None;
        effects.push(Effect::StartAttempt {
            generation: self.state.generation,
            attempt: self.state.attempt,
            timeout_ms: CONNECTION_ESTABLISHMENT_TIMEOUT_MS,
        });
    }

    fn connect_or_wait(&mut self, effects: &mut Vec<Effect>) {
        if self.offline() {
            self.state.phase = Phase::Offline;
            self.state.stage = None;
            self.state.retry_at = None;
        } else {
            self.start_attempt(effects);
        }
    }

    fn fail(
        &mut self,
        now: u64,
        failure: ConnectionFailure,
        random: f64,
        effects: &mut Vec<Effect>,
    ) {
        let established = self.connected_at.is_some();
        if let Some(at) = self.connected_at.take() {
            if now.saturating_sub(at) >= BACKOFF_RESET_AFTER_MS {
                self.reset_ladder();
            }
        }
        self.probing = None;
        self.state.stage = None;
        effects.push(Effect::CloseSession {
            generation: self.state.generation,
        });
        let reason = failure.reason.clone();
        let approval = failure.is_approval_pending();
        self.state.last_failure = Some(failure);
        if let FailureReason::Blocked(_) = reason {
            self.state.phase = Phase::Blocked;
            self.state.retry_at = None;
            return;
        }
        // The first loss of a live session retries almost at once; the ladder still
        // counts it, so a host that keeps dropping sessions backs off.
        let first_loss = established && self.failure_count == 0;
        self.failure_count += 1;
        if approval {
            self.approval_waits += 1;
        }
        let awaiting_approval = approval && self.approval_waits <= APPROVAL_PENDING_FAST_RETRIES;
        if !awaiting_approval {
            self.backoff_failures += 1;
        }
        let delay = if awaiting_approval {
            APPROVAL_PENDING_RETRY_DELAY_MS
        } else if first_loss {
            (SESSION_LOSS_RETRY_DELAY_MS as f64 * (0.5 + random.clamp(0.0, 1.0) / 2.0)).round()
                as u64
        } else if approval {
            APPROVAL_PENDING_RETRY_DELAY_MS.max(retry_delay_ms(self.backoff_failures - 1, random))
        } else {
            retry_delay_ms(self.backoff_failures - 1, random)
        };
        if self.offline() {
            self.state.phase = Phase::Offline;
            self.state.retry_at = None;
            return;
        }
        self.state.phase = Phase::Backoff;
        self.state.retry_at = Some(now + delay);
        effects.push(Effect::WakeAt {
            generation: self.state.generation,
            at_ms: now + delay,
        });
    }

    fn probe(&mut self, kind: ProbeKind, timeout_ms: u64, effects: &mut Vec<Effect>) {
        // A running probe keeps its own deadline.
        if self.probing.is_some() {
            if kind == ProbeKind::Resume {
                self.probing = Some(ProbeKind::Resume);
            }
            return;
        }
        self.probing = Some(kind);
        effects.push(Effect::Probe {
            generation: self.state.generation,
            timeout_ms,
        });
    }

    pub fn step(&mut self, now: u64, event: Event) -> Vec<Effect> {
        let mut effects = Vec::new();
        match event {
            Event::SetDesired(true) => {
                if self.state.desired {
                    return effects;
                }
                self.state.desired = true;
                self.state.attempt = 0;
                self.state.last_failure = None;
                self.reset_ladder();
                self.connect_or_wait(&mut effects);
            }
            Event::SetDesired(false) => {
                if !self.state.desired {
                    return effects;
                }
                effects.push(Effect::CloseSession {
                    generation: self.state.generation,
                });
                let generation = self.state.generation + 1;
                self.state = ConnectionState {
                    network: self.state.network,
                    generation,
                    confirmed_resumes: self.state.confirmed_resumes,
                    ..ConnectionState::default()
                };
                self.connected_at = None;
                self.probing = None;
                self.reset_ladder();
            }
            Event::Network(network) => {
                if self.state.network == network {
                    return effects;
                }
                self.state.network = network;
                if !self.state.desired {
                    return effects;
                }
                match (network, self.state.phase) {
                    // The report may be wrong: ask the socket before replacing it.
                    (NetworkStatus::Offline, Phase::Connected) => self.probe(
                        ProbeKind::Check,
                        QUICK_CONNECTION_PROBE_TIMEOUT_MS,
                        &mut effects,
                    ),
                    (NetworkStatus::Offline, Phase::Connecting | Phase::Backoff)
                        if self.target.trusts_offline_report() =>
                    {
                        effects.push(Effect::CloseSession {
                            generation: self.state.generation,
                        });
                        self.state.generation += 1;
                        self.state.phase = Phase::Offline;
                        self.state.stage = None;
                        self.state.retry_at = None;
                    }
                    (NetworkStatus::Online | NetworkStatus::Unknown, Phase::Offline) => {
                        self.start_attempt(&mut effects)
                    }
                    _ => {}
                }
            }
            Event::Wakeup(reason) => {
                if !reason.reaches_supervisor() || !self.state.desired {
                    return effects;
                }
                if reason.resets_retry_backoff() {
                    self.reset_ladder();
                }
                match self.state.phase {
                    Phase::Backoff => self.start_attempt(&mut effects),
                    Phase::Blocked if reason == Wakeup::CredentialsChanged => {
                        self.reset_ladder();
                        self.start_attempt(&mut effects)
                    }
                    Phase::Connected if reason == Wakeup::CredentialsChanged => {
                        self.start_attempt(&mut effects)
                    }
                    Phase::Connected => {
                        if reason.should_resubscribe() {
                            effects.push(Effect::Resubscribe {
                                generation: self.state.generation,
                            });
                        }
                        match reason {
                            Wakeup::ApplicationActiveLong => self.probe(
                                ProbeKind::Resume,
                                LONG_RESUME_PROBE_TIMEOUT_MS,
                                &mut effects,
                            ),
                            Wakeup::ApplicationActive | Wakeup::ApplicationActiveProbe => self
                                .probe(
                                    ProbeKind::Resume,
                                    CONNECTION_PROBE_TIMEOUT_MS,
                                    &mut effects,
                                ),
                            Wakeup::NetworkChanged => self.probe(
                                ProbeKind::Check,
                                QUICK_CONNECTION_PROBE_TIMEOUT_MS,
                                &mut effects,
                            ),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Event::Stage { generation, stage } => {
                if generation == self.state.generation && self.state.phase == Phase::Connecting {
                    self.state.stage = Some(stage);
                }
            }
            Event::Established { generation } => {
                if generation != self.state.generation || self.state.phase != Phase::Connecting {
                    return effects;
                }
                self.state.phase = Phase::Connected;
                self.state.stage = None;
                self.state.last_failure = None;
                self.state.retry_at = None;
                self.connected_at = Some(now);
            }
            Event::Failed {
                generation,
                failure,
                random,
            } => {
                if generation != self.state.generation
                    || !matches!(self.state.phase, Phase::Connecting | Phase::Connected)
                {
                    return effects;
                }
                self.fail(now, failure, random, &mut effects);
            }
            Event::RetryDue { generation } => {
                if generation != self.state.generation || self.state.phase != Phase::Backoff {
                    return effects;
                }
                if self.state.retry_at.is_some_and(|at| now < at) {
                    return effects;
                }
                self.start_attempt(&mut effects);
            }
            Event::ProbeFinished {
                generation,
                alive,
                random,
            } => {
                if generation != self.state.generation || self.state.phase != Phase::Connected {
                    return effects;
                }
                let Some(kind) = self.probing.take() else {
                    return effects;
                };
                if alive {
                    if kind == ProbeKind::Resume {
                        self.state.confirmed_resumes += 1;
                    }
                } else {
                    let failure = ConnectionFailure::transient(
                        TransientReason::Timeout,
                        "The connection stopped responding.",
                    );
                    self.fail(now, failure, random, &mut effects);
                }
            }
            Event::RetryNow => {
                if !self.state.desired {
                    return effects;
                }
                match self.state.phase {
                    Phase::Blocked | Phase::Backoff | Phase::Offline => {
                        self.reset_ladder();
                        self.start_attempt(&mut effects);
                    }
                    _ => {}
                }
            }
        }
        effects
    }
}
