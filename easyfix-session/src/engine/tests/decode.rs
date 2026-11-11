use easyfix_core::{
    base_messages::{MsgTypeBase, SessionRejectReasonBase},
    basic_types::{FixStr, TagNum},
    deserializer::{DeserializeErrorKind, GarbledReason, LogoutReason},
    fix_str,
    message::SessionMessage,
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, assert_msg_type, assert_reject, expect_logout};
use crate::{
    application::SessionEndReason,
    initiator::SessionStart,
    settings::SessionSettings,
    test_helpers::{self, serialize_message},
};

/// Rebuild `bytes` with a different `BeginString(8)` value and recomputed
/// `CheckSum(10)`.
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

#[test]
fn on_deserialize_error_garbled() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let error = DeserializeErrorKind::Garbled(GarbledReason::MessageNotWellFormed);
    let out = driver.step_deserialize_error(error.into());

    driver.assert_deserialize_error(false);
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    // Section 4.5.2: garbled messages do not advance NextNumIn.
    assert_eq!(driver.next_target(), 5);
}

#[rstest]
#[case::missing_seq_num(LogoutReason::MsgSeqNumMissing, SessionEndReason::MsgSeqNumNotFound)]
#[case::begin_string_mismatch(
    LogoutReason::BeginStringMismatch,
    SessionEndReason::InvalidBeginString
)]
fn on_deserialize_error_logout(
    #[case] reason: LogoutReason,
    #[case] expected_end: SessionEndReason,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_deserialize_error(DeserializeErrorKind::Logout(reason).into());

    driver.assert_deserialize_error(false);
    driver.assert_closing(expected_end);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

/// Scenario 2(i) vs Section 4.5.2: a recognized-but-wrong FIX version produces
/// `Logout(BeginStringMismatch)`, whereas an undefined identifier is `Garbled`.
#[rstest]
#[case::recognized_wrong_version(
    b"FIX.4.2",
    |kind: &DeserializeErrorKind| matches!(kind, DeserializeErrorKind::Logout(LogoutReason::BeginStringMismatch)),
)]
#[case::undefined_version(
    b"FOO.9.9",
    |kind: &DeserializeErrorKind| matches!(kind, DeserializeErrorKind::Garbled(GarbledReason::InvalidBeginString)),
)]
fn deserialize_wrong_begin_string_classification(
    #[case] begin_string: &'static [u8],
    #[case] check: fn(&DeserializeErrorKind) -> bool,
) {
    let valid = serialize_message(&test_helpers::heartbeat(1, None));
    let bytes = with_begin_string(&valid, begin_string);
    let err = <Message as SessionMessage>::from_bytes(&bytes).unwrap_err();
    let kind = &err.kind;
    assert!(check(kind), "unexpected error kind: {kind:?}");
}

/// Field-level `Reject(35=3)` forwards every deserializer `SessionRejectReason`
/// verbatim and increments `NextNumIn` by 1 (FIX Session Layer Section 4.5.4).
#[rstest]
fn on_deserialize_error_reject_forwards_reason_and_increments_next_num_in(
    #[values(
        SessionRejectReasonBase::InvalidTagNumber, // 14a, reason 0
        SessionRejectReasonBase::RequiredTagMissing, // 14b, reason 1
        SessionRejectReasonBase::TagNotDefinedForThisMessageType, // 14c, reason 2
        SessionRejectReasonBase::TagSpecifiedWithoutAValue, // 14d, reason 4
        SessionRejectReasonBase::ValueIsIncorrect, // 14e, reason 5
        SessionRejectReasonBase::IncorrectDataFormatForValue, // 14f, reason 6
        SessionRejectReasonBase::InvalidMsgType, // reason 11
        SessionRejectReasonBase::TagAppearsMoreThanOnce, // reason 13
        SessionRejectReasonBase::TagSpecifiedOutOfRequiredOrder, // 14g, reason 14
        SessionRejectReasonBase::RepeatingGroupFieldsOutOfOrder, // reason 15
        SessionRejectReasonBase::IncorrectNumInGroupCountForRepeatingGroup, // reason 16
    )]
    reason: SessionRejectReasonBase,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("D").to_owned()),
        seq_num: 5,
        tag: Some(44),
        reason: reason.into(),
    };
    let out = driver.step_deserialize_error(error.into());

    driver.assert_deserialize_error(false);
    assert_eq!(out.len(), 1);
    assert_reject(&out[0], 5, Some(44), reason);
    assert_eq!(driver.next_target(), 6);
    assert!(driver.session_end().is_none());
}

/// Scenario 1S(d) / 1B(d): an undecodable `Logon(35=A)` in `Idle` or `LogonSent`
/// escalates to `Reject<3>` + `Logout<5>` carrying the error text, then closes,
/// advancing `NextNumIn` (Section 4.5.4).
#[rstest]
#[case::idle(false, 1137, SessionRejectReasonBase::ValueIsIncorrect)]
#[case::logon_sent(true, 98, SessionRejectReasonBase::IncorrectDataFormatForValue)]
fn on_deserialize_error_invalid_logon_escalates_pre_logon(
    #[case] initiator: bool,
    #[case] tag: TagNum,
    #[case] reason: SessionRejectReasonBase,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("A").to_owned()),
        seq_num: 1,
        tag: Some(tag),
        reason: reason.into(),
    };
    let expected_text = error.to_string();
    let out = driver.step_deserialize_error(error.into());

    driver.assert_deserialize_error(false);
    assert_eq!(out.len(), 2);
    let reject = assert_reject(&out[0], 1, Some(tag.into()), reason);
    assert_eq!(
        reject.text.as_deref().unwrap().as_bytes(),
        expected_text.as_bytes()
    );
    let logout = expect_logout(&out[1]);
    assert_eq!(
        logout.text.as_deref().unwrap().as_bytes(),
        expected_text.as_bytes()
    );
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(driver.next_target(), 2);
}

