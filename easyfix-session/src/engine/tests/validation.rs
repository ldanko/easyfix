use std::{assert_matches, ptr};

use easyfix_core::{
    base_messages::{MsgTypeBase, SessionRejectReasonBase, SessionStatusBase},
    basic_types::{FixStr, Int, TimePrecision, UtcTimestamp},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;
use tokio::time::Duration;

use super::support::{
    EngineDriver, RecordedInputError, assert_logout_status, assert_logout_text, assert_msg_type,
    assert_reject, inbound_logon,
};
use crate::{
    application::{SessionEndReason, ValidationError},
    initiator::SessionStart,
    settings::SessionSettings,
    test_helpers::{self, timestamp_offset_secs},
};

#[rstest]
#[case::sender_comp_id(
    ValidationError::CompIdMismatch {
        tag: 49,
        expected: fix_str!("TARGET").to_owned(),
    },
    Some((SessionRejectReasonBase::CompIdProblem, 49)),
    fix_str!("SenderCompID does not match"),
    None,
    Some(SessionEndReason::InvalidCompId),
)]
#[case::target_comp_id(
    ValidationError::CompIdMismatch {
        tag: 56,
        expected: fix_str!("SENDER").to_owned(),
    },
    Some((SessionRejectReasonBase::CompIdProblem, 56)),
    fix_str!("TargetCompID does not match"),
    None,
    Some(SessionEndReason::InvalidCompId),
)]
#[case::missing_orig_sending_time(
    ValidationError::MissingOrigSendingTime,
    Some((SessionRejectReasonBase::RequiredTagMissing, 122)),
    fix_str!("Required tag missing: OrigSendingTime(122)"),
    None,
    None,
)]
#[case::orig_sending_time_after_sending_time(
    ValidationError::OrigSendingTimeAfterSendingTime,
    Some((SessionRejectReasonBase::SendingTimeAccuracyProblem, 122)),
    fix_str!("OrigSendingTime(122) after SendingTime(52)"),
    None,
    Some(SessionEndReason::InvalidOrigSendingTime),
)]
#[case::sequence_too_low(
    ValidationError::MsgSeqNumTooLow { expected: 2 },
    None,
    fix_str!("MsgSeqNum too low, expected 2, got 1"),
    Some(SessionStatusBase::ReceivedMsgSeqNumTooLow),
    Some(SessionEndReason::MsgSeqNumTooLow),
)]
#[case::stale_sending_time(
    ValidationError::SendingTimeAccuracy { max_latency: Duration::from_secs(2) },
    Some((SessionRejectReasonBase::SendingTimeAccuracyProblem, 52)),
    fix_str!("SendingTime accuracy problem"),
    None,
    Some(SessionEndReason::SendingTimeAccuracyProblem),
)]
fn header_validation_reports_original_message_and_applies_refusal(
    #[case] expected: ValidationError,
    #[case] reject: Option<(SessionRejectReasonBase, Int)>,
    #[case] text: &'static FixStr,
    #[case] logout_status: Option<SessionStatusBase>,
    #[case] close_reason: Option<SessionEndReason>,
) {
    let settings = match expected {
        ValidationError::SendingTimeAccuracy { max_latency } => SessionSettings {
            max_latency: Some(max_latency),
            ..Default::default()
        },
        _ => SessionSettings::default(),
    };
    let mut driver = EngineDriver::logged_on(settings);
    let mut msg = test_helpers::heartbeat(1, None);
    match &expected {
        ValidationError::CompIdMismatch { tag: 49, .. } => {
            msg.header.sender_comp_id = fix_str!("WRONG").to_owned();
        }
        ValidationError::CompIdMismatch { .. } => {
            msg.header.target_comp_id = fix_str!("WRONG").to_owned();
        }
        ValidationError::MissingOrigSendingTime => {
            msg.set_poss_dup_flag(Some(true));
        }
        ValidationError::OrigSendingTimeAfterSendingTime => {
            msg.set_poss_dup_flag(Some(true));
            msg.set_orig_sending_time(Some(timestamp_offset_secs(10)));
        }
        ValidationError::MsgSeqNumTooLow { .. } => {
            driver.set_next_target(2);
        }
        ValidationError::SendingTimeAccuracy { .. } => {
            msg.set_sending_time(timestamp_offset_secs(-300));
        }
        other => panic!("unexpected case: {other:?}"),
    }
    let original_ptr = ptr::from_ref(&*msg).addr();
    let out = driver.step_input(msg);

    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num: 1,
            msg_ptr,
            error,
            ..
        }] if *msg_ptr == original_ptr && *error == expected
    );
    assert!(driver.handler().admin_in().is_empty());

    let mut idx = 0;
    if let Some((reason, tag)) = reject {
        let r = assert_reject(&out[idx], 1, Some(tag), reason);
        assert_eq!(r.text.as_deref(), Some(text));
        idx += 1;
    }
    if let Some(reason) = close_reason {
        let lo = assert_logout_text(&out[idx], text);
        assert_eq!(lo.session_status, logout_status.map(Into::into));
        idx += 1;
        driver.assert_closing(reason);
    } else {
        assert!(driver.session_end().is_none(), "{expected:?}");
    }
    assert_eq!(out.len(), idx, "{expected:?}");
    assert_eq!(driver.next_target(), 2, "{expected:?}");
}

