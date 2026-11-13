use std::{assert_matches, borrow::Cow, num::NonZeroU16};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    basic_types::{FixStr, Int, SeqNum},
    deserializer::{DeserializeErrorKind, GarbledReason},
    fix_str,
    message::{DeserializeError, HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, RecordedInputError, TimeoutEvent, assert_msg_type};
use crate::{
    application::{
        EndContext, InputAction, SessionEndReason, Termination, TimeoutKind, ValidationError,
    },
    engine::supports_seq_num_reset,
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{
        self, CountedResetMessage, FailingStorage, FailureTiming, StorageOp, as_admin, nz_seq,
    },
};

#[track_caller]
fn start_running_reset_sent(settings: SessionSettings) -> EngineDriver {
    let mut driver = EngineDriver::logged_on(settings);
    let out = driver.step_control(ControlMsg::ResetRunningSession);
    assert_eq!(out.len(), 1);
    let AdminBase::TestRequest(tr) = as_admin(&out[0]) else {
        panic!("expected reset probe TestRequest");
    };
    let probe_id = tr.test_req_id.into_owned();
    let out = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true)
    );
    driver
}

fn peer_reset_ack(
    seq: SeqNum,
    heart_bt_int: Int,
    reset_flag: Option<bool>,
    next_expected: Option<SeqNum>,
) -> Box<Message> {
    test_helpers::logon_with_options(
        seq,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        heart_bt_int,
        reset_flag,
        next_expected,
    )
}

#[test]
fn reset_support_checks_the_converted_logon() {
    let settings = SessionSettings::default();
    assert!(!supports_seq_num_reset::<CountedResetMessage>(&settings));
    assert!(supports_seq_num_reset::<Message>(&settings));
}

#[rstest]
fn initial_reset_storage_failure_emits_no_logon(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
) {
    let mut storage = FailingStorage::new();
    storage.sender = nz_seq(40);
    storage.target = nz_seq(40);
    storage.fail_on(StorageOp::Reset, 1, timing);
    let mut driver = EngineDriver::with_storage(SessionSettings::default(), storage);

    let out = driver.open_initiator(SessionStart::Reset);
    assert!(out.is_empty());
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::StorageError)
    );
    assert!(!end.reset_unconfirmed);
}

#[rstest]
#[case::resume(SessionStart::Resume, 5, None)]
#[case::reset(SessionStart::Reset, 1, Some(true))]
#[test]
fn open_initiator_selects_stored_or_reset_numbering(
    #[case] start: SessionStart,
    #[case] expected_seq: SeqNum,
    #[case] expected_flag: Option<bool>,
) {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(5))
        .unwrap();
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(7))
        .unwrap();

    let out = driver.open_initiator(start);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), expected_seq);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l)
            if l.reset_seq_num_flag == expected_flag
                && l.next_expected_msg_seq_num == Some(if start == SessionStart::Reset { 1 } else { 7 })
    );
}

#[test]
fn reset_sent_confirms_and_checks_tag_789_against_current_sender_counter() {
    let settings = SessionSettings {
        heartbeat_interval: Some(NonZeroU16::new(20).unwrap()),
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    };
    let mut driver = start_running_reset_sent(settings);

    // Valid ACK with 789=2 (equal to current next_sender=2) succeeds.
    let out = driver.step_input(peer_reset_ack(1, 20, Some(true), Some(2)));
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    // Too-high 789 (> next_sender=2) refuses before confirmation.
    let mut driver = start_running_reset_sent(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    let out = driver.step_input(peer_reset_ack(1, 30, Some(true), Some(3)));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::InvalidNextExpectedMsgSeqNum { next_sender: 2 },
            ..
        }]
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(end.reset_unconfirmed);
}

#[test]
fn reset_sent_timeout_ends_with_logon_timeout_and_reset_unconfirmed() {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Reset);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref() == Some(fix_str!("Sequence number reset not acknowledged"))
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::Logon))
    );
    assert_matches!(end.termination, Termination::Timeout(TimeoutKind::Logon));
    assert!(end.reset_unconfirmed);
}

