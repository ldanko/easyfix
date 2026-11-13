use std::{
    assert_matches,
    num::{NonZeroU8, NonZeroU16},
    time::Duration,
};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::{FixString, Int},
    fix_str,
};
use rstest::rstest;
use tokio::time;

use super::support::{EngineDriver, TimeoutEvent, assert_msg_type};
use crate::{
    application::{EndContext, SessionEndReason, Termination, TimeoutKind},
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, as_admin},
};

// --- Heartbeat ---

#[test]
fn on_heartbeat_normal() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::heartbeat(1, None));
    assert!(out.is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

#[test]
fn on_heartbeat_matching_grace_period() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    // First timeout sends a TestRequest probe.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    let AdminBase::TestRequest(ref tr) = as_admin(&out[0]) else {
        panic!("expected TestRequest");
    };
    let test_req_id = tr.test_req_id.clone().into_owned();

    // Matching Heartbeat clears the outstanding probe.
    let out = driver.step_input(test_helpers::heartbeat(1, Some(test_req_id)));
    assert!(out.is_empty());

    // Next timeout probes again instead of escalating to Logout.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());
}

#[test]
fn on_heartbeat_non_matching_grace_period() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);

    // Heartbeat with a different TestReqID leaves the probe outstanding.
    let out = driver.step_input(test_helpers::heartbeat(
        1,
        Some(fix_str!("WRONG_ID").to_owned()),
    ));
    assert!(out.is_empty());

    // Next timeout escalates to Logout because the probe was never answered.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout))
    );
}

// --- TestRequest ---

#[test]
fn on_test_request_normal() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::test_request(1, fix_str!("REQ001")));
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    let AdminBase::Heartbeat(hb) = as_admin(&out[0]) else {
        panic!("expected Heartbeat");
    };
    assert_eq!(hb.test_req_id.as_deref(), Some(fix_str!("REQ001")));
}

#[test]
fn on_input_timeout_first_call_sends_test_request() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Input);

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    let AdminBase::TestRequest(tr) = as_admin(&out[0]) else {
        panic!("expected TestRequest");
    };
    assert!(!tr.test_req_id.is_empty());
    assert!(driver.session_end().is_none());
}

#[test]
fn on_input_timeout_grace_period_exceeded_sends_logout() {
    // Default posture = the spec's letter (FIX Session Layer 4.5.5): a
    // single unanswered TestRequest probe terminates the session with
    // Logout + Text.
    let mut driver = EngineDriver::logged_on(SessionSettings::default());

    // First timeout: sends TestRequest.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());

    // Second timeout: probe unanswered (count=1 >= limit=1), sends Logout.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let AdminBase::Logout(logout) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert!(
        logout.text.is_some(),
        "Logout should contain text explaining the timeout"
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout))
    );
}

#[test]
fn on_input_timeout_extra_probe_when_configured() {
    // Operator-configured leniency: two probes before giving up.
    let mut driver = EngineDriver::logged_on(SessionSettings {
        auto_disconnect_after_no_heartbeat: const { NonZeroU8::new(2).unwrap() },
        ..Default::default()
    });

    // First timeout: sends TestRequest.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());

    // Second timeout: sends another TestRequest (count=2, limit=2, not yet exceeded).
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());

    // Third timeout: grace period exceeded (count=2 >= limit=2), sends Logout.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout))
    );
}

#[test]
fn on_input_timeout_unverified_heartbeat_keeps_session_alive() {
    // Nothing but `process_heartbeat` and `process_logon` shrinks the grace
    // set. A session that skipped it with verification off would escalate to
    // Logout at the next timeout even though the peer had answered - and
    // repeat that after every reconnect.
    let mut driver = EngineDriver::logged_on(SessionSettings {
        verify_test_request_id: false,
        ..Default::default()
    });

    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);

    // The peer answers with an id matching nothing, which is the case this
    // mode exists for.
    let out = driver.step_input(test_helpers::heartbeat(
        1,
        Some(fix_str!("WRONG_ID").to_owned()),
    ));
    assert!(out.is_empty());

    // Next timeout probes again instead of logging out.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());
}

#[test]
fn on_output_timeout_sends_heartbeat_without_test_req_id() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Output);

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    let AdminBase::Heartbeat(hb) = as_admin(&out[0]) else {
        panic!("expected Heartbeat");
    };
    assert!(hb.test_req_id.is_none());
}