/// Too-low `PossDupFlag(43)=Y` messages with missing or future
/// `OrigSendingTime(122)` reject (and disconnect for future time) without
/// advancing `NextNumIn`.
#[rstest]
#[case::missing_orig_time(
    false,
    ValidationError::MissingOrigSendingTime,
    SessionRejectReasonBase::RequiredTagMissing,
    Some(fix_str!("Required tag missing: OrigSendingTime(122)")),
    None,
)]
#[case::orig_time_after_sending(
    true,
    ValidationError::OrigSendingTimeAfterSendingTime,
    SessionRejectReasonBase::SendingTimeAccuracyProblem,
    None,
    Some(SessionEndReason::InvalidOrigSendingTime)
)]
fn too_low_poss_dup_validation_rejects_without_advancing(
    #[case] future_orig: bool,
    #[case] expected_error: ValidationError,
    #[case] reject_reason: SessionRejectReasonBase,
    #[case] expected_text: Option<&'static FixStr>,
    #[case] close_reason: Option<SessionEndReason>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_poss_dup_flag(Some(true));
    if future_orig {
        msg.set_sending_time(UtcTimestamp::now(TimePrecision::Nanos));
        msg.set_orig_sending_time(Some(timestamp_offset_secs(10)));
    }

    let out = driver.step_input(msg);

    driver.assert_validation_error(1, expected_error);
    let reject = assert_reject(&out[0], 1, Some(122), reject_reason);
    if let Some(text) = expected_text {
        assert_eq!(reject.text.as_deref(), Some(text));
    }
    if let Some(reason) = close_reason {
        assert_eq!(out.len(), 2);
        assert_msg_type(&out[1], MsgTypeBase::Logout);
        driver.assert_closing(reason);
    } else {
        assert_eq!(out.len(), 1);
        assert!(driver.session_end().is_none());
    }
    assert_eq!(driver.next_target(), 5);
}

/// The PossDup check runs AFTER TooHigh: a PossDup message opening a gap draws
/// a `ResendRequest` first and is revalidated in sequence when the queue drains.
#[test]
fn poss_dup_too_high_requests_resend_instead_of_rejecting() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let mut msg = test_helpers::heartbeat(5, None);
    msg.set_poss_dup_flag(Some(true));

    let out = driver.step_input(msg);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(driver.next_target(), 1);

    for seq in 1..=3 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    let out = driver.step_input(test_helpers::heartbeat(4, None));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_eq!(driver.next_target(), 6);
}

/// Scenario 2(e): too-low `PossDupFlag=Y` with valid `OrigSendingTime` is a
/// benign duplicate - silently discarded, `NextNumIn` unchanged.
#[test]
fn too_low_poss_dup_duplicate_is_discarded() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_sending_time(UtcTimestamp::now(TimePrecision::Nanos));
    msg.set_poss_dup_flag(Some(true));
    msg.set_orig_sending_time(Some(timestamp_offset_secs(-10)));

    let out = driver.step_input(msg);

    assert!(driver.session_end().is_none());
    assert!(out.is_empty());
    assert!(driver.handler().admin_in().is_empty());
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(driver.next_target(), 5);
}