#[test]
fn reset_timeout_outside_a_reset_has_no_effect() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    assert!(driver.step_timeout(TimeoutEvent::Reset).is_empty());
    assert!(driver.session_end().is_none());
}

#[rstest]
#[case::missing_flag(1, None)]
#[case::flag_false(1, Some(false))]
#[case::wrong_seq(2, Some(true))]
#[test]
fn invalid_reset_ack_is_refused_with_invalid_seq_num_reset(
    #[case] seq: SeqNum,
    #[case] reset_flag: Option<bool>,
) {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let out = driver.step_input(peer_reset_ack(seq, 30, reset_flag, None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref()
                == Some(fix_str!(
                    "Sequence number reset acknowledgement requires ResetSeqNumFlag=Y and MsgSeqNum=1"
                ))
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::InvalidSeqNumReset,
            ..
        }]
    );
    assert_eq!(ValidationError::InvalidSeqNumReset.tag(), None);
    assert_eq!(ValidationError::InvalidSeqNumReset.reject_reason(), None);
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(end.reset_unconfirmed);
}

#[test]
fn retransmitted_logon_cannot_acknowledge_a_local_reset() {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let mut ack = peer_reset_ack(1, 30, Some(true), None);
    ack.set_poss_dup_flag(Some(true));
    ack.set_orig_sending_time(Some(ack.sending_time()));

    let out = driver.step_input(ack);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref()
                == Some(fix_str!("Retransmitted Logon cannot acknowledge sequence number reset"))
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::InvalidSeqNumReset,
            ..
        }]
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(end.reset_unconfirmed);
}

#[rstest]
#[case::app_message(test_helpers::new_order_single(5), fix_str!("Unexpected MsgType(D) during sequence number reset"))]
#[case::heartbeat(test_helpers::heartbeat(1, None), fix_str!("Unexpected Heartbeat(0) during sequence number reset"))]
#[test]
fn unexpected_message_during_reset_sent_emits_logout_and_unexpected_message_error(
    #[case] msg: Box<Message>,
    #[case] expected_text: &'static FixStr,
) {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let out = driver.step_input(msg);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l) if l.text.as_deref() == Some(expected_text)
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::UnexpectedMessage,
            ..
        }]
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(end.reset_unconfirmed);
}

#[test]
fn undecodable_messages_during_reset_sent_preserve_state_and_unknown_type_rules() {
    // Known non-Logon/Logout type with recovered header -> Stage 2 Logout only, no Reject.
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let err = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(1),
        Some(55),
        SessionRejectReasonBase::RequiredTagMissing,
    );
    let out = driver.step_deserialize_error(err);
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref() == Some(fix_str!("Unexpected MsgType(D) during sequence number reset"))
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(end.reset_unconfirmed);

    // Unknown MsgType without recovered header ALSO fails Stage 2 unconditionally:
    // single Logout naming MsgType(ZZ), no Reject<3>, no callback notification.
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let err = DeserializeError {
        kind: DeserializeErrorKind::Reject {
            msg_type: Some(fix_str!("ZZ").to_owned()),
            seq_num: 1,
            tag: Some(35),
            reason: SessionRejectReasonBase::InvalidMsgType.into(),
        },
        header: None,
    };
    let out = driver.step_deserialize_error(err);
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref() == Some(fix_str!("Unexpected MsgType(ZZ) during sequence number reset"))
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(end.reset_unconfirmed);
}

#[derive(Clone, Copy, Debug)]
enum UnknownMsgTypeState {
    Idle,
    LogonSentResume,
    LogonSentReset,
    ResetSent,
    Established,
    LogoutSent,
}

