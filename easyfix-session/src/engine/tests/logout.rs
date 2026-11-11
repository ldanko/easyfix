use std::{assert_matches, borrow::Cow, io, num::NonZeroU16};

use easyfix_core::{
    base_messages::{
        AdminBase, LogoutBase, MsgTypeBase, SessionRejectReasonBase, SessionStatusBase,
    },
    basic_types::{FixStr, FixString},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::{Body, BusinessMessageReject, BusinessRejectReason, Header, Message};
use rstest::rstest;
use tokio::time::{Duration, advance};

use super::support::{
    EngineDriver, TimeoutEvent, assert_logout_status, assert_logout_text, assert_msg_type,
    assert_reject, assert_single_resend_request, expect_logout, inbound_logon,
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
    GracefulLogout,
    PeerLogout,
    ValidationRefusal,
    AlreadyLogoutSent,
    PreLogonLogout,
    HeartbeatTimeout,
    InboundRecoveryTimeout,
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
/// checks and acknowledges immediately. Neither consumes the out-of-sequence
/// number, so the whole gap stays recoverable on reconnect.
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
    assert_eq!(driver.next_target(), 1);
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
#[case::graceful_logout(DrainScenario::GracefulLogout, 1, 2, None)]
#[case::peer_logout(DrainScenario::PeerLogout, 1, 2, None)]
#[case::validation_refusal(
    DrainScenario::ValidationRefusal,
    1,
    3,
    Some(SessionEndReason::InvalidCompId)
)]
#[case::already_logout_sent(DrainScenario::AlreadyLogoutSent, 0, 0, None)]
#[case::pre_logon(DrainScenario::PreLogonLogout, 0, 1, None)]
#[case::heartbeat_timeout(
    DrainScenario::HeartbeatTimeout,
    0,
    1,
    Some(SessionEndReason::HeartbeatTimeout)
)]
#[case::inbound_recovery_timeout(
    DrainScenario::InboundRecoveryTimeout,
    0,
    1,
    Some(SessionEndReason::Timeout(TimeoutKind::InboundRecovery))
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
#[tokio::test(start_paused = true)]
async fn fifo_app_drain_before_logout_follows_active_flow_and_timeout_policy(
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
        DrainScenario::InboundRecoveryTimeout => {
            // Open an inbound gap so recovery is active, then stage app.
            let _ = driver.step_input(test_helpers::heartbeat(5, None));
        }
        DrainScenario::ResetPreparationTimeout | DrainScenario::PendingResetLogout => {
            let _ = driver.step_control(ControlMsg::ResetRunningSession);
        }
        DrainScenario::FreshEstablishedLogout
        | DrainScenario::GracefulLogout
        | DrainScenario::PeerLogout
        | DrainScenario::ValidationRefusal
        | DrainScenario::PreLogonLogout => {}
    }

    driver.stage_app_order();
    let out = match scenario {
        DrainScenario::GracefulLogout => driver.step_logout(false),
        DrainScenario::PeerLogout => driver.step_input(test_helpers::logout(1)),
        DrainScenario::ValidationRefusal => {
            let mut bad = test_helpers::new_order_single(1);
            bad.set_sender_comp_id(fix_str!("WRONG").to_owned());
            driver.step_input(bad)
        }
        DrainScenario::HeartbeatTimeout => driver.step_timeout(TimeoutEvent::Input),
        DrainScenario::InboundRecoveryTimeout => {
            let budget = SessionSettings::default().inbound_recovery_timeout;
            advance(budget).await;
            driver.step_timeout(TimeoutEvent::InboundRecovery)
        }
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
    // When app was held back on timeout, finalization archives it in storage.
    if matches!(
        scenario,
        DrainScenario::HeartbeatTimeout
            | DrainScenario::InboundRecoveryTimeout
            | DrainScenario::ResetPreparationTimeout
    ) {
        let seq_before_archive = driver.next_sender();
        driver.step_finalize();
        assert_eq!(driver.next_sender(), seq_before_archive + 1, "{scenario:?}");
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
async fn write_failure_during_disconnect_app_drain_aborts_output_and_archives_remainder() {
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

    // Transport failed, so no further frames are written; finalization
    // archives the second order at seq 2.
    assert!(driver.poll_timeouts().is_empty());
    assert_eq!(driver.handler().admin_out_count(), 0);
    assert_eq!(driver.handler().app_out_count(), 1);

    driver.step_finalize();
    assert_eq!(driver.handler().app_out_count(), 2);
    assert_eq!(driver.next_sender(), 3);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(2), nz_seq(2))
            .await
            .is_ok()
    );
}