/// Pre-logon gate (Section 4.3.1, Scenarios 2S / 1B(e)): every non-Logon frame
/// (plus `Logout` in `Idle`) disconnects silently without touching counters.
#[rstest]
#[case::idle_sequence_reset(false, test_helpers::sequence_reset(1, 4_000_000, false))]
#[case::idle_reject(false, test_helpers::reject(1, 1))]
#[case::idle_heartbeat(false, test_helpers::heartbeat(1, None))]
#[case::idle_test_request(false, test_helpers::test_request(1, fix_str!("probe")))]
#[case::idle_resend_request(false, test_helpers::resend_request(1, 1, 0))]
#[case::idle_application(false, test_helpers::new_order_single(1))]
#[case::logon_sent_sequence_reset(true, test_helpers::sequence_reset(1, 4_000_000, false))]
#[case::logon_sent_reject(true, test_helpers::reject(1, 1))]
#[case::logon_sent_heartbeat(true, test_helpers::heartbeat(1, None))]
#[case::logon_sent_test_request(true, test_helpers::test_request(1, fix_str!("probe")))]
#[case::logon_sent_resend_request(true, test_helpers::resend_request(1, 1, 0))]
#[case::logon_sent_application(true, test_helpers::new_order_single(1))]
#[case::idle_logout(false, test_helpers::logout(1))]
fn pre_logon_gate_exempts_no_message_type(#[case] logon_sent: bool, #[case] msg: Box<Message>) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let expected_sender = if logon_sent {
        let _ = driver.open_initiator(SessionStart::Resume);
        2
    } else {
        1
    };

    let out = driver.step_input(msg);

    driver.assert_validation_error(1, ValidationError::UnexpectedMessage);
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(driver.next_target(), 1);
    assert_eq!(driver.next_sender(), expected_sender);
    assert!(out.is_empty());
}

#[rstest]
fn pre_logon_gate_accepts_logon_response_or_refusal(
    #[values(inbound_logon(1), test_helpers::logout(1))] msg: Box<Message>,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);
    let msg_type = SessionMessage::msg_type(&*msg);

    let out = driver.step_input(msg);

    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(driver.handler().admin_in(), &[(1, msg_type)]);
    assert_eq!(driver.next_target(), 2);
    assert!(driver.session_end().is_none());
    if msg_type == MsgTypeBase::Logout {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
        assert_matches!(driver.peer_close_wait(), Some(Some(_)));
    } else {
        assert!(out.is_empty());
    }
}

#[rstest]
fn logout_gate_accepts_inflight_recovery_messages(
    #[values(
        test_helpers::sequence_reset(1, 100, false),
        test_helpers::reject(1, 1)
    )]
    msg: Box<Message>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_logout(false);
    let msg_type = SessionMessage::msg_type(&*msg);

    let out = driver.step_input(msg);

    assert!(out.is_empty());
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(driver.handler().admin_in(), &[(1, msg_type)]);
    assert!(driver.session_end().is_none());
    assert_eq!(
        driver.next_target(),
        if msg_type == MsgTypeBase::SequenceReset {
            100
        } else {
            2
        }
    );
}

/// A `Logon<A>` without `ResetSeqNumFlag=Y` in `LogoutSent` or `Established`
/// disconnects silently without emitting a message or moving counters
/// (Section 4.4.2, Section 4.6.4, Transport Section 8.7).
#[rstest]
#[case::logout_in_flight(true, 1)]
#[case::established(false, 5)]
fn spurious_logon_without_reset_disconnects_silently(
    #[case] logout_in_flight: bool,
    #[case] seq: u32,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    if logout_in_flight {
        let _ = driver.step_logout(false);
    } else {
        driver.set_next_target(seq);
        driver.set_next_sender(seq);
    }
    let sender_before = driver.next_sender();

    let out = driver.step_input(inbound_logon(seq));

    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert!(out.is_empty());
    assert_eq!(driver.next_target(), seq);
    assert_eq!(driver.next_sender(), sender_before);
    if logout_in_flight {
        assert!(driver.next_deadline().is_none());
    }
}

/// `MsgSeqNum(34)=0` is below every valid `NextNumIn` (Section 4.1) and takes
/// the Scenario 2(c) / 1S(d) too-low Logout path with `NextNumIn` untouched.
#[rstest]
#[case(true, test_helpers::heartbeat(0, None))]
#[case(false, inbound_logon(0))]
fn msg_seq_num_zero_is_too_low(#[case] logged_on: bool, #[case] msg: Box<Message>) {
    let mut driver = if logged_on {
        EngineDriver::logged_on(SessionSettings::default())
    } else {
        EngineDriver::new(SessionSettings::default())
    };

    let out = driver.step_input(msg);

    driver.assert_closing(SessionEndReason::MsgSeqNumTooLow);
    assert_eq!(out.len(), 1);
    let lo = assert_logout_status(&out[0], SessionStatusBase::ReceivedMsgSeqNumTooLow);
    assert_eq!(
        lo.text.as_deref(),
        Some(fix_str!("MsgSeqNum too low, expected 1, got 0"))
    );
    assert_eq!(driver.next_target(), 1);
}
