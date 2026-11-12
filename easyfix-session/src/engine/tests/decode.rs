use std::assert_matches;

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    deserializer::{DeserializeErrorKind, GarbledReason, LogoutReason},
    fix_str,
    message::SessionMessage,
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, RecordedInputError, assert_msg_type};
use crate::{
    application::{EndContext, SessionEndReason},
    initiator::SessionStart,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, as_admin, nz_seq, serialize_message},
};

// --- on_deserialize_error ---

#[test]
fn on_deserialize_error_garbled() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let error = DeserializeErrorKind::Garbled(GarbledReason::MessageNotWellFormed);
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize {
            has_header: false,
            ..
        }]
    );
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    // A garbled message must NOT advance NextNumIn - it is logged and ignored,
    // and the resulting gap is recovered by ResendRequest once the next
    // well-formed message arrives (FIX Session Layer Section 4.5.2).
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
}

#[test]
fn on_deserialize_error_logout_missing_seq_num() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let error = DeserializeErrorKind::Logout(LogoutReason::MsgSeqNumMissing);
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize { .. }]
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::MsgSeqNumNotFound))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

/// Scenario 2(i): a recognized-but-wrong BeginString surfaces as a
/// `Logout(BeginStringMismatch)` deserialize error; the session must answer
/// with a Logout(35=5) + disconnect (not silently drop it). The acceptor's
/// first-Logon case is handled separately (silent drop, Section 4.6.4).
#[test]
fn on_deserialize_error_logout_begin_string_mismatch() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let error = DeserializeErrorKind::Logout(LogoutReason::BeginStringMismatch);
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize { .. }]
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidBeginString))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

/// Rebuild `bytes` with a different BeginString(8) value and a recomputed
/// Checksum(10). BodyLength(9) is unaffected - it counts bytes after tag 9, and
/// the body is unchanged.
#[track_caller]
fn with_begin_string(bytes: &[u8], new_ver: &[u8]) -> Vec<u8> {
    let first_soh = bytes.iter().position(|&b| b == b'\x01').expect("8= field");
    let mut out = Vec::new();
    out.extend_from_slice(b"8=");
    out.extend_from_slice(new_ver);
    out.extend_from_slice(&bytes[first_soh..]);
    let ten = out
        .windows(3)
        .rposition(|w| w == b"10=")
        .expect("10= field");
    let sum = out[..ten].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    out[ten + 3..ten + 6].copy_from_slice(format!("{sum:03}").as_bytes());
    out
}

/// Scenario 2(i): a well-framed message whose BeginString is a
/// recognized FIX version but not this session's (`FIX.4.2` vs `FIXT.1.1`) is
/// classified as `Logout(BeginStringMismatch)` - not garbled. (Previously the
/// generator bucketed any mismatch as `Garbled`.)
#[test]
fn deserialize_recognized_wrong_version_is_logout_mismatch() {
    let valid = serialize_message(&test_helpers::heartbeat(1, None));
    let bytes = with_begin_string(&valid, b"FIX.4.2");
    let err = <Message as SessionMessage>::from_bytes(&bytes).unwrap_err();
    assert_matches!(
        err.kind,
        DeserializeErrorKind::Logout(LogoutReason::BeginStringMismatch)
    );
}

/// FIX Session Layer Section 4.5.2: a BeginString that is not a defined FIX identifier
/// (`FOO.9.9`) is genuinely garbled, not a version mismatch.
#[test]
fn deserialize_undefined_version_is_garbled() {
    let valid = serialize_message(&test_helpers::heartbeat(1, None));
    let bytes = with_begin_string(&valid, b"FOO.9.9");
    let err = <Message as SessionMessage>::from_bytes(&bytes).unwrap_err();
    assert_matches!(
        err.kind,
        DeserializeErrorKind::Garbled(GarbledReason::InvalidBeginString)
    );
}

