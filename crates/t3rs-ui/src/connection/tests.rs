use super::supervisor::*;
use super::*;

fn transient() -> ConnectionFailure {
    ConnectionFailure::transient(TransientReason::Transport, "socket closed")
}

fn connect(s: &mut Supervisor, now: u64) -> u64 {
    let generation = s.state().generation;
    s.step(now, Event::Established { generation });
    assert_eq!(s.state().phase, Phase::Connected);
    generation
}

#[test]
fn retry_delay_is_the_jittered_upper_half_of_a_capped_ladder() {
    assert_eq!(retry_delay_ms(0, 0.0), 1_000);
    assert_eq!(retry_delay_ms(0, 1.0), 2_000);
    assert_eq!(retry_delay_ms(1, 0.5), 3_000);
    assert_eq!(retry_delay_ms(20, 0.0), 150_000);
    assert_eq!(retry_delay_ms(40, 1.0), 300_000);
}

#[test]
fn desired_starts_one_attempt_and_stale_answers_change_nothing() {
    let mut s = Supervisor::new(TargetKind::Primary);
    let effects = s.step(0, Event::SetDesired(true));
    assert_eq!(
        effects,
        vec![Effect::StartAttempt {
            generation: 1,
            attempt: 1,
            timeout_ms: 15_000
        }]
    );
    assert_eq!(present(s.state()).phase, PresentedPhase::Connecting);
    assert!(s.step(1, Event::Established { generation: 0 }).is_empty());
    assert_eq!(s.state().phase, Phase::Connecting);
    s.step(
        2,
        Event::Stage {
            generation: 1,
            stage: AttemptStage::Synchronizing,
        },
    );
    assert_eq!(s.state().stage, Some(AttemptStage::Synchronizing));
    connect(&mut s, 3);
    assert_eq!(projection_phase(s.state()), ProjectionPhase::Ready);
}

#[test]
fn failures_back_off_and_only_the_due_timer_retries() {
    let mut s = Supervisor::new(TargetKind::Bearer);
    s.step(0, Event::SetDesired(true));
    let effects = s.step(
        10,
        Event::Failed {
            generation: 1,
            failure: transient(),
            random: 0.0,
        },
    );
    assert!(effects.contains(&Effect::WakeAt {
        generation: 1,
        at_ms: 1_010
    }));
    assert_eq!(s.state().phase, Phase::Backoff);
    assert_eq!(present(s.state()).phase, PresentedPhase::Reconnecting);
    assert!(s.step(500, Event::RetryDue { generation: 1 }).is_empty());
    let effects = s.step(1_010, Event::RetryDue { generation: 1 });
    assert_eq!(
        effects,
        vec![Effect::StartAttempt {
            generation: 2,
            attempt: 2,
            timeout_ms: 15_000
        }]
    );
    let effects = s.step(
        1_020,
        Event::Failed {
            generation: 2,
            failure: transient(),
            random: 0.0,
        },
    );
    assert!(effects.contains(&Effect::WakeAt {
        generation: 2,
        at_ms: 3_020
    }));
}

#[test]
fn first_loss_of_a_live_session_retries_almost_at_once_but_counts() {
    let mut s = Supervisor::new(TargetKind::Bearer);
    s.step(0, Event::SetDesired(true));
    let generation = connect(&mut s, 0);
    let effects = s.step(
        100,
        Event::Failed {
            generation,
            failure: transient(),
            random: 1.0,
        },
    );
    assert!(effects.contains(&Effect::WakeAt {
        generation,
        at_ms: 350
    }));
    s.step(350, Event::RetryDue { generation });
    let generation = connect(&mut s, 400);
    // The second loss inside the stability window is on the ladder.
    let effects = s.step(
        500,
        Event::Failed {
            generation,
            failure: transient(),
            random: 0.0,
        },
    );
    assert!(effects.contains(&Effect::WakeAt {
        generation,
        at_ms: 2_500
    }));
}

#[test]
fn a_stable_session_resets_the_ladder() {
    let mut s = Supervisor::new(TargetKind::Bearer);
    s.step(0, Event::SetDesired(true));
    for _ in 0..3 {
        let generation = s.state().generation;
        s.step(
            0,
            Event::Failed {
                generation,
                failure: transient(),
                random: 0.0,
            },
        );
        s.step(u64::MAX / 2, Event::RetryDue { generation });
    }
    let generation = connect(&mut s, 1_000);
    let effects = s.step(
        1_000 + BACKOFF_RESET_AFTER_MS,
        Event::Failed {
            generation,
            failure: transient(),
            random: 0.0,
        },
    );
    assert!(effects.contains(&Effect::WakeAt {
        generation,
        at_ms: 31_000 + 125
    }));
}

#[test]
fn approval_pending_polls_every_four_seconds_then_joins_the_ladder() {
    let mut s = Supervisor::new(TargetKind::Relay);
    s.step(0, Event::SetDesired(true));
    let pending = ConnectionFailure::transient(TransientReason::ApprovalPending, "Approve 1234");
    for _ in 0..APPROVAL_PENDING_FAST_RETRIES {
        let generation = s.state().generation;
        let effects = s.step(
            0,
            Event::Failed {
                generation,
                failure: pending.clone(),
                random: 0.9,
            },
        );
        assert!(effects.contains(&Effect::WakeAt {
            generation,
            at_ms: 4_000
        }));
        let presented = present(s.state());
        assert!(presented.awaiting_approval);
        assert_eq!(status_text(&presented), "Approve 1234");
        s.step(4_000, Event::RetryDue { generation });
    }
    let generation = s.state().generation;
    let effects = s.step(
        0,
        Event::Failed {
            generation,
            failure: pending,
            random: 0.0,
        },
    );
    // The ladder's first step is 1s; approval never retries faster than 4s.
    assert!(effects.contains(&Effect::WakeAt {
        generation,
        at_ms: 4_000
    }));
}