/// An application message staged via `Sender::send` inside `on_input_error`
/// during an active `Established` session precedes the engine's `Reject<3>`
/// and `Logout<5>` in strict FIFO order on the same connection, and is not
/// archived for replay on the next connection.
#[tokio::test]
async fn app_message_staged_in_on_input_error_flushes_before_reject_and_logout() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let sender = driver.sender();
    driver.handler_mut().set_on_input_error(move |_| {
        let reject = Box::new(Message {
            header: Header::default(),
            body: Box::new(Body::BusinessMessageReject(BusinessMessageReject {
                ref_seq_num: Some(1),
                ref_msg_type: fix_str!("D").to_owned(),
                business_reject_reason: BusinessRejectReason::Other,
                text: Some(fix_str!("Rejected by application").to_owned()),
                ..Default::default()
            })),
            trailer: Default::default(),
        });
        sender.send(reject).expect("sender open in on_input_error");
    });

    let mut bad_order = test_helpers::new_order_single(1);
    bad_order.set_sender_comp_id(fix_str!("WRONG").to_owned());
    let out = driver.step_input(bad_order);

    assert_eq!(out.len(), 3);
    assert_matches!(*out[0].body, Body::BusinessMessageReject(_));
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_reject(&out[1], 1, Some(49), SessionRejectReasonBase::CompIdProblem);
    assert_eq!(out[1].msg_seq_num(), 2);
    assert_msg_type(&out[2], MsgTypeBase::Logout);
    assert_eq!(out[2].msg_seq_num(), 3);
    driver.assert_closing(SessionEndReason::InvalidCompId);

    // Nothing remains queued to archive under seq 4.
    driver.step_finalize();
    assert_eq!(driver.next_sender(), 4);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(4), nz_seq(4))
            .await
            .is_err()
    );
}

/// Across every active-flow `Logout<5>` path, application messages staged
/// ahead of `Logout<5>` leave first, whereas application messages staged after
/// `Logout<5>` is dequeued stay off the wire (FIX Transport §5.7) and are
/// archived into storage during finalization.
#[rstest]
#[case::disconnecting_logout(0)]
#[case::graceful_logout(1)]
#[case::peer_logout(2)]
#[case::validation_refusal(3)]
#[tokio::test]
async fn logout_acts_as_fifo_barrier_for_subsequent_app_sends(#[case] path: u8) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let sender = driver.sender();
    driver.handler_mut().set_on_admin_msg_out(move |msg| {
        if SessionMessage::msg_type(&*msg) == MsgTypeBase::Logout {
            sender
                .send(test_helpers::new_order_single_with_empty_header())
                .expect("stage post-logout app message");
        }
    });

    driver.stage_app_order();
    let out = match path {
        0 => driver.step_logout(true),
        1 => driver.step_logout(false),
        2 => driver.step_input(test_helpers::logout(1)),
        _ => {
            let mut bad = test_helpers::new_order_single(1);
            bad.set_sender_comp_id(fix_str!("WRONG").to_owned());
            driver.step_input(bad)
        }
    };

    assert_matches!(*out[0].body, Body::NewOrderSingle(_));
    assert_msg_type(out.last().unwrap(), MsgTypeBase::Logout);
    assert_eq!(
        driver.handler().app_out_count(),
        1,
        "post-Logout app message must not leave on the wire (path {path})"
    );
    let next_before_finalize = driver.next_sender();

    driver.step_finalize();
    assert_eq!(driver.next_sender(), next_before_finalize + 1);
    let archived = Message::from_bytes(
        driver
            .storage_mut()
            .fetch(nz_seq(next_before_finalize), nz_seq(next_before_finalize))
            .await
            .expect("post-Logout app message archived"),
    )
    .unwrap();
    assert_matches!(*archived.body, Body::NewOrderSingle(_));
}

/// Entering `LogoutSent` before reaching `Established` accepts only `Logout<5>`
/// (Scenario 1B(e)), skips keep-alive arming, and does not issue `ResendRequest`
/// on a too-high `Logout<5>` (§4.3.1).
#[tokio::test(start_paused = true)]
async fn pre_established_logout_sent_enforces_pre_logon_rules() {
    let settings = SessionSettings {
        heartbeat_interval: Some(NonZeroU16::new(1).unwrap()),
        auto_disconnect_after_no_logout: Duration::from_secs(10),
        ..Default::default()
    };

    // Case 1: inbound Logon or App in pre-established LogoutSent disconnects
    // silently without invoking on_app_msg_in.
    for inbound in [inbound_logon(1), test_helpers::new_order_single(1)] {
        let mut driver = EngineDriver::new(settings.clone());
        let _ = driver.open_initiator(SessionStart::Resume);
        let logout_out = driver.step_logout(false);
        assert_eq!(logout_out.len(), 1);
        assert_msg_type(&logout_out[0], MsgTypeBase::Logout);

        // Short 1s HeartBtInt must NOT fire keep-alive before the 10s Logout deadline.
        advance(Duration::from_secs(5)).await;
        assert!(driver.poll_timeouts().is_empty());

        assert!(driver.step_input(inbound).is_empty());
        assert!(driver.handler().app_in().is_empty());
        driver.assert_closing(SessionEndReason::InvalidLogonState);
    }

    // Case 2: peer Logout with too-high MsgSeqNum closes cleanly without
    // emitting a pre-Logon ResendRequest and leaves NextNumIn untouched.
    let mut driver = EngineDriver::new(settings);
    let _ = driver.open_initiator(SessionStart::Resume);
    let _ = driver.step_logout(false);
    let out = driver.step_input(test_helpers::logout(5));
    assert!(out.is_empty(), "must not emit ResendRequest before Logon");
    assert_eq!(driver.next_target(), 1);
    driver.assert_end_context(EndContext::LocalLogout);
}