#[rstest]
fn unknown_msg_type_zz_follows_stage_two_gate_across_session_states(
    #[values(
        UnknownMsgTypeState::Idle,
        UnknownMsgTypeState::LogonSentResume,
        UnknownMsgTypeState::LogonSentReset,
        UnknownMsgTypeState::ResetSent,
        UnknownMsgTypeState::Established,
        UnknownMsgTypeState::LogoutSent
    )]
    state: UnknownMsgTypeState,
) {
    let mut driver = match state {
        UnknownMsgTypeState::Idle => EngineDriver::new(SessionSettings::default()),
        UnknownMsgTypeState::LogonSentResume => {
            let mut d = EngineDriver::new(SessionSettings::default());
            let _ = d.open_initiator(SessionStart::Resume);
            d
        }
        UnknownMsgTypeState::LogonSentReset => {
            let mut d = EngineDriver::new(SessionSettings::default());
            let _ = d.open_initiator(SessionStart::Reset);
            d
        }
        UnknownMsgTypeState::ResetSent => start_running_reset_sent(SessionSettings::default()),
        UnknownMsgTypeState::Established => EngineDriver::logged_on(SessionSettings::default()),
        UnknownMsgTypeState::LogoutSent => {
            let mut d = EngineDriver::logged_on(SessionSettings::default());
            let _ = d.step_control(ControlMsg::Logout {
                session_status: None,
                text: None,
                disconnect: false,
            });
            d
        }
    };

    let out = driver.step_deserialize_error(DeserializeError {
        kind: DeserializeErrorKind::Reject {
            msg_type: Some(fix_str!("ZZ").to_owned()),
            seq_num: 1,
            tag: Some(35),
            reason: SessionRejectReasonBase::InvalidMsgType.into(),
        },
        header: None,
    });

    match state {
        UnknownMsgTypeState::Idle
        | UnknownMsgTypeState::LogonSentResume
        | UnknownMsgTypeState::LogonSentReset => {
            assert!(out.is_empty(), "{state:?}");
            assert!(driver.handler().input_errors().is_empty(), "{state:?}");
            assert_eq!(
                driver.storage().next_target_msg_seq_num().get(),
                1,
                "{state:?}"
            );
            assert_eq!(
                driver.session_end().map(|e| e.context),
                Some(EndContext::Closing(SessionEndReason::InvalidLogonState)),
                "{state:?}"
            );
        }
        UnknownMsgTypeState::ResetSent => {
            assert_eq!(out.len(), 1, "{state:?}");
            assert_matches!(
                as_admin(&out[0]),
                AdminBase::Logout(l)
                    if l.text.as_deref() == Some(fix_str!("Unexpected MsgType(ZZ) during sequence number reset"))
            );
            assert!(driver.handler().input_errors().is_empty(), "{state:?}");
            assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
            let end = driver.session_end().unwrap();
            assert_eq!(
                end.context,
                EndContext::Closing(SessionEndReason::InvalidLogonState)
            );
            assert!(end.reset_unconfirmed);
        }
        UnknownMsgTypeState::Established | UnknownMsgTypeState::LogoutSent => {
            // Scenario 2(q): Reject(373=11) + NextNumIn increment, session remains open.
            assert_eq!(out.len(), 1, "{state:?}");
            assert_matches!(
                as_admin(&out[0]),
                AdminBase::Reject(r)
                    if r.ref_seq_num == 1
                        && r.ref_tag_id == Some(35)
                        && r.session_reject_reason == Some(SessionRejectReasonBase::InvalidMsgType.into())
            );
            assert_matches!(
                driver.handler().input_errors(),
                [RecordedInputError::Deserialize {
                    has_header: false,
                    ..
                }],
                "{state:?}"
            );
            assert_eq!(
                driver.storage().next_target_msg_seq_num().get(),
                2,
                "{state:?}"
            );
            assert!(driver.session_end().is_none(), "{state:?}");
        }
    }
}

