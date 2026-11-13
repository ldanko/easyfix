use std::{
    assert_matches,
    num::{NonZeroU8, NonZeroU16},
    time::Duration,
};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::Int,
    fix_str,
};
use rstest::rstest;
use tokio::time;

use super::support::{
    EngineDriver, TimeoutEvent, assert_msg_type, expect_logout, expect_test_request, inbound_logon,
    inbound_logon_with, request_reset_probe,
};
use crate::{
    application::{SessionEndReason, Termination, TimeoutKind},
    initiator::SessionStart,
    io::ControlMsg,
    settings::SessionSettings,
    test_helpers::{self, as_admin},
};

// --- Heartbeat & TestRequest ---

#[test]
fn on_heartbeat_normal() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert_eq!(driver.next_target(), 2);
}

#[rstest]
#[case::matching_id(true, true, false)]
#[case::wrong_id_verified(true, false, true)]
#[case::wrong_id_unverified(false, false, false)]
fn grace_period_heartbeat_verification(
    #[case] verify_id: bool,
    #[case] matching_id: bool,
    #[case] expects_logout: bool,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        verify_test_request_id: verify_id,
        ..Default::default()
    });
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    let probe_id = expect_test_request(&out[0]).test_req_id.into_owned();
    let reply_id = if matching_id {
        probe_id
    } else {
        fix_str!("WRONG_ID").to_owned()
    };

    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, Some(reply_id)))
            .is_empty()
    );

    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    if expects_logout {
        assert_msg_type(&out[0], MsgTypeBase::Logout);
        driver.assert_closing(SessionEndReason::HeartbeatTimeout);
    } else {
        assert_msg_type(&out[0], MsgTypeBase::TestRequest);
        assert!(driver.session_end().is_none());
    }
}

#[test]
fn on_test_request_normal() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::test_request(1, fix_str!("REQ001")));
    assert_eq!(driver.next_target(), 2);

    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Heartbeat(hb) if hb.test_req_id.as_deref() == Some(fix_str!("REQ001"))
    );
}

/// FIX Session Layer 4.5.5: input timeouts send `TestRequest` probes up to
/// `auto_disconnect_after_no_heartbeat`, then escalate to `Logout` with `Text`.
#[rstest]
#[case::default_limit(None, 1)]
#[case::extra_probe(Some(2), 2)]
fn input_timeout_probes_up_to_limit_then_logs_out(
    #[case] configured_limit: Option<u8>,
    #[case] expected_probes: u8,
) {
    let mut settings = SessionSettings::default();
    if let Some(limit) = configured_limit {
        settings.auto_disconnect_after_no_heartbeat = NonZeroU8::new(limit).unwrap();
    }
    let mut driver = EngineDriver::logged_on(settings);

    for _ in 0..expected_probes {
        let out = driver.step_timeout(TimeoutEvent::Input);
        assert_eq!(out.len(), 1);
        assert!(!expect_test_request(&out[0]).test_req_id.is_empty());
        assert!(driver.session_end().is_none());
    }

    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert!(expect_logout(&out[0]).text.is_some());
    driver.assert_closing(SessionEndReason::HeartbeatTimeout);
}

#[test]
fn on_output_timeout_sends_heartbeat_without_test_req_id() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Output);

    assert_eq!(out.len(), 1);
    assert_matches!(as_admin(&out[0]), AdminBase::Heartbeat(hb) if hb.test_req_id.is_none());
}

/// Keep-alive timers stay silent while awaiting the peer's Logon response
/// (Section 4.3.1, Scenario 2S) and start fresh once established.
#[test]
fn keep_alive_timers_are_silent_while_awaiting_the_logon_response() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);

    assert!(driver.step_timeout(TimeoutEvent::Input).is_empty());
    assert!(driver.step_timeout(TimeoutEvent::Output).is_empty());
    assert!(driver.session_end().is_none());

    assert!(driver.step_input(inbound_logon(1)).is_empty());
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());
}

