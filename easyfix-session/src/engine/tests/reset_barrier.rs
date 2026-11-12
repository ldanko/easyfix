use std::{assert_matches, borrow::Cow, num::NonZeroU16};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::{FixString, Int, SeqNum},
    fix_str,
    message::{HeaderAccess, SessionMessage},
    serializer::SerializeError,
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, RecordedInputError, TimeoutEvent, assert_msg_type};
use crate::{
    application::{EndContext, SessionEndReason, Termination, TimeoutKind, ValidationError},
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{
        self, FailingStorage, FailureTiming, SerializeErrorSnapshot, StorageOp, as_admin, nz_seq,
    },
};

#[track_caller]
fn request_reset_probe<S: MessagesStorage>(driver: &mut EngineDriver<S>) -> FixString {
    let out = driver.step_control(ControlMsg::ResetRunningSession);
    assert_eq!(out.len(), 1);
    let AdminBase::TestRequest(tr) = as_admin(&out[0]) else {
        panic!("expected reset probe TestRequest, got {:?}", out[0]);
    };
    tr.test_req_id.into_owned()
}

fn peer_reset_logon(seq: SeqNum, heart_bt_int: Int) -> Box<Message> {
    test_helpers::logon_with_options(
        seq,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        heart_bt_int,
        Some(true),
        None,
    )
}

#[rstest]
#[case::with_heartbeats(Some(NonZeroU16::new(30).unwrap()), 30)]
#[case::heartbeats_disabled(None, 0)]
#[tokio::test]
async fn silent_barrier_resets_after_matching_heartbeat_and_resumes_after_ack(
    #[case] heartbeat_interval: Option<NonZeroU16>,
    #[case] expected_heart_bt_int: Int,
) {
    let settings = SessionSettings {
        heartbeat_interval,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);

    // Populate old-epoch history before requesting the reset.
    let pre = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0].msg_seq_num(), 1);

    let probe_id = request_reset_probe(&mut driver);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 3);

    // New outbound app sends are held during the barrier.
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
    assert_eq!(driver.handler().app_out_count(), 1);

    // Matching Heartbeat resets storage and emits Logon(141=Y, 34=1).
    let out = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l)
            if l.reset_seq_num_flag == Some(true) && l.heart_bt_int == expected_heart_bt_int
    );
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
    // Old-epoch record at seq 2 was discarded by reset.
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(2), nz_seq(2))
            .await
            .is_err()
    );

    // App sends remain held until the peer confirms the reset.
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );

    // Confirming Logon(141=Y, 34=1) returns to normal traffic.
    let out = driver.step_input(peer_reset_logon(1, expected_heart_bt_int));
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    let post = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert_eq!(post.len(), 1);
    assert_eq!(post[0].msg_seq_num(), 2);
}

#[test]
fn barrier_requires_matching_probe_id_even_when_verify_test_request_id_is_false() {
    let settings = SessionSettings {
        verify_test_request_id: false,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);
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
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 3);

    // Matching ID satisfies the barrier and triggers Logon(141=Y, 34=1).
    let out = driver.step_input(test_helpers::heartbeat(3, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true)
    );
}

#[test]
fn in_flight_inbound_gap_heals_normally_before_resetting_storage() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let probe_id = request_reset_probe(&mut driver);

    // Peer msg 1 is lost; msg 2 (app) and msg 3 (probe Heartbeat) arrive out of order.
    let out = driver.step_input(test_helpers::new_order_single(2));
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::ResendRequest(rr) if rr.begin_seq_no == 1 && rr.end_seq_no == 1
    );
    assert!(driver.session_end().is_none());

    let out = driver.step_input(test_helpers::heartbeat(3, Some(probe_id)));
    assert!(
        out.is_empty(),
        "parked probe Heartbeat must wait for the gap"
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 3);

    // Retransmitting missing msg 1 drains parked msg 2 and msg 3, then resets.
    let mut missing = test_helpers::new_order_single(1);
    missing.set_poss_dup_flag(Some(true));
    missing.set_orig_sending_time(Some(missing.sending_time()));
    let out = driver.step_input(missing);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true)
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.handler().app_in().len(), 2);
    assert_eq!(driver.handler().app_in()[0].msg_seq_num(), 1);
    assert_eq!(driver.handler().app_in()[1].msg_seq_num(), 2);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
}

#[test]
fn outbound_resend_request_heals_against_intact_storage_during_barrier() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let order = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert_eq!(order.len(), 1);
    assert_eq!(order[0].msg_seq_num(), 1);

    let probe_id = request_reset_probe(&mut driver);

    // Peer requests replay of seq 1 before answering the probe.
    let replay = driver.step_input(test_helpers::resend_request(1, 1, 1));
    assert_eq!(replay.len(), 1);
    assert_eq!(replay[0].msg_seq_num(), 1);
    assert_eq!(replay[0].poss_dup_flag(), Some(true));
    assert!(driver.session_end().is_none());

    // Now the peer answers the probe; reset completes cleanly.
    let out = driver.step_input(test_helpers::heartbeat(2, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true)
    );
}

