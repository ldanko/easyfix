use std::{assert_matches, borrow::Cow, io};

use easyfix_core::{
    base_messages::{AdminBase, LogoutBase, MsgTypeBase, SessionStatusBase},
    basic_types::{FixStr, FixString},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;
use tokio::time::{Duration, advance};

use super::support::{
    EngineDriver, TimeoutEvent, assert_logout_status, assert_logout_text, assert_msg_type,
    assert_single_resend_request, expect_logout,
};
use crate::{
    application::{EndContext, IoOperation, SessionEndReason, Termination, TimeoutKind},
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, nz_seq},
};

#[derive(Clone, Copy, Debug)]
enum PreLogoutState {
    Idle,
    LogonSent,
    Established,
    PendingReset,
}

#[derive(Clone, Copy, Debug)]
enum DrainScenario {
    FreshEstablishedLogout,
    AlreadyLogoutSent,
    PreLogonLogout,
    HeartbeatTimeout,
    ResetPreparationTimeout,
    PendingResetLogout,
}

#[test]
fn control_logout_produces_logout_with_text() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let text = FixString::from_ascii_lossy(b"Goodbye".to_vec());
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: Some(Cow::Owned(text)),
        disconnect: false,
    });
    assert_eq!(out.len(), 1);
    assert_logout_text(&out[0], fix_str!("Goodbye"));
}

/// Empty `Text(58)` on `Logout<5>` is omitted so serialization never fails.
#[rstest]
fn send_logout_omits_empty_text(
    #[values(Cow::Borrowed(fix_str!("")), Cow::Owned(FixString::default()))] text: Cow<
        'static,
        FixStr,
    >,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: Some(text),
        disconnect: false,
    });
    assert_eq!(out.len(), 1);
    assert_eq!(expect_logout(&out[0]).text, None);

    let bytes = &driver.last_raw_wire()[0];
    assert!(
        !bytes.windows(4).any(|w| w == b"\x0158="),
        "no Text(58) field may reach the wire: {:?}",
        String::from_utf8_lossy(bytes)
    );
}

// --- Logout ---

/// Unsolicited peer `Logout<5>` is acknowledged with `SessionLogoutComplete`,
/// waits for peer close bounded by `auto_disconnect_after_no_logout`, and halts
/// app traffic (Section 4.6, Figure 9; Scenario 13(b)).
#[test]
fn on_logout_request() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let budget = SessionSettings::default().auto_disconnect_after_no_logout;
    let before = driver.now();
    let out = driver.step_input(test_helpers::logout(1));
    let after = driver.now();

    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 2);

    let deadline = driver
        .peer_close_wait()
        .flatten()
        .expect("the wait for the peer's close must be bounded");
    assert!(deadline >= before + budget && deadline <= after + budget);

    assert_eq!(out.len(), 1);
    assert_logout_status(&out[0], SessionStatusBase::SessionLogoutComplete);
    assert!(driver.send_app_order().is_empty());
}

/// Scenario 13(b): peer-close timeout disconnects preserving `RemoteLogout`.
#[test]
fn on_peer_close_timeout_preserves_remote_logout_context() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_input(test_helpers::logout(1));

    assert!(driver.step_timeout(TimeoutEvent::PeerClose).is_empty());
    let end = driver.assert_end_context(EndContext::RemoteLogout);
    assert_matches!(
        end.termination,
        Termination::Timeout(TimeoutKind::PeerClose)
    );
}

/// Local logout request while already awaiting peer close is ignored.
#[test]
fn on_control_logout_while_awaiting_peer_close_is_ignored() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_input(test_helpers::logout(1));

    assert!(driver.step_logout(false).is_empty());
    assert_matches!(driver.peer_close_wait(), Some(Some(_)));
}

/// `verify_logout = true` parks an out-of-sequence peer `Logout<5>` behind a
/// `ResendRequest<2>` (Section 4.6.3); `verify_logout = false` skips header
/// checks and acknowledges immediately.
#[rstest]
#[case::verified(true)]
#[case::unverified(false)]
fn peer_out_of_sequence_logout_respects_verify_logout(#[case] verify_logout: bool) {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        verify_logout,
        ..Default::default()
    });
    let logout = if verify_logout {
        test_helpers::logout(50)
    } else {
        Box::new(Message::from_admin(
            test_helpers::header(50, fix_str!("WRONG"), fix_str!("SENDER")),
            AdminBase::Logout(LogoutBase {
                session_status: None,
                text: None,
            }),
        ))
    };

    let out = driver.step_input(logout);

    if verify_logout {
        assert_single_resend_request(&out, 1, 49);
        assert!(driver.peer_close_wait().is_none());
        assert!(driver.session_end().is_none());
    } else {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
        assert_matches!(driver.peer_close_wait(), Some(Some(_)));
    }
}

