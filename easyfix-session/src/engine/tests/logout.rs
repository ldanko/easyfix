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

use super::{
    resend_support::assert_single_resend_request,
    support::{EngineDriver, TimeoutEvent, assert_msg_type},
};
use crate::{
    application::{EndContext, IoOperation, SessionEndReason, Termination, TimeoutKind},
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, as_admin, nz_seq},
};

#[derive(Clone, Copy, Debug)]
enum PreLogoutState {
    Idle,
    LogonSent,
    Established,
    PendingReset,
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
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let AdminBase::Logout(logout) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert_eq!(logout.text.as_deref(), Some(fix_str!("Goodbye")));
}

/// The same on `Logout<5>`, where losing the message costs more: Test Cases
/// Scenario 1S(d) makes the Logout the mandatory half of the escalation after
/// an invalid Logon, while the preceding Reject is optional.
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
    let AdminBase::Logout(logout) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert_eq!(logout.text, None, "empty Text(58) must be omitted");

    let bytes = &driver.last_raw_wire()[0];
    assert!(
        !bytes.windows(4).any(|w| w == b"\x0158="),
        "no Text(58) field may reach the wire: {:?}",
        String::from_utf8_lossy(bytes)
    );
}

// --- Logout ---

/// An unsolicited peer `Logout<5>` is acknowledged, and then the connection
/// is the peer's to close: the engine leaves the loop without a disconnect
/// decision and reports a deadline for that close instead (FIX Session Layer
/// Section 4.6, Figure 9; Test Cases Scenario 13(b)). App traffic is over.
#[test]
fn on_logout_request() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let budget = SessionSettings::default().auto_disconnect_after_no_logout;
    let before = driver.now();
    let out = driver.step_input(test_helpers::logout(1));
    let after = driver.now();

    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    let deadline = driver
        .peer_close_wait()
        .flatten()
        .expect("the wait for the peer's close must be bounded");
    assert!(deadline >= before + budget);
    assert!(deadline <= after + budget);

    // Logout acknowledgement on wire.
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let AdminBase::Logout(ref lo) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert_eq!(
        lo.session_status,
        Some(SessionStatusBase::SessionLogoutComplete.into())
    );
    // App traffic is over once peer Logout is acknowledged.
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
}

/// The wait for the peer's close ran out: Scenario 13(b) has the session
/// disconnect and report an error condition, preserving the Logout context.
#[test]
fn on_peer_close_timeout_preserves_remote_logout_context() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_input(test_helpers::logout(1));

    let out = driver.step_timeout(TimeoutEvent::PeerClose);
    assert!(out.is_empty());

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::RemoteLogout)
    );
    assert_matches!(
        driver.session_end().unwrap().termination,
        Termination::Timeout(TimeoutKind::PeerClose)
    );
}

/// A local logout request while the peer's Logout is already acknowledged
/// has nothing to add: a second Logout would only consume a sequence number.
#[test]
fn on_control_logout_while_awaiting_peer_close_is_ignored() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_input(test_helpers::logout(1));

    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });

    assert!(out.is_empty());
    assert_matches!(driver.peer_close_wait(), Some(Some(_)));
}

/// With `verify_logout` (the default) a peer Logout is a message like any
/// other: one ahead of `NextNumIn` is parked behind a `ResendRequest<2>` and
/// answered only once the gap closes (FIX Session Layer Section 4.6.3).
#[test]
fn on_logout_verified_parks_an_out_of_sequence_logout() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());

    let out = driver.step_input(test_helpers::logout(50));

    assert_single_resend_request(&out, 1, 49);
    assert!(driver.peer_close_wait().is_none());
    assert!(driver.session_end().is_none());
}

/// `verify_logout = false` skips the header checks on a peer Logout: the
/// same out-of-sequence Logout, from the wrong CompID even, is acknowledged
/// on the spot - no `ResendRequest<2>`, no `Reject<3>`, no parking.
#[test]
fn on_logout_unverified_acknowledges_whatever_arrives() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        verify_logout: false,
        ..Default::default()
    });
    let logout = Box::new(Message::from_admin(
        test_helpers::header(50, fix_str!("WRONG"), fix_str!("SENDER")),
        AdminBase::Logout(LogoutBase {
            session_status: None,
            text: None,
        }),
    ));

    let out = driver.step_input(logout);

    assert_eq!(out.len(), 1, "nothing but the acknowledgement");
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_matches!(driver.peer_close_wait(), Some(Some(_)));
}

#[test]
fn on_logout_response() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    // No new Logout on wire (we already sent one).
    let out = driver.step_input(test_helpers::logout(1));
    assert!(out.is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::LocalLogout)
    );
}

/// Same as [`logon_deadline_is_unarmed_when_the_budget_overflows_the_clock`],
/// for the Logout budget.
#[test]
fn logout_deadline_is_unarmed_when_the_budget_overflows_the_clock() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: None,
        auto_disconnect_after_no_logout: Duration::MAX,
        ..Default::default()
    });
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.next_deadline().is_none());
}