#[test]
fn blocked_waits_for_an_explicit_signal() {
    let mut s = Supervisor::new(TargetKind::Bearer);
    s.step(0, Event::SetDesired(true));
    let failure = ConnectionFailure::blocked(BlockedReason::Authentication, "Signed out");
    let effects = s.step(
        1,
        Event::Failed {
            generation: 1,
            failure,
            random: 0.0,
        },
    );
    assert_eq!(effects, vec![Effect::CloseSession { generation: 1 }]);
    assert_eq!(s.state().phase, Phase::Blocked);
    assert_eq!(
        status_text(&present(s.state())),
        "Connection failed. Reason: Signed out"
    );
    assert!(s
        .step(2, Event::Wakeup(Wakeup::ApplicationActive))
        .is_empty());
    assert!(s.step(3, Event::Wakeup(Wakeup::NetworkChanged)).is_empty());
    let effects = s.step(4, Event::Wakeup(Wakeup::CredentialsChanged));
    assert!(matches!(
        effects[..],
        [Effect::StartAttempt { generation: 2, .. }]
    ));
}

#[test]
fn unsupported_clients_are_presented_apart_from_errors() {
    let mut s = Supervisor::new(TargetKind::Bearer);
    s.step(0, Event::SetDesired(true));
    let failure = ConnectionFailure::blocked(BlockedReason::Unsupported, "Update required");
    s.step(
        1,
        Event::Failed {
            generation: 1,
            failure,
            random: 0.0,
        },
    );
    assert_eq!(present(s.state()).phase, PresentedPhase::Unsupported);
}

#[test]
fn offline_report_probes_a_live_socket_instead_of_replacing_it() {
    let mut s = Supervisor::new(TargetKind::Bearer);
    s.step(0, Event::SetDesired(true));
    let generation = connect(&mut s, 0);
    let effects = s.step(10, Event::Network(NetworkStatus::Offline));
    assert_eq!(
        effects,
        vec![Effect::Probe {
            generation,
            timeout_ms: 3_000
        }]
    );
    assert_eq!(s.state().phase, Phase::Connected);
    s.step(
        20,
        Event::ProbeFinished {
            generation,
            alive: true,
            random: 0.0,
        },
    );
    assert_eq!(s.state().phase, Phase::Connected);
    assert_eq!(s.state().confirmed_resumes, 0);
    // A failed probe is a lost session, and the network really is down.
    s.step(30, Event::Wakeup(Wakeup::NetworkChanged));
    s.step(
        40,
        Event::ProbeFinished {
            generation,
            alive: false,
            random: 0.0,
        },
    );
    assert_eq!(s.state().phase, Phase::Offline);
    let effects = s.step(50, Event::Network(NetworkStatus::Online));
    assert!(matches!(effects[..], [Effect::StartAttempt { .. }]));
}

#[test]
fn the_primary_target_ignores_offline_reports() {
    let mut s = Supervisor::new(TargetKind::Primary);
    s.step(0, Event::Network(NetworkStatus::Offline));
    let effects = s.step(0, Event::SetDesired(true));
    assert!(matches!(effects[..], [Effect::StartAttempt { .. }]));
    let mut saved = Supervisor::new(TargetKind::Ssh);
    saved.step(0, Event::Network(NetworkStatus::Offline));
    assert!(saved.step(0, Event::SetDesired(true)).is_empty());
    assert_eq!(saved.state().phase, Phase::Offline);
}

#[test]
fn wakeups_reset_backoff_and_only_activation_resubscribes() {
    let mut s = Supervisor::new(TargetKind::Bearer);
    s.step(0, Event::SetDesired(true));
    s.step(
        0,
        Event::Failed {
            generation: 1,
            failure: transient(),
            random: 0.0,
        },
    );
    assert!(s
        .step(1, Event::Wakeup(Wakeup::ApplicationFocused))
        .is_empty());
    let effects = s.step(2, Event::Wakeup(Wakeup::NetworkChanged));
    assert!(matches!(
        effects[..],
        [Effect::StartAttempt { generation: 2, .. }]
    ));
    let generation = connect(&mut s, 3);
    let effects = s.step(4, Event::Wakeup(Wakeup::ApplicationActive));
    assert_eq!(
        effects,
        vec![
            Effect::Resubscribe { generation },
            Effect::Probe {
                generation,
                timeout_ms: 15_000
            }
        ]
    );
    s.step(
        5,
        Event::ProbeFinished {
            generation,
            alive: true,
            random: 0.0,
        },
    );
    assert_eq!(s.state().confirmed_resumes, 1);
    let effects = s.step(6, Event::Wakeup(Wakeup::ApplicationActiveLong));
    assert_eq!(
        effects,
        vec![Effect::Probe {
            generation,
            timeout_ms: 1_500
        }]
    );
}

#[test]
fn undesiring_closes_the_session_and_outdates_its_answers() {
    let mut s = Supervisor::new(TargetKind::Bearer);
    s.step(0, Event::SetDesired(true));
    let effects = s.step(1, Event::SetDesired(false));
    assert_eq!(effects, vec![Effect::CloseSession { generation: 1 }]);
    assert_eq!(s.state().phase, Phase::Available);
    assert!(s.step(2, Event::Established { generation: 1 }).is_empty());
    assert_eq!(s.state().phase, Phase::Available);
}
