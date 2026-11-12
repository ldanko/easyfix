use std::{assert_matches, borrow::Cow, num::NonZeroU16};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::{FixStr, Int, SeqNum},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, RecordedInputError, assert_msg_type};
use crate::{
    application::{EndContext, InputAction, SessionEndReason, ValidationError},
    initiator::SessionStart,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, FailingStorage, FailureTiming, StorageOp, as_admin, nz_seq},
};

fn peer_reset_logon(seq: SeqNum, heart_bt_int: Int, next_expected: Option<SeqNum>) -> Box<Message> {
    test_helpers::logon_with_options(
        seq,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        heart_bt_int,
        Some(true),
        next_expected,
    )
}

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
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(10))
        .unwrap();
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(12))
        .unwrap();

    let out = driver.step_input(peer_reset_logon(1, 30, Some(1)));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l)
            if l.reset_seq_num_flag == Some(true)
                && l.heart_bt_int == 30
                && l.next_expected_msg_seq_num == Some(2)
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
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
#[case::on_connect_disabled(false, false, true, fix_str!("Resetting the sequence number upon FIX connection establishment is not supported"))]
#[case::in_session_disabled(true, true, false, fix_str!("Resetting the sequence number is not supported"))]
#[test]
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
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(5))
        .unwrap();
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(7))
        .unwrap();

    let out = driver.step_input(peer_reset_logon(1, 30, None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 5);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l) if l.text.as_deref() == Some(expected_text)
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::SeqNumResetNotAllowed,
            ..
        }]
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(!end.reset_unconfirmed);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 7);
}

#[test]
fn unsolicited_reset_in_initiator_logon_response_is_refused_with_seq_num_reset_not_allowed() {
    let settings = SessionSettings {
        accept_reset_on_connect: true,
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = EngineDriver::new(settings);
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);

    let out = driver.step_input(peer_reset_logon(1, 30, None));
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref() == Some(fix_str!("Unsolicited ResetSeqNumFlag=Y in Logon response"))
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::SeqNumResetNotAllowed,
            ..
        }]
    );
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert!(!end.reset_unconfirmed);
}

#[rstest]
#[case::on_connect(false)]
#[case::in_session(true)]
#[test]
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
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(4))
        .unwrap();

    let out = driver.step_input(peer_reset_logon(4, 30, None));
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logout(l)
            if l.text.as_deref() == Some(fix_str!("ResetSeqNumFlag=Y requires MsgSeqNum=1, got 4"))
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::InvalidSeqNumReset,
            ..
        }]
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 4);
}

#[rstest]
#[case::mismatch_nonzero(Some(NonZeroU16::new(30).unwrap()), 15, ValidationError::HeartBtIntMismatch { expected: 30 })]
#[case::mismatch_zero(None, 10, ValidationError::HeartBtIntMismatch { expected: 0 })]
#[case::negative(Some(NonZeroU16::new(30).unwrap()), -1, ValidationError::InvalidHeartBtInt)]
#[test]
fn peer_in_session_reset_with_invalid_heartbeat_preserves_storage(
    #[case] configured: Option<NonZeroU16>,
    #[case] offered: Int,
    #[case] expected_error: ValidationError,
) {
    let settings = SessionSettings {
        heartbeat_interval: configured,
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(6))
        .unwrap();
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(8))
        .unwrap();

    let out = driver.step_input(peer_reset_logon(1, offered, None));
    assert!(
        out.iter()
            .any(|m| SessionMessage::msg_type(m) == MsgTypeBase::Logout)
    );
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation { error, .. }] if *error == expected_error
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 8);
    assert!(driver.storage().next_sender_msg_seq_num().get() >= 7);
}

#[rstest]
#[case::zero(0)]
#[case::too_high(2)]
#[test]
fn peer_reset_with_invalid_tag_789_preserves_storage(#[case] offered: SeqNum) {
    let settings = SessionSettings {
        accept_reset_in_session: true,
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(6))
        .unwrap();
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(8))
        .unwrap();

    let out = driver.step_input(peer_reset_logon(1, 30, Some(offered)));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            error: ValidationError::InvalidNextExpectedMsgSeqNum { next_sender: 1 },
            ..
        }]
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 8);
}

#[test]
fn peer_reset_refused_by_application_preserves_counters() {
    let settings = SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(5))
        .unwrap();
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(9))
        .unwrap();
    driver.handler_mut().push_admin_action(InputAction::Logout {
        session_status: None,
        text: Some(Cow::Borrowed(fix_str!("Policy refusal"))),
        disconnect: true,
    });

    let out = driver.step_input(peer_reset_logon(1, 30, None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 5);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 6);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 9);
}

#[test]
fn peer_reset_discards_parked_messages_and_outstanding_resend_range() {
    let settings = SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);

    // Park seq 5 behind an open gap 1..=4.
    let out = driver.step_input(test_helpers::new_order_single(5));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);

    // Accepted peer reset discards the parked message and old resend range.
    let out = driver.step_input(peer_reset_logon(1, 30, None));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true)
    );

    // A new gap in the post-reset epoch (seq 4 while expecting 2) is NOT suppressed
    // by the discarded pre-reset resend range 1..=4.
    let out = driver.step_input(test_helpers::new_order_single(4));
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::ResendRequest(rr) if rr.begin_seq_no == 2 && rr.end_seq_no == 3
    );
}

#[test]
fn retransmitted_peer_reset_logon_only_participates_in_sequence_recovery() {
    let settings = SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = EngineDriver::logged_on(settings);
    let _ = driver.step_send(test_helpers::new_order_single_with_empty_header());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(3))
        .unwrap();

    // Duplicate (seq < expected): silently ignored, no reset, no ACK.
    let mut dup = peer_reset_logon(1, 30, None);
    dup.set_poss_dup_flag(Some(true));
    dup.set_orig_sending_time(Some(dup.sending_time()));
    assert!(driver.step_input(dup).is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 3);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);

    // In-sequence (seq == expected): consumes target seq num, no reset, no ACK.
    let mut in_seq = peer_reset_logon(3, 30, None);
    in_seq.set_poss_dup_flag(Some(true));
    in_seq.set_orig_sending_time(Some(in_seq.sending_time()));
    assert!(driver.step_input(in_seq).is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 4);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);

    // Too-high (seq > expected): requests resend for the gap, no reset, no ACK.
    let mut too_high = peer_reset_logon(6, 30, None);
    too_high.set_poss_dup_flag(Some(true));
    too_high.set_orig_sending_time(Some(too_high.sending_time()));
    let out = driver.step_input(too_high);
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::ResendRequest(rr) if rr.begin_seq_no == 4 && rr.end_seq_no == 5
    );
}

#[rstest]
fn failed_peer_reset_emits_no_ack(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
) {
    let settings = SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut storage = FailingStorage::new();
    storage.sender = nz_seq(10);
    storage.target = nz_seq(10);
    storage.fail_on(StorageOp::Reset, 1, timing);
    let mut driver = EngineDriver::logged_on_with_storage(settings, storage);

    let out = driver.step_input(peer_reset_logon(1, 30, None));
    assert!(out.is_empty());
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::StorageError)
    );
    assert!(!end.reset_unconfirmed);
}
