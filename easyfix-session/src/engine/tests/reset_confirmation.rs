use std::{assert_matches, borrow::Cow, num::NonZeroU16};

use easyfix_core::{
    base_messages::{MsgTypeBase, SessionRejectReasonBase},
    basic_types::{FixStr, Int, SeqNum},
    deserializer::{DeserializeErrorKind, GarbledReason},
    fix_str,
    message::{DeserializeError, HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{
    EngineDriver, TimeoutEvent, assert_logout_text, assert_msg_type, assert_reject, expect_logon,
    inbound_logon_with, request_reset_probe,
};
use crate::{
    application::{
        EndContext, InputAction, SessionEndReason, Termination, TimeoutKind, ValidationError,
    },
    engine::supports_seq_num_reset,
    initiator::SessionStart,
    io::ControlMsg,
    settings::SessionSettings,
    test_helpers::{self, CountedResetMessage, FailingStorage, FailureTiming, StorageOp, nz_seq},
};

#[track_caller]
fn start_running_reset_sent(settings: SessionSettings) -> EngineDriver {
    let mut driver = EngineDriver::logged_on(settings);
    let probe_id = request_reset_probe(&mut driver);
    let out = driver.step_input(test_helpers::heartbeat(1, Some(probe_id)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
    driver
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

    assert!(driver.open_initiator(SessionStart::Reset).is_empty());
    driver.assert_closing_reset(SessionEndReason::StorageError, false);
}

#[rstest]
#[case::resume(SessionStart::Resume, 5, None, 7)]
#[case::reset(SessionStart::Reset, 1, Some(true), 1)]
fn open_initiator_selects_stored_or_reset_numbering(
    #[case] start: SessionStart,
    #[case] expected_seq: SeqNum,
    #[case] expected_flag: Option<bool>,
    #[case] expected_789: SeqNum,
) {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    driver.set_next_sender(5);
    driver.set_next_target(7);

    let out = driver.open_initiator(start);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), expected_seq);
    let logon = expect_logon(&out[0]);
    assert_eq!(logon.reset_seq_num_flag, expected_flag);
    assert_eq!(logon.next_expected_msg_seq_num, Some(expected_789));
}

#[test]
fn reset_sent_confirms_and_checks_tag_789_against_current_sender_counter() {
    let mut driver = start_running_reset_sent(SessionSettings {
        heartbeat_interval: Some(NonZeroU16::new(20).unwrap()),
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });

    // Valid ACK with 789=2 (equal to current next_sender=2) succeeds.
    assert!(
        driver
            .step_input(inbound_logon_with(1, 20, Some(true), Some(2)))
            .is_empty()
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_sender(), 2);
    assert_eq!(driver.next_target(), 2);

    // Too-high 789 (> next_sender=2) refuses before confirmation.
    let mut driver = start_running_reset_sent(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), Some(3)));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    driver.assert_validation_error(
        1,
        ValidationError::InvalidNextExpectedMsgSeqNum { next_sender: 2 },
    );
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, true);
}

#[test]
fn reset_sent_timeout_ends_with_logon_timeout_and_reset_unconfirmed() {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Reset);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_logout_text(&out[0], fix_str!("Sequence number reset not acknowledged"));
    let end = driver.assert_closing_reset(SessionEndReason::Timeout(TimeoutKind::Logon), true);
    assert_matches!(end.termination, Termination::Timeout(TimeoutKind::Logon));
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
fn invalid_reset_ack_is_refused_with_invalid_seq_num_reset(
    #[case] seq: SeqNum,
    #[case] reset_flag: Option<bool>,
) {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let out = driver.step_input(inbound_logon_with(seq, 30, reset_flag, None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_logout_text(
        &out[0],
        fix_str!(
            "Sequence number reset acknowledgement requires ResetSeqNumFlag=Y and MsgSeqNum=1"
        ),
    );
    driver.assert_validation_error(seq, ValidationError::InvalidSeqNumReset);
    assert_eq!(ValidationError::InvalidSeqNumReset.tag(), None);
    assert_eq!(ValidationError::InvalidSeqNumReset.reject_reason(), None);
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, true);
}

#[test]
fn retransmitted_logon_cannot_acknowledge_a_local_reset() {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let mut ack = inbound_logon_with(1, 30, Some(true), None);
    ack.set_poss_dup_flag(Some(true));
    ack.set_orig_sending_time(Some(ack.sending_time()));

    let out = driver.step_input(ack);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_logout_text(
        &out[0],
        fix_str!("Retransmitted Logon cannot acknowledge sequence number reset"),
    );
    driver.assert_validation_error(1, ValidationError::InvalidSeqNumReset);
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, true);
}

#[rstest]
#[case::app_message(
    5,
    test_helpers::new_order_single(5),
    fix_str!("Unexpected MsgType(D) during sequence number reset")
)]
#[case::heartbeat(
    1,
    test_helpers::heartbeat(1, None),
    fix_str!("Unexpected Heartbeat(0) during sequence number reset")
)]
fn unexpected_message_during_reset_sent_emits_logout_and_unexpected_message_error(
    #[case] seq: SeqNum,
    #[case] msg: Box<Message>,
    #[case] expected_text: &'static FixStr,
) {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    let out = driver.step_input(msg);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_logout_text(&out[0], expected_text);
    driver.assert_validation_error(seq, ValidationError::UnexpectedMessage);
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, true);
}

