use std::{borrow::Cow, num::NonZeroU16};

use easyfix_core::{
    base_messages::MsgTypeBase,
    basic_types::{FixStr, Int, SeqNum},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use rstest::rstest;

use super::support::{
    EngineDriver, assert_logout_text, assert_msg_type, assert_single_resend_request, expect_logon,
    inbound_logon_with,
};
use crate::{
    application::{InputAction, SessionEndReason, ValidationError},
    initiator::SessionStart,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, FailingStorage, FailureTiming, StorageOp, nz_seq},
};

#[rstest]
#[case::on_connect(false)]
#[case::in_session(true)]
#[tokio::test]
async fn accepted_peer_reset_resets_storage_and_acknowledges_with_post_reset_tag_789(
    #[case] established: bool,
) {
    let settings = SessionSettings {
        accept_reset_on_connect: !established,
        accept_reset_in_session: established,
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    };
    let mut driver = if established {
        EngineDriver::logged_on(settings)
    } else {
        EngineDriver::new(settings)
    };
    driver
        .storage_mut()
        .store(nz_seq(2), |buf| {
            let data = b"old-epoch-record";
            buf[..data.len()].copy_from_slice(data);
            Ok(data.len())
        })
        .unwrap();
    driver.set_next_sender(10);
    driver.set_next_target(12);

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), Some(1)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    let logon = expect_logon(&out[0]);
    assert_eq!(logon.reset_seq_num_flag, Some(true));
    assert_eq!(logon.heart_bt_int, 30);
    assert_eq!(logon.next_expected_msg_seq_num, Some(2));
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_sender(), 2);
    assert_eq!(driver.next_target(), 2);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(2), nz_seq(2))
            .await
            .is_err(),
        "old-epoch history must be wiped by peer reset"
    );
}

#[rstest]
#[case::on_connect_disabled(
    false,
    false,
    true,
    fix_str!("Resetting the sequence number upon FIX connection establishment is not supported")
)]
#[case::in_session_disabled(
    true,
    true,
    false,
    fix_str!("Resetting the sequence number is not supported")
)]
fn peer_reset_refused_with_seq_num_reset_not_allowed_when_permission_disabled(
    #[case] established: bool,
    #[case] accept_on_connect: bool,
    #[case] accept_in_session: bool,
    #[case] expected_text: &'static FixStr,
) {
    let settings = SessionSettings {
        accept_reset_on_connect: accept_on_connect,
        accept_reset_in_session: accept_in_session,
        ..Default::default()
    };
    let mut driver = if established {
        EngineDriver::logged_on(settings)
    } else {
        EngineDriver::new(settings)
    };
    driver.set_next_sender(5);
    driver.set_next_target(7);

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 5);
    assert_logout_text(&out[0], expected_text);
    driver.assert_validation_error(1, ValidationError::SeqNumResetNotAllowed);
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, false);
    assert_eq!(driver.next_target(), 7);
}

#[test]
fn unsolicited_reset_in_initiator_logon_response_is_refused_with_seq_num_reset_not_allowed() {
    let mut driver = EngineDriver::new(SessionSettings {
        accept_reset_on_connect: true,
        accept_reset_in_session: true,
        ..Default::default()
    });
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));
    assert_eq!(out.len(), 1);
    assert_logout_text(
        &out[0],
        fix_str!("Unsolicited ResetSeqNumFlag=Y in Logon response"),
    );
    driver.assert_validation_error(1, ValidationError::SeqNumResetNotAllowed);
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, false);
}

#[rstest]
#[case::on_connect(false)]
#[case::in_session(true)]
fn peer_reset_with_seq_num_other_than_one_is_refused_with_invalid_seq_num_reset(
    #[case] established: bool,
) {
    let settings = SessionSettings {
        accept_reset_on_connect: true,
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = if established {
        EngineDriver::logged_on(settings)
    } else {
        EngineDriver::new(settings)
    };
    driver.set_next_target(4);

    let out = driver.step_input(inbound_logon_with(4, 30, Some(true), None));
    assert_eq!(out.len(), 1);
    assert_logout_text(
        &out[0],
        fix_str!("ResetSeqNumFlag=Y requires MsgSeqNum=1, got 4"),
    );
    driver.assert_validation_error(4, ValidationError::InvalidSeqNumReset);
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(driver.next_target(), 4);
}

#[rstest]
#[case::mismatch_nonzero(
    Some(NonZeroU16::new(30).unwrap()),
    15,
    ValidationError::HeartBtIntMismatch { expected: 30 }
)]
#[case::mismatch_zero(None, 10, ValidationError::HeartBtIntMismatch { expected: 0 })]
#[case::negative(Some(NonZeroU16::new(30).unwrap()), -1, ValidationError::InvalidHeartBtInt)]
fn peer_in_session_reset_with_invalid_heartbeat_preserves_storage(
    #[case] configured: Option<NonZeroU16>,
    #[case] offered: Int,
    #[case] expected_error: ValidationError,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: configured,
        accept_reset_in_session: true,
        ..Default::default()
    });
    driver.set_next_sender(6);
    driver.set_next_target(8);

    let out = driver.step_input(inbound_logon_with(1, offered, Some(true), None));
    assert!(
        out.iter()
            .any(|m| SessionMessage::msg_type(m) == MsgTypeBase::Logout)
    );
    driver.assert_validation_error(1, expected_error);
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(driver.next_target(), 8);
    assert!(driver.next_sender() >= 7);
}