#[test]
fn on_logout_response() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_logout(false);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    assert!(driver.step_input(test_helpers::logout(1)).is_empty());
    driver.assert_end_context(EndContext::LocalLogout);
}

#[test]
fn logout_deadline_is_unarmed_when_the_budget_overflows_the_clock() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: None,
        auto_disconnect_after_no_logout: Duration::MAX,
        ..Default::default()
    });
    let out = driver.step_logout(false);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.next_deadline().is_none());
}

#[test]
fn on_logout_timeout_sets_disconnect_no_messages() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    assert!(driver.session_end().is_none());

    assert!(driver.step_timeout(TimeoutEvent::Logout).is_empty());
    assert!(driver.session_end().is_some());
}

#[tokio::test(start_paused = true)]
async fn on_control_logout_arms_deadline_when_written() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: None,
        ..Default::default()
    });
    let budget = SessionSettings::default().auto_disconnect_after_no_logout;
    assert!(driver.next_deadline().is_none());

    advance(budget).await;
    let sent_at = driver.now();
    let out = driver.step_control(ControlMsg::Logout {
        session_status: Some(SessionStatusBase::SessionLogoutComplete.into()),
        text: Some(Cow::Borrowed(fix_str!("Shutting down"))),
        disconnect: false,
    });

    assert_eq!(out.len(), 1);
    assert_logout_text(&out[0], fix_str!("Shutting down"));
    let expected = sent_at.checked_add(budget);
    assert_eq!(driver.next_deadline(), expected);

    // Subsequent admin writes and repeated Logout requests do not extend the deadline.
    advance(Duration::from_secs(1)).await;
    assert_eq!(
        driver
            .step_input(test_helpers::test_request(1, fix_str!("PING")))
            .len(),
        1
    );
    assert!(driver.step_logout(false).is_empty());
    assert_eq!(driver.next_deadline(), expected);
}

#[test]
fn on_control_disconnect_sets_disconnect_no_messages() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.stage_app_order();
    assert!(driver.session_end().is_none());

    assert!(driver.step_control(ControlMsg::Disconnect).is_empty());
    driver.assert_closing(SessionEndReason::ApplicationForcedDisconnect);
}

#[rstest]
fn accepts_app_sends_is_disabled_after_send_logout_from_any_state(
    #[values(
        PreLogoutState::Idle,
        PreLogoutState::LogonSent,
        PreLogoutState::Established,
        PreLogoutState::PendingReset
    )]
    state: PreLogoutState,
) {
    let mut driver = match state {
        PreLogoutState::Established | PreLogoutState::PendingReset => {
            EngineDriver::logged_on(SessionSettings::default())
        }
        PreLogoutState::Idle | PreLogoutState::LogonSent => {
            EngineDriver::new(SessionSettings::default())
        }
    };
    match state {
        PreLogoutState::LogonSent => {
            let _ = driver.open_initiator(SessionStart::Resume);
        }
        PreLogoutState::PendingReset => {
            let _ = driver.step_control(ControlMsg::ResetRunningSession);
        }
        PreLogoutState::Idle | PreLogoutState::Established => {}
    }

    let out = driver.step_logout(false);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    assert!(driver.send_app_order().is_empty());
    assert_eq!(driver.handler().app_out_count(), 0);
}