/// Neither keep-alive timer may put a message on the wire before the handshake
/// completes. A `TestRequest<1>` or `Heartbeat<0>` sent while the initiator is
/// still awaiting its Logon response asks a peer to answer for a session that
/// does not exist yet - and if our own `Logon<A>` never reached that peer, the
/// probe arrives as its first message, which puts us straight on its disconnect
/// path (FIX Session Layer Section 4.3.1; Test Cases Scenario 2S). An unanswered Logon
/// is the handshake deadline's job.
#[test]
fn keep_alive_timers_are_silent_while_awaiting_the_logon_response() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);

    assert!(
        driver.step_timeout(TimeoutEvent::Input).is_empty(),
        "nothing may follow the Logon request until the peer answers it"
    );
    assert!(
        driver.step_timeout(TimeoutEvent::Output).is_empty(),
        "nothing may follow the Logon request until the peer answers it"
    );
    assert!(driver.session_end().is_none());

    // Once established, the first input timeout still starts a fresh probe
    // rather than escalating - proving nothing was registered pre-logon.
    assert!(
        driver
            .step_input(test_helpers::logon(
                1,
                fix_str!("TARGET"),
                fix_str!("SENDER")
            ))
            .is_empty()
    );
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());
}

// --- Timers & deadlines ---

const LOGOUT_WAIT: ControlMsg = ControlMsg::Logout {
    session_status: None,
    text: None,
    disconnect: false,
};

fn start_reset_probe(driver: &mut EngineDriver) -> FixString {
    let out = driver.step_control(ControlMsg::ResetRunningSession);
    let AdminBase::TestRequest(tr) = as_admin(&out[0]) else {
        panic!("expected reset probe TestRequest");
    };
    tr.test_req_id.clone().into_owned()
}

#[rstest]
#[case(1, Duration::from_millis(1200))]
#[case(30, Duration::from_secs(36))]
#[case(45, Duration::from_secs(54))]
#[tokio::test(start_paused = true)]
async fn input_timeout_scales_cleanly_without_float_loss(
    #[case] interval_secs: u16,
    #[case] expected_input_timeout: Duration,
) {
    let interval = Duration::from_secs(u64::from(interval_secs));
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: NonZeroU16::new(interval_secs),
        ..Default::default()
    });
    let start = driver.now();
    assert_eq!(driver.next_deadline(), Some(start + interval));

    // Firing outbound heartbeat rearms `outbound_idle` to `2 * interval`,
    // exposing the exact `1.2 * interval` inbound silence deadline.
    time::advance(interval).await;
    let out = driver.poll_timeouts();
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    assert_eq!(driver.next_deadline(), Some(start + expected_input_timeout));

    time::advance(expected_input_timeout.checked_sub(interval).unwrap()).await;
    let out = driver.poll_timeouts();
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
}