/// A field-level `Reject(35=3)` for an in-sequence message carries the
/// `SessionRejectReason(373)` the deserializer chose, unchanged, and
/// increments NextNumIn by 1 (FIX Session Layer Section 4.5.4). This pins the
/// session's half only - the forwarding and the counter - for every reason
/// code the deserializer can produce. Which code a given wire defect maps to
/// (Test Cases Scenario 14) is the codec's contract, pinned in
/// `easyfix-messages`; nothing here exercises that choice.
#[rstest]
fn on_deserialize_error_reject_forwards_reason_and_increments_next_num_in(
    #[values(
        SessionRejectReasonBase::InvalidTagNumber, // 14a, reason 0
        SessionRejectReasonBase::RequiredTagMissing, // 14b, reason 1
        SessionRejectReasonBase::TagNotDefinedForThisMessageType, // 14c, reason 2
        SessionRejectReasonBase::TagSpecifiedWithoutAValue, // 14d, reason 4
        SessionRejectReasonBase::ValueIsIncorrect, // 14e, reason 5
        SessionRejectReasonBase::IncorrectDataFormatForValue, // 14f, reason 6
        SessionRejectReasonBase::InvalidMsgType,   // reason 11
        SessionRejectReasonBase::TagAppearsMoreThanOnce, // reason 13
        SessionRejectReasonBase::TagSpecifiedOutOfRequiredOrder, // 14g, reason 14
        SessionRejectReasonBase::RepeatingGroupFieldsOutOfOrder, // reason 15
        SessionRejectReasonBase::IncorrectNumInGroupCountForRepeatingGroup, // reason 16
    )]
    reason: SessionRejectReasonBase,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("D").to_owned()),
        seq_num: 5,
        tag: Some(44),
        reason: reason.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize { .. }]
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(ref reject) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(reject.ref_seq_num, 5);
    assert_eq!(
        reject
            .session_reject_reason
            .expect("reject reason must be set"),
        reason,
        "reject reason must be forwarded verbatim ({reason:?})",
    );
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        6,
        "NextNumIn must be incremented after in-sequence Reject ({reason:?})",
    );
    assert!(driver.session_end().is_none());
}

/// Test Cases Scenario 1S(d): an invalid Logon(35=A) received by an acceptor
/// that has not yet established the session escalates after the (optional)
/// Reject - Logout(35=5) with Text(58) referencing the error condition, then
/// disconnect.
#[test]
fn on_deserialize_error_invalid_logon_escalates_when_idle() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("A").to_owned()),
        seq_num: 1,
        tag: Some(1137),
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
    };
    let expected_text = error.to_string();
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize { .. }]
    );
    assert_eq!(out.len(), 2);
    assert_matches!(as_admin(&out[0]), AdminBase::Reject(reject)
        if reject.text.as_deref().unwrap().as_bytes() == expected_text.as_bytes());
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    let AdminBase::Logout(ref logout) = as_admin(&out[1]) else {
        panic!("expected Logout");
    };
    assert_eq!(
        logout.text.as_deref().unwrap().as_bytes(),
        expected_text.as_bytes()
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    // The in-sequence rejected Logon still advances NextNumIn
    // (FIX Session Layer Section 4.5.4).
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

/// Without a recovered header, SequenceReset retains the conservative
/// in-sequence consumption rule, unlike the validated-header path.
#[test]
fn on_deserialize_error_headerless_sequence_reset_consumes_expected_number() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("4").to_owned()),
        seq_num: 5,
        tag: Some(49),
        reason: SessionRejectReasonBase::TagAppearsMoreThanOnce.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize {
            has_header: false,
            ..
        }]
    );
    assert_eq!(out.len(), 1);
    assert_matches!(as_admin(&out[0]), AdminBase::Reject(reject)
        if reject.ref_seq_num == 5 && reject.ref_tag_id == Some(49)
        && reject.ref_msg_type.as_deref() == Some(fix_str!("4"))
        && reject.session_reject_reason == Some(SessionRejectReasonBase::TagAppearsMoreThanOnce.into()));
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
    assert!(driver.session_end().is_none());
}

