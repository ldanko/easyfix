use std::{assert_matches, borrow::Cow, num::NonZeroU16};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::{Int, SeqNum},
    fix_str,
    message::HeaderAccess,
};
use rstest::rstest;

use super::support::{
    EngineDriver, TimeoutEvent, assert_logout_text, assert_msg_type, assert_single_resend_request,
    expect_logon, inbound_logon_with, request_reset_probe,
};
use crate::{
    application::{SessionEndReason, Termination, TimeoutKind, ValidationError},
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, FailingStorage, FailureTiming, StorageOp, as_admin, nz_seq},
};

#[rstest]
#[case::with_heartbeats(Some(NonZeroU16::new(30).unwrap()), 30)]
#[case::heartbeats_disabled(None, 0)]
#[tokio::test]
async fn silent_barrier_resets_after_matching_heartbeat_and_resumes_after_ack(
    #[case] heartbeat_interval: Option<NonZeroU16>,
    #[case] expected_heart_bt_int: Int,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval,
        ..Default::default()
    });

    let pre = driver.send_app_order();
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0].msg_seq_num(), 1);

    let probe_id = request_reset_probe(&mut driver);
    assert_eq!(driver.next_sender(), 3);

    // New outbound app sends are held during the barrier.
    assert!(driver.send_app_order().is_empty());
    assert_eq!(driver.handler().app_out_count(), 1);

    // Matching Heartbeat resets storage and emits Logon(141=Y, 34=1).
    let out = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    let logon = expect_logon(&out[0]);
    assert_eq!(logon.reset_seq_num_flag, Some(true));
    assert_eq!(logon.heart_bt_int, expected_heart_bt_int);
    assert_eq!(driver.next_sender(), 2);
    assert_eq!(driver.next_target(), 1);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(2), nz_seq(2))
            .await
            .is_err()
    );

    // App sends remain held until the peer confirms the reset.
    assert!(driver.send_app_order().is_empty());

    // Confirming Logon(141=Y, 34=1) returns to normal traffic.
    assert!(
        driver
            .step_input(inbound_logon_with(
                1,
                expected_heart_bt_int,
                Some(true),
                None
            ))
            .is_empty()
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_sender(), 2);
    assert_eq!(driver.next_target(), 2);

    let post = driver.send_app_order();
    assert_eq!(post.len(), 1);
    assert_eq!(post[0].msg_seq_num(), 2);
}

#[test]
fn barrier_requires_matching_probe_id_even_when_verify_test_request_id_is_false() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        verify_test_request_id: false,
        ..Default::default()
    });
    let probe_id = request_reset_probe(&mut driver);

    // Unsolicited or mismatched Heartbeats do not satisfy the reset barrier.
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert!(
        driver
            .step_input(test_helpers::heartbeat(
                2,
                Some(fix_str!("WRONG").to_owned())
            ))
            .is_empty()
    );
    assert_eq!(driver.next_sender(), 2);
    assert_eq!(driver.next_target(), 3);

    let out = driver.step_input(test_helpers::heartbeat(3, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
}

#[test]
fn in_flight_inbound_gap_heals_normally_before_resetting_storage() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let probe_id = request_reset_probe(&mut driver);

    let out = driver.step_input(test_helpers::new_order_single(2));
    assert_single_resend_request(&out, 1, 1);
    assert!(driver.session_end().is_none());

    assert!(
        driver
            .step_input(test_helpers::heartbeat(3, Some(probe_id)))
            .is_empty()
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_sender(), 3);

    // Retransmitting missing msg 1 drains parked msg 2 and msg 3, then resets.
    let mut missing = test_helpers::new_order_single(1);
    missing.set_poss_dup_flag(Some(true));
    missing.set_orig_sending_time(Some(missing.sending_time()));
    let out = driver.step_input(missing);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
    assert!(driver.session_end().is_none());
    assert_eq!(driver.handler().app_in().len(), 2);
    assert_eq!(driver.handler().app_in()[0].msg_seq_num(), 1);
    assert_eq!(driver.handler().app_in()[1].msg_seq_num(), 2);
    assert_eq!(driver.next_sender(), 2);
    assert_eq!(driver.next_target(), 1);
}

#[test]
fn outbound_resend_request_heals_against_intact_storage_during_barrier() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let order = driver.send_app_order();
    assert_eq!(order.len(), 1);
    assert_eq!(order[0].msg_seq_num(), 1);

    let probe_id = request_reset_probe(&mut driver);

    let replay = driver.step_input(test_helpers::resend_request(1, 1, 1));
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].msg_seq_num(), 1);
    assert_eq!(replay[0].poss_dup_flag(), Some(true));
    assert!(driver.session_end().is_none());

    let out = driver.step_input(test_helpers::heartbeat(2, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
}

#[test]
fn probe_satisfied_waits_for_parked_gap_and_silences_keep_alive() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let probe_id = request_reset_probe(&mut driver);

    let out = driver.step_input(test_helpers::new_order_single(3));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);

    // Probe Heartbeat arrives at seq 1 while seq 2 is still missing.
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, Some(probe_id)))
            .is_empty()
    );
    assert_eq!(driver.next_target(), 2);

    // Keep-alive output stays silent while ProbeSatisfied waits for gap recovery.
    assert!(driver.step_timeout(TimeoutEvent::Output).is_empty());
    assert!(driver.step_timeout(TimeoutEvent::Input).is_empty());

    let out = driver.step_input(test_helpers::new_order_single(2));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
    assert_eq!(driver.handler().app_in().len(), 2);
}