#[tokio::test(start_paused = true)]
async fn overflowing_budgets_and_huge_heart_bt_int_leave_deadlines_unarmed() {
    let mut driver = EngineDriver::new(SessionSettings {
        auto_disconnect_after_no_logon_response: Duration::MAX,
        auto_disconnect_after_no_logout: Duration::MAX,
        inbound_recovery_timeout: Duration::MAX,
        running_session_reset_timeout: Duration::MAX,
        accept_reset_in_session: true,
        ..Default::default()
    });
    assert!(driver.next_deadline().is_none());
    assert!(driver.poll_timeouts().is_empty());

    // Adopting `HeartBtInt = Int::MAX` must compute `1.2 * interval` without
    // intermediate overflow and leave keep-alive deadlines unarmed.
    let out = driver.step_input(test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        Int::MAX,
        None,
        None,
    ));
    assert_eq!(out.len(), 1);
    assert!(driver.next_deadline().is_none());
    assert!(driver.poll_timeouts().is_empty());

    let out = driver.step_input(test_helpers::heartbeat(3, None));
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);
    assert!(driver.next_deadline().is_none());
    let _ = driver.step_input(test_helpers::sequence_reset(2, 4, true));

    let probe_id = start_reset_probe(&mut driver);
    assert!(driver.next_deadline().is_none());
    let out = driver.step_input(test_helpers::heartbeat(4, Some(probe_id)));
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert!(driver.next_deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn grace_deadline_ignores_ordinary_input_and_restores_idle_when_answered() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: NonZeroU16::new(10),
        ..Default::default()
    });
    let start = driver.now();

    time::advance(Duration::from_secs(12)).await;
    let out = driver.poll_timeouts();
    let AdminBase::TestRequest(tr) = as_admin(&out[0]) else {
        panic!("expected TestRequest probe");
    };
    let probe_id = tr.test_req_id.clone().into_owned();
    let expected_grace = start + Duration::from_secs(24);

    // Ordinary application traffic during grace must not postpone `expected_grace`.
    time::advance(Duration::from_secs(5)).await;
    assert!(
        driver
            .step_input(test_helpers::new_order_single(1))
            .is_empty()
    );

    // Advance past the 22s outbound heartbeat (`12s` probe write + `10s`) so
    // `next_deadline()` directly exposes the unchanged 24s grace deadline.
    time::advance(Duration::from_secs(5)).await;
    let out = driver.poll_timeouts();
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    assert_eq!(driver.next_deadline(), Some(expected_grace));

    // Answering the probe re-anchors inbound silence to `now + 12s`.
    time::advance(Duration::from_secs(1)).await;
    let answered_at = driver.now();
    assert!(
        driver
            .step_input(test_helpers::heartbeat(2, Some(probe_id)))
            .is_empty()
    );
    time::advance(Duration::from_secs(9)).await;
    let out = driver.poll_timeouts();
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    assert_eq!(
        driver.next_deadline(),
        Some(answered_at + Duration::from_secs(12))
    );
}

#[tokio::test(start_paused = true)]
async fn simultaneous_input_and_output_expiry_delivers_both_and_rearms_strictly_ahead() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: NonZeroU16::new(30),
        ..Default::default()
    });

    time::advance(Duration::from_secs(41)).await;
    let now = driver.now();
    let out = driver.poll_timeouts();

    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert_msg_type(&out[1], MsgTypeBase::Heartbeat);
    assert_eq!(driver.next_deadline(), Some(now + Duration::from_secs(30)));
}