#[rstest]
#[case::fresh_established(
    DrainScenario::FreshEstablishedLogout,
    1,
    2,
    Some(SessionEndReason::ApplicationForcedDisconnect)
)]
#[case::already_logout_sent(DrainScenario::AlreadyLogoutSent, 0, 0, None)]
#[case::pre_logon(DrainScenario::PreLogonLogout, 0, 1, None)]
#[case::heartbeat_timeout(
    DrainScenario::HeartbeatTimeout,
    0,
    1,
    Some(SessionEndReason::HeartbeatTimeout)
)]
#[case::reset_prep_timeout(
    DrainScenario::ResetPreparationTimeout,
    0,
    1,
    Some(SessionEndReason::Timeout(TimeoutKind::ResetPreparation))
)]
#[case::pending_reset_logout(
    DrainScenario::PendingResetLogout,
    0,
    1,
    Some(SessionEndReason::ApplicationForcedDisconnect)
)]
fn drains_app_sends_before_disconnect_only_for_fresh_established_logout(
    #[case] scenario: DrainScenario,
    #[case] expected_app_out: usize,
    #[case] expected_out_len: usize,
    #[case] expected_reason: Option<SessionEndReason>,
) {
    let mut driver = match scenario {
        DrainScenario::PreLogonLogout => {
            let mut d = EngineDriver::new(SessionSettings::default());
            let _ = d.open_initiator(SessionStart::Resume);
            d
        }
        _ => EngineDriver::logged_on(SessionSettings::default()),
    };
    match scenario {
        DrainScenario::AlreadyLogoutSent => {
            let _ = driver.step_logout(false);
        }
        DrainScenario::HeartbeatTimeout => {
            let _ = driver.step_timeout(TimeoutEvent::Input);
        }
        DrainScenario::ResetPreparationTimeout | DrainScenario::PendingResetLogout => {
            let _ = driver.step_control(ControlMsg::ResetRunningSession);
        }
        DrainScenario::FreshEstablishedLogout | DrainScenario::PreLogonLogout => {}
    }

    driver.stage_app_order();
    let out = match scenario {
        DrainScenario::HeartbeatTimeout => driver.step_timeout(TimeoutEvent::Input),
        DrainScenario::ResetPreparationTimeout => driver.step_timeout(TimeoutEvent::Reset),
        _ => driver.step_logout(true),
    };

    assert_eq!(out.len(), expected_out_len, "{scenario:?}");
    if let Some(last) = out.last() {
        assert_msg_type(last, MsgTypeBase::Logout);
    }
    assert_eq!(
        driver.handler().app_out_count(),
        expected_app_out,
        "{scenario:?}"
    );
    if let Some(reason) = expected_reason {
        driver.assert_closing(reason);
    }
}

#[test]
fn peer_logout_with_overflowing_budget_awaits_peer_close_without_finite_deadline() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        auto_disconnect_after_no_logout: Duration::MAX,
        ..Default::default()
    });

    let out = driver.step_input(test_helpers::logout(1));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(driver.peer_close_wait(), Some(None));
    assert!(driver.next_deadline().is_none());
    assert!(driver.session_end().is_none());

    assert!(driver.poll_timeouts().is_empty());
    assert_eq!(driver.peer_close_wait(), Some(None));
    assert!(driver.session_end().is_none());

    driver.step_transport_error(Termination::PeerClose);
    let end = driver.assert_end_context(EndContext::RemoteLogout);
    assert_matches!(end.termination, Termination::PeerClose);
}

#[tokio::test(start_paused = true)]
async fn expired_logout_deadline_blocks_late_resend_request_and_ends_session() {
    let budget = Duration::from_secs(5);
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: None,
        auto_disconnect_after_no_logout: budget,
        ..Default::default()
    });

    for _ in 0..2 {
        assert_eq!(driver.send_app_order().len(), 1);
    }
    let out = driver.step_logout(false);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    advance(budget).await;
    assert!(
        driver
            .step_input(test_helpers::resend_request(1, 1, 2))
            .is_empty()
    );
    assert!(driver.next_deadline().is_none());
    let end = driver.assert_closing(SessionEndReason::Timeout(TimeoutKind::LogoutResponse));
    assert_matches!(
        end.termination,
        Termination::Timeout(TimeoutKind::LogoutResponse)
    );
}

#[tokio::test]
async fn write_failure_during_disconnect_app_drain_downgrades_mode_and_archives_remainder() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.stage_app_order();
    driver.stage_app_order();
    driver.fail_next_write(io::Error::from(io::ErrorKind::BrokenPipe));

    assert!(driver.step_logout(true).is_empty());
    assert_eq!(driver.handler().app_out_count(), 1);
    assert_eq!(driver.handler().admin_out_count(), 0);

    let end = driver.assert_closing(SessionEndReason::ApplicationForcedDisconnect);
    assert_matches!(
        &end.termination,
        Termination::IoError {
            operation: IoOperation::Write,
            error,
        } if error.kind() == io::ErrorKind::BrokenPipe
    );

    // Subsequent settle flushes only Logout(seq 2); finalization archives second order at seq 3.
    let after_downgrade = driver.poll_timeouts();
    assert_eq!(after_downgrade.len(), 1);
    assert_msg_type(&after_downgrade[0], MsgTypeBase::Logout);
    assert_eq!(after_downgrade[0].msg_seq_num(), 2);
    assert_eq!(driver.handler().app_out_count(), 1);

    driver.step_finalize();
    assert_eq!(driver.handler().app_out_count(), 2);
    assert_eq!(driver.next_sender(), 4);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(3), nz_seq(3))
            .await
            .is_ok()
    );
}