/// Scenario 1S(d), initiator side: our Logon is out, the peer's Logon
/// response fails decoding - the session can never establish, so it must
/// not linger waiting for the logon timeout: Reject, Logout, disconnect.
#[test]
fn on_deserialize_error_invalid_logon_escalates_when_logon_sent() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);

    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("A").to_owned()),
        seq_num: 1,
        tag: Some(98),
        reason: SessionRejectReasonBase::IncorrectDataFormatForValue.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize { .. }]
    );
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
}

/// A spurious second `Logon<A>` is barred once established, and a decode
/// failure does not waive that: silent disconnect, no Reject. Matches the
/// with-header path
/// (`on_deserialize_error_with_header_logon_when_established_disconnects`);
/// the two used to disagree, the header-less one Rejecting and staying up.
#[test]
fn on_deserialize_error_logon_when_established_disconnects() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("A").to_owned()),
        seq_num: 1,
        tag: Some(1137),
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert!(
        out.is_empty(),
        "§4.3.1: terminate without Logout, and no Reject to a barred message"
    );
}

/// An undecodable message whose MsgType could not be recovered cannot be
/// the `Logon<A>` that a pre-logon state requires, so it fails the gate:
/// silent disconnect, no Reject, NextNumIn untouched. No 1S(d) escalation
/// either - that mandate needs a confirmed 35=A.
#[test]
fn on_deserialize_error_unknown_msg_type_pre_logon_disconnects() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let error = DeserializeErrorKind::Reject {
        msg_type: None,
        seq_num: 1,
        tag: None,
        reason: SessionRejectReasonBase::RequiredTagMissing.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert!(out.is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
}

/// The other half of the unresolvable-MsgType rule: once established there
/// is nothing to gate, so the conservative Reject-and-continue handling
/// stands.
#[test]
fn on_deserialize_error_unknown_msg_type_rejects_when_established() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let error = DeserializeErrorKind::Reject {
        msg_type: None,
        seq_num: 1,
        tag: None,
        reason: SessionRejectReasonBase::RequiredTagMissing.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize { .. }]
    );
    assert_eq!(out.len(), 1, "Reject only, no Logout expected");
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert!(driver.session_end().is_none());
}

/// The gap this closes: in `LogonSent` only `Logon<A>` and `Logout<5>` are
/// permitted (Testcases Section 4.3.1 Scenario 1B(e)), and a decode failure does
/// not buy an exemption. A damaged Heartbeat used to draw a Reject to a
/// peer that had not finished logging on and to advance NextNumIn on the
/// persisted store, while its well-formed twin was disconnected outright.
#[test]
fn on_deserialize_error_non_logon_in_logon_sent_disconnects() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);

    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("0").to_owned()),
        seq_num: 1,
        tag: Some(112),
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert!(
        out.is_empty(),
        "no Reject to a peer that has not completed logon"
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
}

/// `Logout<5>` IS permitted in `LogonSent`, so a damaged one keeps the
/// Reject-and-continue handling - the gate must mirror
/// `check_logon_state`, not blanket-disconnect every non-Logon.
#[test]
fn on_deserialize_error_logout_in_logon_sent_rejects() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);

    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("5").to_owned()),
        seq_num: 1,
        tag: Some(58),
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize { .. }]
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

/// A field-invalid message whose MsgSeqNum is *not* in sequence (too high) must
/// NOT advance NextNumIn - the gap is closed by ResendRequest once an
/// in-sequence message parses. Guards against a naive unconditional increment.
#[test]
fn on_deserialize_error_reject_does_not_increment_when_out_of_sequence() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("D").to_owned()),
        seq_num: 8, // too high - a gap is present
        tag: Some(44),
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
    };
    let out = driver.step_deserialize_error(error.into());
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Deserialize { .. }]
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
}