/// Known non-Logon/Logout type with a recovered header fails Stage 2 during
/// `ResetSent` with a single `Logout` (no `Reject`, no callback).
#[test]
fn undecodable_known_message_during_reset_sent_emits_stage_two_logout() {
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
    assert_logout_text(
        &out[0],
        fix_str!("Unexpected MsgType(D) during sequence number reset"),
    );
    assert_eq!(driver.next_target(), 1);
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, true);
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
            let _ = d.step_logout(false);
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
            assert_eq!(driver.next_target(), 1, "{state:?}");
            driver.assert_closing(SessionEndReason::InvalidLogonState);
        }
        UnknownMsgTypeState::ResetSent => {
            assert_eq!(out.len(), 1, "{state:?}");
            assert_logout_text(
                &out[0],
                fix_str!("Unexpected MsgType(ZZ) during sequence number reset"),
            );
            assert!(driver.handler().input_errors().is_empty(), "{state:?}");
            assert_eq!(driver.next_target(), 1);
            driver.assert_closing_reset(SessionEndReason::InvalidLogonState, true);
        }
        UnknownMsgTypeState::Established | UnknownMsgTypeState::LogoutSent => {
            // Scenario 2(q): Reject(373=11) + NextNumIn increment, session stays open.
            assert_eq!(out.len(), 1, "{state:?}");
            assert_reject(
                &out[0],
                1,
                Some(35),
                SessionRejectReasonBase::InvalidMsgType,
            );
            driver.assert_deserialize_error(false);
            assert_eq!(driver.next_target(), 2, "{state:?}");
            assert!(driver.session_end().is_none(), "{state:?}");
        }
    }
}

#[rstest]
#[case::verify_logout_true(true)]
#[case::verify_logout_false(false)]
fn peer_refusing_logout_during_reset_sent_bypasses_seq_checks_and_leaves_unconfirmed(
    #[case] verify_logout: bool,
) {
    let mut driver = start_running_reset_sent(SessionSettings {
        verify_logout,
        ..Default::default()
    });

    // Peer refuses with its old numbering (seq 42 != 1): still acknowledged.
    let out = driver.step_input(test_helpers::logout(42));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_matches!(driver.peer_close_wait(), Some(Some(_)));

    driver.step_transport_error(Termination::PeerClose);
    let end = driver.assert_end_context(EndContext::RemoteLogout);
    assert!(end.reset_unconfirmed);
}

#[test]
fn peer_refusing_logout_still_validates_comp_id_when_verify_logout_is_false() {
    let mut driver = start_running_reset_sent(SessionSettings {
        verify_logout: false,
        ..Default::default()
    });
    let mut bad_logout = test_helpers::logout(42);
    bad_logout.set_sender_comp_id(fix_str!("WRONG").to_owned());

    let out = driver.step_input(bad_logout);
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    driver.assert_closing_reset(SessionEndReason::InvalidCompId, true);
}

#[rstest]
#[case::graceful(false)]
#[case::disconnecting(true)]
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
    driver.assert_closing_reset(SessionEndReason::ApplicationForcedDisconnect, true);
}

#[test]
fn rejected_confirmed_reset_ack_emits_reject_and_logout_with_reset_confirmed() {
    let mut driver = start_running_reset_sent(SessionSettings::default());
    driver.handler_mut().push_admin_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        tag: None,
        text: Some(Cow::Borrowed(fix_str!("Bad credentials"))),
    });

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_logout_text(
        &out[1],
        fix_str!("Reset Logon acknowledgement rejected by application"),
    );
    driver.assert_closing_reset(SessionEndReason::ApplicationForcedDisconnect, false);
}

#[rstest]
#[case::bad_encrypt_method(true, 30, None)]
#[case::wrong_heart_bt_int(false, 15, None)]
#[case::zero_next_expected(false, 30, Some(0))]
fn invalid_ack_body_after_confirmation_ends_session_with_reset_confirmed(
    #[case] bad_encrypt_method: bool,
    #[case] heart_bt_int: Int,
    #[case] next_expected: Option<SeqNum>,
) {
    let mut driver = start_running_reset_sent(SessionSettings {
        enable_next_expected_msg_seq_num: next_expected.is_some(),
        ..Default::default()
    });
    let ack = if bad_encrypt_method {
        let bytes = test_helpers::logon_bytes_with_encrypt_method(1, "1", true);
        Message::from_bytes(&bytes).unwrap()
    } else {
        inbound_logon_with(1, heart_bt_int, Some(true), next_expected)
    };

    let out = driver.step_input(ack);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    // Reset was already confirmed before body checks ran.
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, false);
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
    assert!(
        driver
            .step_input(inbound_logon_with(1, 30, Some(true), None))
            .is_empty()
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 2);
}

#[test]
fn logout_sent_never_accepts_reset_logon() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });
    let out = driver.step_logout(false);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);

    assert!(
        driver
            .step_input(inbound_logon_with(1, 30, Some(true), None))
            .is_empty()
    );
    driver.assert_validation_error(1, ValidationError::UnexpectedMessage);
    driver.assert_closing(SessionEndReason::InvalidLogonState);
}