/// Without a recovered header, `SequenceReset` retains the conservative
/// in-sequence consumption rule, unlike the validated-header path.
#[test]
fn on_deserialize_error_headerless_sequence_reset_consumes_expected_number() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("4").to_owned()),
        seq_num: 5,
        tag: Some(49),
        reason: SessionRejectReasonBase::TagAppearsMoreThanOnce.into(),
    };
    let out = driver.step_deserialize_error(error.into());

    driver.assert_deserialize_error(false);
    assert_eq!(out.len(), 1);
    let reject = assert_reject(
        &out[0],
        5,
        Some(49),
        SessionRejectReasonBase::TagAppearsMoreThanOnce,
    );
    assert_eq!(reject.ref_msg_type.as_deref(), Some(fix_str!("4")));
    assert_eq!(driver.next_target(), 6);
    assert!(driver.session_end().is_none());
}

enum HeaderlessState {
    Idle,
    LogonSent,
    Established,
}

/// Headerless decode failures whose `MsgType` is disallowed in the current
/// logon state (missing `MsgType` pre-logon, non-Logon/Logout in `LogonSent`,
/// spurious `Logon` when `Established`) disconnect silently with no `Reject`
/// and `NextNumIn` untouched (Section 4.3.1, Scenario 1B(e)).
#[rstest]
#[case::idle_missing_msg_type(
    HeaderlessState::Idle,
    None,
    None,
    SessionRejectReasonBase::RequiredTagMissing
)]
#[case::logon_sent_heartbeat(
    HeaderlessState::LogonSent,
    Some(fix_str!("0")),
    Some(112),
    SessionRejectReasonBase::ValueIsIncorrect
)]
#[case::established_logon(
    HeaderlessState::Established,
    Some(fix_str!("A")),
    Some(1137),
    SessionRejectReasonBase::ValueIsIncorrect
)]
fn on_deserialize_error_headerless_disallowed_msg_type_disconnects_silently(
    #[case] state: HeaderlessState,
    #[case] msg_type: Option<&'static FixStr>,
    #[case] tag: Option<TagNum>,
    #[case] reason: SessionRejectReasonBase,
) {
    let mut driver = match state {
        HeaderlessState::Idle => EngineDriver::new(SessionSettings::default()),
        HeaderlessState::LogonSent => {
            let mut d = EngineDriver::new(SessionSettings::default());
            let _ = d.open_initiator(SessionStart::Resume);
            d
        }
        HeaderlessState::Established => EngineDriver::logged_on(SessionSettings::default()),
    };
    let error = DeserializeErrorKind::Reject {
        msg_type: msg_type.map(ToOwned::to_owned),
        seq_num: 1,
        tag,
        reason: reason.into(),
    };
    let out = driver.step_deserialize_error(error.into());

    assert!(driver.handler().input_errors().is_empty());
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert!(out.is_empty());
    assert_eq!(driver.next_target(), 1);
}

/// Headerless decode failures allowed by the logon-state gate (`Logout<5>` in
/// `LogonSent`, unresolvable `MsgType` once `Established`) keep conservative
/// `Reject`-and-continue handling.
#[rstest]
#[case::established_missing_msg_type(true, None, None, SessionRejectReasonBase::RequiredTagMissing)]
#[case::logon_sent_logout(
    false,
    Some(fix_str!("5")),
    Some(58),
    SessionRejectReasonBase::ValueIsIncorrect
)]
fn on_deserialize_error_headerless_permitted_rejects_and_advances(
    #[case] established: bool,
    #[case] msg_type: Option<&'static FixStr>,
    #[case] tag: Option<TagNum>,
    #[case] reason: SessionRejectReasonBase,
) {
    let mut driver = if established {
        EngineDriver::logged_on(SessionSettings::default())
    } else {
        let mut d = EngineDriver::new(SessionSettings::default());
        let _ = d.open_initiator(SessionStart::Resume);
        d
    };
    let error = DeserializeErrorKind::Reject {
        msg_type: msg_type.map(ToOwned::to_owned),
        seq_num: 1,
        tag,
        reason: reason.into(),
    };
    let out = driver.step_deserialize_error(error.into());

    driver.assert_deserialize_error(false);
    assert_eq!(out.len(), 1);
    assert_reject(&out[0], 1, tag.map(Into::into), reason);
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 2);
}

/// An out-of-sequence (too-high) headerless `Reject` error must NOT advance
/// `NextNumIn`.
#[test]
fn on_deserialize_error_reject_does_not_increment_when_out_of_sequence() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let error = DeserializeErrorKind::Reject {
        msg_type: Some(fix_str!("D").to_owned()),
        seq_num: 8,
        tag: Some(44),
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
    };
    let out = driver.step_deserialize_error(error.into());

    driver.assert_deserialize_error(false);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_eq!(driver.next_target(), 5);
}