#[test]
fn probe_satisfied_waits_for_parked_gap_and_silences_keep_alive() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let probe_id = request_reset_probe(&mut driver);

    // Park msg 3 (opening gap 1..=2).
    let out = driver.step_input(test_helpers::new_order_single(3));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);

    // Probe Heartbeat arrives in sequence at seq 1 while seq 2 is still missing
    // and seq 3 is parked: ProbeSatisfied must NOT reset storage yet.
    let out = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    assert!(out.is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    // While ProbeSatisfied waits for gap recovery, keep-alive output stays silent.
    assert!(driver.step_timeout(TimeoutEvent::Output).is_empty());
    assert!(driver.step_timeout(TimeoutEvent::Input).is_empty());

    // Closing the gap at seq 2 drains parked seq 3 and completes the reset.
    let out = driver.step_input(test_helpers::new_order_single(2));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true)
    );
    assert_eq!(driver.handler().app_in().len(), 2);
}

#[test]
fn reset_requested_while_keep_alive_probe_is_outstanding_succeeds() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());

    // Trigger an ordinary keep-alive TestRequest first.
    let ka = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(ka.len(), 1);
    assert_msg_type(&ka[0], MsgTypeBase::TestRequest);

    // Requesting a running reset no longer aborts; it sends the barrier probe.
    let probe_id = request_reset_probe(&mut driver);
    assert!(driver.session_end().is_none());

    // Keep-alive input timeout is suppressed while the reset barrier is pending.
    assert!(driver.step_timeout(TimeoutEvent::Input).is_empty());
    assert!(driver.session_end().is_none());

    // Answering the reset probe transitions to ResetSent cleanly.
    let out = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true)
    );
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
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true)
    );
}

#[test]
fn probe_answer_at_seq_num_ceiling_ends_without_resetting() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    let probe_id = request_reset_probe(&mut driver);

    let out = driver.step_input(test_helpers::heartbeat(SeqNum::MAX - 1, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref() == Some(fix_str!("Incoming sequence numbers exhausted"))
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::SeqNumExhausted)
    );
    assert!(!end.reset_unconfirmed);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 3);
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        SeqNum::MAX
    );
}

#[test]
fn probe_timeout_sends_logout_and_leaves_reset_confirmed() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = request_reset_probe(&mut driver);

    let out = driver.step_timeout(TimeoutEvent::Reset);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref()
                == Some(fix_str!(
                    "Sequence number reset preparation timed out (no response to TestRequest)"
                ))
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::ResetPreparation))
    );
    assert_matches!(
        end.termination,
        Termination::Timeout(TimeoutKind::ResetPreparation)
    );
    assert!(!end.reset_unconfirmed);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 3);
}

#[test]
fn probe_serialize_error_ends_established_session_immediately() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().set_on_admin_msg_out(|msg| {
        if SessionMessage::msg_type(msg) == MsgTypeBase::TestRequest {
            msg.set_sender_comp_id(FixString::default());
        }
    });

    let out = driver.step_control(ControlMsg::ResetRunningSession);
    assert!(out.is_empty());
    assert_eq!(driver.handler().output_errors().len(), 1);
    assert_eq!(
        driver.handler().output_errors()[0].error,
        SerializeErrorSnapshot::EmptyValue
    );
    let end = driver.session_end().unwrap();
    assert_eq!(end.context, EndContext::Established);
    assert_matches!(
        end.termination,
        Termination::SerializeError(SerializeError::EmptyValue)
    );
    assert!(!end.reset_unconfirmed);
}

#[rstest]
#[case::graceful(false)]
#[case::disconnecting(true)]
#[test]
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
        let end = driver.session_end().unwrap();
        assert_eq!(
            end.context,
            EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect)
        );
        assert!(!end.reset_unconfirmed);
    } else {
        // Late probe Heartbeat after graceful Logout does not trigger a reset.
        let out = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
        assert!(out.is_empty());
        assert!(driver.session_end().is_none());
        assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 3);
        assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    }
}

#[test]
fn simultaneous_peer_reset_during_barrier_is_refused_with_seq_num_reset_not_allowed() {
    let settings = SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);
    let _ = request_reset_probe(&mut driver);

    let out = driver.step_input(peer_reset_logon(1, 30));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref() == Some(fix_str!("Simultaneous sequence number reset is not supported"))
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::SeqNumResetNotAllowed,
            ..
        }]
    );
    assert_eq!(ValidationError::SeqNumResetNotAllowed.tag(), Some(141));
    assert_eq!(ValidationError::SeqNumResetNotAllowed.reject_reason(), None);
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(!end.reset_unconfirmed);
}

#[test]
fn running_reset_control_is_ignored_when_already_pending_or_not_established() {
    // Idle
    let mut idle = EngineDriver::new(SessionSettings::default());
    assert!(
        idle.step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert!(idle.session_end().is_none());

    // LogonSent
    let mut sent = EngineDriver::new(SessionSettings::default());
    let _ = sent.open_initiator(SessionStart::Resume);
    assert!(
        sent.step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert!(sent.session_end().is_none());

    // Already pending barrier: repeated request is ignored without emitting a second probe.
    let mut established = EngineDriver::logged_on(SessionSettings::default());
    let _ = request_reset_probe(&mut established);
    assert!(
        established
            .step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert_eq!(established.storage().next_sender_msg_seq_num().get(), 2);

    // Already disconnecting: ignored.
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
    let out = driver.step_input(test_helpers::heartbeat(10, Some(probe_id)));
    assert!(out.is_empty());
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::StorageError)
    );
    assert!(!end.reset_unconfirmed);
}