#[test]
fn reset_requested_while_keep_alive_probe_is_outstanding_succeeds() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());

    let ka = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(ka.len(), 1);
    assert_msg_type(&ka[0], MsgTypeBase::TestRequest);

    let probe_id = request_reset_probe(&mut driver);
    assert!(driver.session_end().is_none());

    // Keep-alive input timeout is suppressed while the reset barrier is pending.
    assert!(driver.step_timeout(TimeoutEvent::Input).is_empty());
    assert!(driver.session_end().is_none());

    let out = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
}

#[test]
fn peer_test_request_during_barrier_is_answered_on_old_numbering() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let probe_id = request_reset_probe(&mut driver);

    let out = driver.step_input(test_helpers::test_request(1, fix_str!("PEER-1")));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Heartbeat(h) if h.test_req_id.as_deref() == Some(fix_str!("PEER-1"))
    );

    let out = driver.step_input(test_helpers::heartbeat(2, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
}

#[test]
fn probe_answer_at_seq_num_ceiling_ends_without_resetting() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(SeqNum::MAX - 1);
    let probe_id = request_reset_probe(&mut driver);

    let out = driver.step_input(test_helpers::heartbeat(SeqNum::MAX - 1, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_logout_text(&out[0], fix_str!("Incoming sequence numbers exhausted"));
    driver.assert_closing_reset(SessionEndReason::SeqNumExhausted, false);
    assert_eq!(driver.next_sender(), 3);
    assert_eq!(driver.next_target(), SeqNum::MAX);
}

#[test]
fn probe_timeout_sends_logout_and_leaves_reset_confirmed() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = request_reset_probe(&mut driver);

    let out = driver.step_timeout(TimeoutEvent::Reset);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_logout_text(
        &out[0],
        fix_str!("Sequence number reset preparation timed out (no response to TestRequest)"),
    );
    let end = driver.assert_closing_reset(
        SessionEndReason::Timeout(TimeoutKind::ResetPreparation),
        false,
    );
    assert_matches!(
        end.termination,
        Termination::Timeout(TimeoutKind::ResetPreparation)
    );
    assert_eq!(driver.next_sender(), 3);
}

#[rstest]
#[case::graceful(false)]
#[case::disconnecting(true)]
fn local_logout_cancels_pending_barrier_on_old_numbering(#[case] disconnect: bool) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let probe_id = request_reset_probe(&mut driver);

    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: Some(Cow::Borrowed(fix_str!("Shutdown"))),
        disconnect,
    });
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    if disconnect {
        driver.assert_closing_reset(SessionEndReason::ApplicationForcedDisconnect, false);
    } else {
        // Late probe Heartbeat after graceful Logout does not trigger a reset.
        assert!(
            driver
                .step_input(test_helpers::heartbeat(1, Some(probe_id)))
                .is_empty()
        );
        assert!(driver.session_end().is_none());
        assert_eq!(driver.next_sender(), 3);
        assert_eq!(driver.next_target(), 2);
    }
}

#[test]
fn simultaneous_peer_reset_during_barrier_is_refused_with_seq_num_reset_not_allowed() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });
    let _ = request_reset_probe(&mut driver);

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_logout_text(
        &out[0],
        fix_str!("Simultaneous sequence number reset is not supported"),
    );
    driver.assert_validation_error(1, ValidationError::SeqNumResetNotAllowed);
    assert_eq!(ValidationError::SeqNumResetNotAllowed.tag(), Some(141));
    assert_eq!(ValidationError::SeqNumResetNotAllowed.reject_reason(), None);
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, false);
}

#[test]
fn running_reset_control_is_ignored_when_already_pending_or_not_established() {
    let mut idle = EngineDriver::new(SessionSettings::default());
    assert!(
        idle.step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert!(idle.session_end().is_none());

    let mut sent = EngineDriver::new(SessionSettings::default());
    let _ = sent.open_initiator(SessionStart::Resume);
    assert!(
        sent.step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert!(sent.session_end().is_none());

    let mut established = EngineDriver::logged_on(SessionSettings::default());
    let _ = request_reset_probe(&mut established);
    assert!(
        established
            .step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert_eq!(established.next_sender(), 2);

    let _ = established.step_control(ControlMsg::Disconnect);
    assert!(
        established
            .step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
}

#[rstest]
fn storage_reset_failure_at_barrier_completion_emits_no_logon(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
) {
    let mut storage = FailingStorage::new();
    storage.sender = nz_seq(10);
    storage.target = nz_seq(10);
    let mut driver = EngineDriver::logged_on_with_storage(SessionSettings::default(), storage);
    let probe_id = request_reset_probe(&mut driver);

    driver.storage_mut().fail_on(StorageOp::Reset, 1, timing);
    assert!(
        driver
            .step_input(test_helpers::heartbeat(10, Some(probe_id)))
            .is_empty()
    );
    driver.assert_closing_reset(SessionEndReason::StorageError, false);
}