#[test]
fn on_logout_timeout_sets_disconnect_no_messages() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    assert!(driver.session_end().is_none());

    let out = driver.step_timeout(TimeoutEvent::Logout);

    assert!(driver.session_end().is_some());
    assert!(out.is_empty());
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
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let AdminBase::Logout(logout) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert_eq!(logout.text.as_deref(), Some(fix_str!("Shutting down")));
    let expected = sent_at.checked_add(budget);
    assert_eq!(driver.next_deadline(), expected);

    // Subsequent admin writes and repeated Logout requests must not extend the
    // already-armed response deadline.
    advance(Duration::from_secs(1)).await;
    assert_eq!(
        driver
            .step_input(test_helpers::test_request(1, fix_str!("PING")))
            .len(),
        1
    );
    assert!(
        driver
            .step_control(ControlMsg::Logout {
                session_status: None,
                text: None,
                disconnect: false,
            })
            .is_empty()
    );
    assert_eq!(driver.next_deadline(), expected);
}

#[test]
fn on_control_disconnect_sets_disconnect_no_messages() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    assert!(driver.session_end().is_none());

    let out = driver.step_control(ControlMsg::Disconnect);

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    // Disconnect emits neither staged app messages nor a Logout.
    assert!(out.is_empty());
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

    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    // Outbound app sends are refused after Logout is sent.
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
    assert_eq!(driver.handler().app_out_count(), 0);
}

#[test]
fn drains_app_sends_before_disconnect_only_for_fresh_established_logout() {
    // Fresh disconnecting Logout in Established drains staged app sends before Logout.
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: true,
    });
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(driver.handler().app_out_count(), 1);

    // Disconnecting Logout after already entering LogoutSent does not drain.
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: true,
    });
    assert!(out.is_empty());
    assert_eq!(driver.handler().app_out_count(), 0);

    // Pre-Logon disconnecting Logout does not drain.
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: true,
    });
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(driver.handler().app_out_count(), 0);

    // HeartbeatTimeout does not drain.
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_timeout(TimeoutEvent::Input);
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(driver.handler().app_out_count(), 0);

    // ResetPreparation timeout does not drain staged app sends.
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_control(ControlMsg::ResetRunningSession);
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    let out = driver.step_timeout(TimeoutEvent::Reset);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::Timeout(
            TimeoutKind::ResetPreparation
        )))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(driver.handler().app_out_count(), 0);

    // Disconnecting Logout during a pending reset barrier does not drain staged app sends.
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_control(ControlMsg::ResetRunningSession);
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: true,
    });
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(driver.handler().app_out_count(), 0);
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
    let end = driver.session_end().expect("peer EOF ends session");
    assert_eq!(end.context, EndContext::RemoteLogout);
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
        assert_eq!(
            driver
                .step_send(test_helpers::new_order_single_with_empty_header())
                .len(),
            1
        );
    }
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    advance(budget).await;
    // A late ResendRequest arriving at/after the logout response deadline must
    // not start replay; the expired Logout response budget wins immediately.
    let out = driver.step_input(test_helpers::resend_request(1, 1, 2));
    assert!(out.is_empty());
    assert!(driver.next_deadline().is_none());
    let end = driver.session_end().expect("logout timeout ends session");
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::LogoutResponse))
    );
    assert_matches!(
        end.termination,
        Termination::Timeout(TimeoutKind::LogoutResponse)
    );
}

#[tokio::test]
async fn write_failure_during_disconnect_app_drain_downgrades_mode_and_archives_remainder() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    driver.fail_next_write(io::Error::from(io::ErrorKind::BrokenPipe));

    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: true,
    });
    assert!(out.is_empty());
    assert_eq!(driver.handler().app_out_count(), 1);
    assert_eq!(driver.handler().admin_out_count(), 0);

    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert_matches!(
        &end.termination,
        Termination::IoError {
            operation: IoOperation::Write,
            error,
        } if error.kind() == io::ErrorKind::BrokenPipe
    );

    // Subsequent settle sees FlushAdmin (downgraded from DrainAppThenAdmin): it
    // flushes only the queued Logout at seq 2 without draining the second
    // staged app message, which post-loop finalization then archives at seq 3.
    let after_downgrade = driver.poll_timeouts();
    assert_eq!(after_downgrade.len(), 1);
    assert_msg_type(&after_downgrade[0], MsgTypeBase::Logout);
    assert_eq!(after_downgrade[0].msg_seq_num(), 2);
    assert_eq!(driver.handler().app_out_count(), 1);

    driver.step_finalize();
    assert_eq!(driver.handler().app_out_count(), 2);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 4);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(3), nz_seq(3))
            .await
            .is_ok()
    );
}
