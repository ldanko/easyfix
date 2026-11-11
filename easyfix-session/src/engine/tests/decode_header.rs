use easyfix_core::{
    base_messages::{MsgTypeBase, SessionRejectReasonBase, SessionStatusBase},
    basic_types::{FixStr, SeqNum, TagNum},
    fix_str,
};
use rstest::rstest;

use super::support::{
    EngineDriver, assert_logout_status, assert_msg_type, assert_reject, assert_resend_request,
    assert_single_resend_request, expect_logout,
};
use crate::{
    application::SessionEndReason,
    settings::SessionSettings,
    test_helpers::{self, timestamp_offset_secs},
};

// When DeserializeError.header is Some, header verdicts run through the same
// validation pipeline as cleanly-parsed messages and take precedence over the
// body-level error (FIX Session Layer 4.8.1/4.8.2, Scenario 2(b)/(c)/(e)).

/// Scenario 2(c): too-low `MsgSeqNum` without `PossDup` wins over body Reject.
#[test]
fn on_deserialize_error_with_header_too_low_logs_out_and_disconnects() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(1),
        Some(44),
        SessionRejectReasonBase::IncorrectDataFormatForValue,
    );
    let out = driver.step_deserialize_error(error);

    assert!(driver.handler().input_errors().is_empty());
    driver.assert_closing(SessionEndReason::MsgSeqNumTooLow);
    assert_eq!(out.len(), 1);
    assert_logout_status(&out[0], SessionStatusBase::ReceivedMsgSeqNumTooLow);
    assert_eq!(driver.next_target(), 5);
}

/// Scenario 2(e): too-low `PossDupFlag=Y` with valid `OrigSendingTime` on a
/// broken-body message is silently ignored.
#[test]
fn on_deserialize_error_with_header_duplicate_is_ignored() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let mut header = test_helpers::inbound_header(1);
    header.poss_dup_flag = Some(true);
    header.sending_time = timestamp_offset_secs(-3600);
    header.orig_sending_time = Some(timestamp_offset_secs(-3610));
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        header,
        Some(44),
        SessionRejectReasonBase::IncorrectDataFormatForValue,
    );
    let out = driver.step_deserialize_error(error);

    assert!(driver.handler().input_errors().is_empty());
    assert!(driver.session_end().is_none());
    assert!(out.is_empty());
    assert_eq!(driver.next_target(), 5);
}

/// Too-low `PossDupFlag=Y` missing `OrigSendingTime(122)`: header Reject on tag
/// 122 replaces the body Reject without advancing `NextNumIn`.
#[test]
fn on_deserialize_error_with_header_poss_dup_missing_orig_time_rejects() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let mut header = test_helpers::inbound_header(1);
    header.poss_dup_flag = Some(true);
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        header,
        Some(44),
        SessionRejectReasonBase::IncorrectDataFormatForValue,
    );
    let out = driver.step_deserialize_error(error);

    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(out.len(), 1);
    assert_reject(
        &out[0],
        1,
        Some(122),
        SessionRejectReasonBase::RequiredTagMissing,
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 5);
}

/// Scenario 2(b) / Section 4.8.2: too-high broken-body message uses
/// drop-and-request through its seq num; once redelivered in sequence, the body
/// Reject stands and advances `NextNumIn`.
#[test]
fn on_deserialize_error_with_header_too_high_requests_resend_through_failed_seq() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let mut header = test_helpers::inbound_header(9);
    header.sending_time = timestamp_offset_secs(-3600);
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        header,
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);

    assert!(driver.handler().input_errors().is_empty());
    assert_single_resend_request(&out, 5, 9);
    assert_eq!(driver.next_target(), 5);
    assert!(driver.session_end().is_none());

    // Redelivered copy (PossDup=Y) arrives in sequence -> body Reject + advance.
    driver.set_next_target(9);
    let mut header = test_helpers::inbound_header(9);
    header.poss_dup_flag = Some(true);
    header.orig_sending_time = Some(timestamp_offset_secs(-10));
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        header,
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);

    driver.assert_deserialize_error(true);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_eq!(driver.next_target(), 10);
}

/// In-sequence broken app message with recovered header: body Reject stands and
/// advances `NextNumIn` (Section 4.5.4).
#[test]
fn on_deserialize_error_with_header_in_sequence_rejects_and_increments() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(5),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);

    driver.assert_deserialize_error(true);
    assert_eq!(out.len(), 1);
    assert_reject(
        &out[0],
        5,
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 6);
}

/// Broken-body `SequenceReset(35=4)` (both in-sequence and too-low): because
/// `GapFillFlag` is unknowable from a broken body (Section 4.8.8), seq checks
/// are skipped, a generic `Reject` is sent, and `NextNumIn` does not move.
#[rstest]
#[case::in_sequence(5)]
#[case::too_low(1)]
fn on_deserialize_error_with_header_sequence_reset_stays_up_without_advance(#[case] seq: SeqNum) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let error = test_helpers::body_reject_error(
        fix_str!("4"),
        test_helpers::inbound_header(seq),
        Some(36),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);

    driver.assert_deserialize_error(true);
    assert_eq!(out.len(), 1);
    assert_reject(
        &out[0],
        seq,
        Some(36),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 5);
}