#[rstest]
#[case::zero(0)]
#[case::too_high(2)]
fn peer_reset_with_invalid_tag_789_preserves_storage(#[case] offered: SeqNum) {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    driver.set_next_sender(6);
    driver.set_next_target(8);

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), Some(offered)));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    driver.assert_validation_error(
        1,
        ValidationError::InvalidNextExpectedMsgSeqNum { next_sender: 1 },
    );
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(driver.next_target(), 8);
}

#[test]
fn peer_reset_refused_by_application_preserves_counters() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });
    driver.set_next_sender(5);
    driver.set_next_target(9);
    driver.handler_mut().push_admin_action(InputAction::Logout {
        session_status: None,
        text: Some(Cow::Borrowed(fix_str!("Policy refusal"))),
        disconnect: true,
    });

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 5);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(driver.next_sender(), 6);
    assert_eq!(driver.next_target(), 9);
}

#[test]
fn peer_reset_discards_parked_messages_and_outstanding_resend_range() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });

    let out = driver.step_input(test_helpers::new_order_single(5));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));

    // New post-reset gap is not suppressed by the discarded pre-reset 1..=4 range.
    let out = driver.step_input(test_helpers::new_order_single(4));
    assert_single_resend_request(&out, 2, 3);
}

#[test]
fn retransmitted_peer_reset_logon_only_participates_in_sequence_recovery() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });
    let _ = driver.send_app_order();
    driver.set_next_target(3);

    let poss_dup_reset = |seq| {
        let mut msg = inbound_logon_with(seq, 30, Some(true), None);
        msg.set_poss_dup_flag(Some(true));
        msg.set_orig_sending_time(Some(msg.sending_time()));
        msg
    };

    // Duplicate (seq < expected): silently ignored, no reset, no ACK.
    assert!(driver.step_input(poss_dup_reset(1)).is_empty());
    assert_eq!(driver.next_target(), 3);
    assert_eq!(driver.next_sender(), 2);

    // In-sequence (seq == expected): consumes target seq num, no reset, no ACK.
    assert!(driver.step_input(poss_dup_reset(3)).is_empty());
    assert_eq!(driver.next_target(), 4);
    assert_eq!(driver.next_sender(), 2);

    // Too-high (seq > expected): requests resend for the gap, no reset, no ACK.
    let out = driver.step_input(poss_dup_reset(6));
    assert_single_resend_request(&out, 4, 5);
}

/// Before establishment (`LogonState::Idle`), `PossDupFlag(43)=Y` does not
/// divert an opening `Logon(141=Y)` into mid-session retransmission handling:
/// `34=1` with `accept_reset_on_connect` resets normally, while `34 != 1` or
/// disabled reset-on-connect ends the connection with `Logout`.
#[rstest]
#[case::accepted_seq_one(1, true, None)]
#[case::disabled_seq_one(1, false, Some(ValidationError::SeqNumResetNotAllowed))]
#[case::wrong_seq_matches_next_target(5, true, Some(ValidationError::InvalidSeqNumReset))]
#[case::wrong_seq_above_next_target(7, true, Some(ValidationError::InvalidSeqNumReset))]
fn opening_reset_logon_with_poss_dup_follows_normal_reset_rules(
    #[case] seq_num: SeqNum,
    #[case] accept_reset_on_connect: bool,
    #[case] expected_error: Option<ValidationError>,
) {
    let mut driver = EngineDriver::new(SessionSettings {
        accept_reset_on_connect,
        ..Default::default()
    });
    driver.set_next_sender(4);
    driver.set_next_target(5);

    let mut logon = inbound_logon_with(seq_num, 30, Some(true), None);
    logon.set_poss_dup_flag(Some(true));
    logon.set_orig_sending_time(Some(logon.sending_time()));

    let out = driver.step_input(logon);
    if let Some(error) = expected_error {
        driver.assert_validation_error(seq_num, error);
        assert!(driver.handler().admin_in().is_empty());
        driver.assert_closing_reset(SessionEndReason::InvalidLogonState, false);
        assert_eq!(driver.next_target(), 5);
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
    } else {
        assert!(driver.session_end().is_none());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg_seq_num(), 1);
        assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
        assert_eq!(driver.next_sender(), 2);
        assert_eq!(driver.next_target(), 2);
        assert_eq!(driver.send_app_order().len(), 1);
    }
}

#[rstest]
fn failed_peer_reset_emits_no_ack(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
) {
    let mut storage = FailingStorage::new();
    storage.sender = nz_seq(10);
    storage.target = nz_seq(10);
    storage.fail_on(StorageOp::Reset, 1, timing);
    let mut driver = EngineDriver::logged_on_with_storage(
        SessionSettings {
            accept_reset_in_session: true,
            ..Default::default()
        },
        storage,
    );

    assert!(
        driver
            .step_input(inbound_logon_with(1, 30, Some(true), None))
            .is_empty()
    );
    driver.assert_closing_reset(SessionEndReason::StorageError, false);
}

/// A mid-session peer reset `Logon(141=Y, 34=1)` places its `Logon(141=Y)`
/// acknowledgement at `MsgSeqNum = 1` ahead of already-staged application
/// messages, which then leave starting at `MsgSeqNum = 2`.
#[test]
fn mid_session_peer_reset_sends_logon_ack_ahead_of_staged_app_messages() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });
    driver.set_next_sender(10);
    driver.set_next_target(12);
    driver.stage_app_order();

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
    assert_eq!(out[1].msg_seq_num(), 2);
    assert_eq!(driver.next_sender(), 3);
}