#[rstest]
#[case::verify_logout_true(true)]
#[case::verify_logout_false(false)]
#[test]
fn peer_refusing_logout_during_reset_sent_bypasses_seq_checks_and_leaves_unconfirmed(
    #[case] verify_logout: bool,
) {
    let settings = SessionSettings {
        verify_logout,
        ..Default::default()
    };
    let mut driver = start_running_reset_sent(settings);

    // Peer refuses with its old numbering (seq 42 != 1): still accepted and acknowledged.
    let out = driver.step_input(test_helpers::logout(42));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.deadline(TimeoutEvent::PeerClose).is_some());

    // Transport close reports RemoteLogout with reset_unconfirmed = true.
    driver.step_transport_error(Termination::PeerClose);
    let end = driver.session_end().unwrap();
    assert_eq!(end.context, EndContext::RemoteLogout);
    assert!(end.reset_unconfirmed);
}

#[test]
fn peer_refusing_logout_still_validates_comp_id_when_verify_logout_is_false() {
    let settings = SessionSettings {
        verify_logout: false,
        ..Default::default()
    };
    let mut driver = start_running_reset_sent(settings);
    let mut bad_logout = test_helpers::logout(42);
    bad_logout.set_sender_comp_id(fix_str!("WRONG").to_owned());

    let out = driver.step_input(bad_logout);
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidCompId)
    );
    assert!(end.reset_unconfirmed);
}

#[rstest]
#[case::graceful(false)]
#[case::disconnecting(true)]
#[test]
fn local_logout_during_unconfirmed_reset_disconnects_immediately(#[case] disconnect: bool) {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: Some(Cow::Borrowed(fix_str!("Aborting"))),
        disconnect,
    });
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert!(end.reset_unconfirmed);
}

#[test]
fn rejected_confirmed_reset_ack_emits_reject_and_logout_with_reset_confirmed() {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    driver.handler_mut().push_admin_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        tag: None,
        text: Some(Cow::Borrowed(fix_str!("Bad credentials"))),
    });

    let out = driver.step_input(peer_reset_ack(1, 30, Some(true), None));
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_matches!(
        as_admin(&out[1]),
        AdminBase::Logout(l)
            if l.text.as_deref() == Some(fix_str!("Reset Logon acknowledgement rejected by application"))
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert!(!end.reset_unconfirmed);
}

#[rstest]
#[case::bad_encrypt_method(true, 30, None)]
#[case::wrong_heart_bt_int(false, 15, None)]
#[case::zero_next_expected(false, 30, Some(0))]
#[test]
fn invalid_ack_body_after_confirmation_ends_session_with_reset_confirmed(
    #[case] bad_encrypt_method: bool,
    #[case] heart_bt_int: Int,
    #[case] next_expected: Option<SeqNum>,
) {
    let settings = SessionSettings {
        enable_next_expected_msg_seq_num: next_expected.is_some(),
        ..Default::default()
    };
    let mut driver = start_running_reset_sent(settings);
    let ack = if bad_encrypt_method {
        let bytes = test_helpers::logon_bytes_with_encrypt_method(1, "1", true);
        Message::from_bytes(&bytes).unwrap()
    } else {
        peer_reset_ack(1, heart_bt_int, Some(true), next_expected)
    };

    let out = driver.step_input(ack);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    // Reset was already confirmed before body checks ran.
    assert!(!end.reset_unconfirmed);
}

#[test]
fn garbled_reset_response_leaves_confirmation_pending() {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let out = driver.step_deserialize_error(DeserializeError {
        kind: DeserializeErrorKind::Garbled(GarbledReason::InvalidChecksum),
        header: None,
    });
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());

    // Subsequent valid ACK still confirms the reset.
    let out = driver.step_input(peer_reset_ack(1, 30, Some(true), None));
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

#[test]
fn logout_sent_never_accepts_reset_logon() {
    let settings = SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);
    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    let out = driver.step_input(peer_reset_ack(1, 30, Some(true), None));
    assert!(
        out.is_empty(),
        "LogoutSent refuses Logon with silent disconnect"
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::UnexpectedMessage,
            ..
        }]
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
}