/// Scenario 2(k): CompID mismatch on a broken-body message replaces the body
/// Reject with `Reject(CompIdProblem)` + `Logout` + disconnect and increments
/// `NextNumIn`.
#[test]
fn on_deserialize_error_with_header_comp_id_mismatch_escalates() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::header(5, fix_str!("EVIL"), fix_str!("SENDER")),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);

    assert!(driver.handler().input_errors().is_empty());
    driver.assert_closing(SessionEndReason::InvalidCompId);
    assert_eq!(out.len(), 2);
    assert_reject(&out[0], 5, Some(49), SessionRejectReasonBase::CompIdProblem);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(driver.next_target(), 6);
}

/// Broken-body message with recovered header whose `MsgType` is disallowed in
/// the current logon state (`D` in `Idle`, `A` in `Established`) disconnects
/// silently with counters untouched.
#[rstest]
#[case::app_before_logon(false, fix_str!("D"), 44)]
#[case::logon_when_established(true, fix_str!("A"), 98)]
fn on_deserialize_error_with_header_disallowed_logon_state_disconnects_silently(
    #[case] established: bool,
    #[case] msg_type: &'static FixStr,
    #[case] tag: TagNum,
) {
    let mut driver = if established {
        EngineDriver::logged_on(SessionSettings::default())
    } else {
        EngineDriver::new(SessionSettings::default())
    };
    let error = test_helpers::body_reject_error(
        msg_type,
        test_helpers::inbound_header(1),
        Some(tag),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);

    assert!(driver.handler().input_errors().is_empty());
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert!(out.is_empty());
    assert_eq!(driver.next_target(), 1);
}

/// Scenario 1S(d): invalid `Logon<A>` with recovered header during `Idle`
/// escalates to `Reject<3>` + `Logout<5>` + disconnect and advances `NextNumIn`.
#[test]
fn on_deserialize_error_with_header_invalid_logon_escalates_when_idle() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let error = test_helpers::body_reject_error(
        fix_str!("A"),
        test_helpers::inbound_header(1),
        Some(1137),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let expected_text = error.to_string();
    let out = driver.step_deserialize_error(error);

    driver.assert_deserialize_error(true);
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(out.len(), 2);
    let reject = assert_reject(
        &out[0],
        1,
        Some(1137),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert_eq!(
        reject.text.as_deref().unwrap().as_bytes(),
        expected_text.as_bytes()
    );
    let logout = expect_logout(&out[1]);
    assert_eq!(
        logout.text.as_deref().unwrap().as_bytes(),
        expected_text.as_bytes()
    );
    assert_eq!(driver.next_target(), 2);
}

/// `SeqPolicy::BypassHeader`: with `verify_logout = false`, a broken-body
/// `Logout<5>` bypasses CompID/TooHigh/SendingTime and goes straight to Stage 6
/// body `Reject<3>`.
#[test]
fn on_deserialize_error_with_header_unverified_logout_bypasses_header_checks() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        verify_logout: false,
        ..Default::default()
    });
    driver.set_next_target(5);
    let error = test_helpers::body_reject_error(
        fix_str!("5"),
        test_helpers::header(50, fix_str!("WRONG"), fix_str!("SENDER")),
        Some(1409),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);

    driver.assert_deserialize_error(true);
    assert_eq!(out.len(), 1);
    assert_reject(
        &out[0],
        50,
        Some(1409),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 5);
}

/// `SeqPolicy::SkipTooHigh` on a broken-body `ResendRequest<2>`: Stage 4 skips
/// `TooHigh` so the malformed request rejects at Stage 6 while its slot parks
/// as `AlreadyProcessed` behind a `ResendRequest(1..=4)`.
#[test]
fn on_deserialize_error_with_header_too_high_resend_request_rejects_and_parks_processed() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let error = test_helpers::body_reject_error(
        fix_str!("2"),
        test_helpers::inbound_header(5),
        Some(7),
        SessionRejectReasonBase::IncorrectDataFormatForValue,
    );
    let out = driver.step_deserialize_error(error);

    driver.assert_deserialize_error(true);
    assert_eq!(out.len(), 2);
    assert_reject(
        &out[0],
        5,
        Some(7),
        SessionRejectReasonBase::IncorrectDataFormatForValue,
    );
    assert_resend_request(&out[1], 1, 4);
    assert_eq!(driver.next_target(), 1);

    // Filling 1..=4 drains AlreadyProcessed slot 5 without another Reject.
    for seq in 1..=4 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert_eq!(driver.next_target(), 6);
}