#[tokio::test(start_paused = true)]
async fn zero_duration_one_shot_budgets_disarm_on_expiry_without_hot_looping() {
    let zero_settings = SessionSettings {
        heartbeat_interval: None,
        auto_disconnect_after_no_logon_response: Duration::ZERO,
        auto_disconnect_after_no_logout: Duration::ZERO,
        inbound_recovery_timeout: Duration::ZERO,
        running_session_reset_timeout: Duration::ZERO,
        ..Default::default()
    };

    let mut logon_driver = EngineDriver::new(zero_settings.clone());
    assert_eq!(logon_driver.next_deadline(), Some(logon_driver.now()));
    assert!(logon_driver.poll_timeouts().is_empty());
    assert!(logon_driver.session_end().is_some());
    assert!(logon_driver.next_deadline().is_none());

    // Recovery, reset preparation, and local Logout expire on the immediate
    // post-action check and disarm (`next_deadline() == None`) without hot-looping.
    let mut recovery_driver = EngineDriver::logged_on(zero_settings.clone());
    let out = recovery_driver.step_input(test_helpers::heartbeat(3, None));
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert!(recovery_driver.next_deadline().is_none());

    let mut reset_driver = EngineDriver::logged_on(zero_settings.clone());
    let out = reset_driver.step_control(ControlMsg::ResetRunningSession);
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert!(reset_driver.next_deadline().is_none());

    let mut logout_driver = EngineDriver::logged_on(zero_settings.clone());
    let out = logout_driver.step_control(LOGOUT_WAIT);
    assert_eq!(out.len(), 1);
    assert_matches!(
        logout_driver.session_end().map(|e| &e.termination),
        Some(Termination::Timeout(TimeoutKind::LogoutResponse))
    );
    assert!(logout_driver.next_deadline().is_none());

    let mut peer_close_driver = EngineDriver::logged_on(zero_settings);
    let _ = peer_close_driver.step_input(test_helpers::logout(1));
    assert_eq!(
        peer_close_driver.next_deadline(),
        Some(peer_close_driver.now())
    );
    assert!(peer_close_driver.poll_timeouts().is_empty());
    assert_matches!(
        peer_close_driver.session_end().map(|e| &e.termination),
        Some(Termination::Timeout(TimeoutKind::PeerClose))
    );
    assert!(peer_close_driver.next_deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn reset_and_logout_transitions_preserve_keep_alive_invariants_on_clock() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: NonZeroU16::new(1),
        running_session_reset_timeout: Duration::from_secs(30),
        auto_disconnect_after_no_logon_response: Duration::from_secs(10),
        ..Default::default()
    });
    let probe_id = start_reset_probe(&mut driver);
    let probe_started = driver.now();
    let _ = driver.step_input(test_helpers::new_order_single(3));

    // `AwaitingProbe` holds inbound TestRequests while keeping outbound Heartbeats live.
    time::advance(Duration::from_secs(2)).await;
    let out = driver.poll_timeouts();
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);

    // `ProbeSatisfied` holds outbound Heartbeats too; closing the gap enters `ResetSent` (10s).
    let _ = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    assert_eq!(
        driver.next_deadline(),
        Some(probe_started + Duration::from_secs(30))
    );
    let out = driver.step_input(test_helpers::new_order_single(2));
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_eq!(
        driver.next_deadline(),
        Some(driver.now() + Duration::from_secs(10))
    );

    // `Established -> LogoutSent` preserves an already-running inbound deadline,
    // while `ProbeSatisfied -> LogoutSent` restores held keep-alive deadlines.
    let mut active = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: NonZeroU16::new(10),
        auto_disconnect_after_no_logout: Duration::from_secs(30),
        ..Default::default()
    });
    let start = active.now();
    time::advance(Duration::from_secs(5)).await;
    let _ = active.step_control(LOGOUT_WAIT);
    assert_eq!(
        active.next_deadline(),
        Some(start + Duration::from_secs(12))
    );

    let mut held = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: NonZeroU16::new(1),
        inbound_recovery_timeout: Duration::from_secs(30),
        running_session_reset_timeout: Duration::from_secs(30),
        auto_disconnect_after_no_logout: Duration::from_secs(30),
        ..Default::default()
    });
    let probe_id = start_reset_probe(&mut held);
    let _ = held.step_input(test_helpers::new_order_single(3));
    let _ = held.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    let logout_at = held.now();
    let _ = held.step_control(LOGOUT_WAIT);
    assert_eq!(
        held.next_deadline(),
        Some(logout_at + Duration::from_secs(1))
    );
    time::advance(Duration::from_secs(1)).await;
    let out = held.poll_timeouts();
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    assert_eq!(
        held.next_deadline(),
        Some(logout_at + Duration::from_millis(1200))
    );
}

#[tokio::test(start_paused = true)]
async fn send_grace_grants_one_lag_window_after_held_sends_resume() {
    let lag = Duration::from_secs(5);
    let lag_settings = SessionSettings {
        max_outbound_lag: Some(lag),
        ..Default::default()
    };

    let mut immediate = EngineDriver::logged_on(lag_settings.clone());
    assert!(immediate.check_slow_consumer(1, Some(Duration::from_secs(6))));
    assert_eq!(
        immediate.session_end().map(|e| e.context),
        Some(EndContext::Closing(SessionEndReason::SlowConsumer))
    );
    assert!(
        !EngineDriver::logged_on(SessionSettings::default())
            .check_slow_consumer(1, Some(Duration::from_secs(60)))
    );

    let mut driver = EngineDriver::logged_on(lag_settings);
    let probe_id = start_reset_probe(&mut driver);
    assert!(!driver.check_slow_consumer(1, Some(Duration::from_secs(20))));
    time::advance(Duration::from_secs(20)).await;
    assert!(!driver.check_slow_consumer(1, Some(Duration::from_secs(40))));

    let _ = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    let _ = driver.step_input(test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        Some(true),
        None,
    ));

    assert!(!driver.check_slow_consumer(1, Some(Duration::from_secs(40))));
    time::advance(Duration::from_secs(4)).await;
    assert!(!driver.check_slow_consumer(1, Some(Duration::from_secs(44))));
    time::advance(Duration::from_secs(1)).await;
    assert!(driver.check_slow_consumer(1, Some(Duration::from_secs(45))));
    assert_eq!(
        driver.session_end().map(|e| e.context),
        Some(EndContext::Closing(SessionEndReason::SlowConsumer))
    );
}