// --- Timers & deadlines ---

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

    // Firing outbound heartbeat rearms outbound_idle to 2*interval, exposing 1.2*interval.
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

    // HeartBtInt = Int::MAX computes 1.2*interval without overflow and stays unarmed.
    let out = driver.step_input(inbound_logon_with(1, Int::MAX, None, None));
    assert_eq!(out.len(), 1);
    assert!(driver.next_deadline().is_none());
    assert!(driver.poll_timeouts().is_empty());

    let out = driver.step_input(test_helpers::heartbeat(3, None));
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);
    assert!(driver.next_deadline().is_none());
    let _ = driver.step_input(test_helpers::sequence_reset(2, 4, true));

    let probe_id = request_reset_probe(&mut driver);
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
    let probe_id = expect_test_request(&out[0]).test_req_id.into_owned();
    let expected_grace = start + Duration::from_secs(24);

    // Ordinary application traffic during grace must not postpone expected_grace.
    time::advance(Duration::from_secs(5)).await;
    assert!(
        driver
            .step_input(test_helpers::new_order_single(1))
            .is_empty()
    );

    time::advance(Duration::from_secs(5)).await;
    let out = driver.poll_timeouts();
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    assert_eq!(driver.next_deadline(), Some(expected_grace));

    // Answering the probe re-anchors inbound silence to now + 12s.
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
    assert_eq!(logout_driver.step_logout(false).len(), 1);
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
    let probe_id = request_reset_probe(&mut driver);
    let probe_started = driver.now();
    let _ = driver.step_input(test_helpers::new_order_single(3));

    // AwaitingProbe holds inbound TestRequests while keeping outbound Heartbeats live.
    time::advance(Duration::from_secs(2)).await;
    let out = driver.poll_timeouts();
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);

    // ProbeSatisfied holds outbound Heartbeats too; closing the gap enters ResetSent (10s).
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

    // Established -> LogoutSent preserves an already-running inbound deadline,
    // while ProbeSatisfied -> LogoutSent restores held keep-alive deadlines.
    let mut active = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: NonZeroU16::new(10),
        auto_disconnect_after_no_logout: Duration::from_secs(30),
        ..Default::default()
    });
    let start = active.now();
    time::advance(Duration::from_secs(5)).await;
    let _ = active.step_logout(false);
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
    let probe_id = request_reset_probe(&mut held);
    let _ = held.step_input(test_helpers::new_order_single(3));
    let _ = held.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    let logout_at = held.now();
    let _ = held.step_logout(false);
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
    let lag_settings = SessionSettings {
        max_outbound_lag: Some(Duration::from_secs(5)),
        ..Default::default()
    };

    let mut immediate = EngineDriver::logged_on(lag_settings.clone());
    assert!(immediate.check_slow_consumer(1, Some(Duration::from_secs(6))));
    immediate.assert_closing(SessionEndReason::SlowConsumer);
    assert!(
        !EngineDriver::logged_on(SessionSettings::default())
            .check_slow_consumer(1, Some(Duration::from_secs(60)))
    );

    let mut driver = EngineDriver::logged_on(lag_settings);
    let probe_id = request_reset_probe(&mut driver);
    assert!(!driver.check_slow_consumer(1, Some(Duration::from_secs(20))));
    time::advance(Duration::from_secs(20)).await;
    assert!(!driver.check_slow_consumer(1, Some(Duration::from_secs(40))));

    let _ = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    let _ = driver.step_input(inbound_logon_with(1, 30, Some(true), None));

    assert!(!driver.check_slow_consumer(1, Some(Duration::from_secs(40))));
    time::advance(Duration::from_secs(4)).await;
    assert!(!driver.check_slow_consumer(1, Some(Duration::from_secs(44))));
    time::advance(Duration::from_secs(1)).await;
    assert!(driver.check_slow_consumer(1, Some(Duration::from_secs(45))));
    driver.assert_closing(SessionEndReason::SlowConsumer);
}
