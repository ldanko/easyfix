use std::{assert_matches, ptr};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase, SessionStatusBase},
    basic_types::{FixStr, TimePrecision, UtcTimestamp},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;
use tokio::time::Duration;

use super::support::{EngineDriver, RecordedInputError, TimeoutEvent, assert_msg_type};
use crate::{
    application::{EndContext, SessionEndReason, ValidationError},
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, as_admin, nz_seq, timestamp_offset_secs},
};

#[rstest]
#[case::sender_comp_id(
    ValidationError::CompIdMismatch {
        tag: 49,
        expected: fix_str!("TARGET").to_owned(),
    },
    Some((SessionRejectReasonBase::CompIdProblem, 49)),
    fix_str!("SenderCompID does not match"),
    Some(EndContext::Closing(SessionEndReason::InvalidCompId)),
)]
#[case::target_comp_id(
    ValidationError::CompIdMismatch {
        tag: 56,
        expected: fix_str!("SENDER").to_owned(),
    },
    Some((SessionRejectReasonBase::CompIdProblem, 56)),
    fix_str!("TargetCompID does not match"),
    Some(EndContext::Closing(SessionEndReason::InvalidCompId)),
)]
#[case::missing_orig_sending_time(
    ValidationError::MissingOrigSendingTime,
    Some((SessionRejectReasonBase::RequiredTagMissing, 122)),
    fix_str!("Required tag missing: OrigSendingTime(122)"),
    None,
)]
#[case::orig_sending_time_after_sending_time(
    ValidationError::OrigSendingTimeAfterSendingTime,
    Some((SessionRejectReasonBase::SendingTimeAccuracyProblem, 122)),
    fix_str!("OrigSendingTime(122) after SendingTime(52)"),
    Some(EndContext::Closing(
        SessionEndReason::InvalidOrigSendingTime,
    )),
)]
#[case::sequence_too_low(
    ValidationError::MsgSeqNumTooLow { expected: 2 },
    None,
    fix_str!("MsgSeqNum too low, expected 2, got 1"),
    Some(EndContext::Closing(SessionEndReason::MsgSeqNumTooLow)),
)]
fn header_validation_reports_original_message_and_applies_refusal(
    #[case] expected: ValidationError,
    #[case] reject: Option<(SessionRejectReasonBase, i64)>,
    #[case] text: &'static FixStr,
    #[case] disconnect: Option<EndContext>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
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
            driver
                .storage_mut()
                .set_next_target_msg_seq_num(nz_seq(2))
                .unwrap();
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
        assert_matches!(as_admin(&out[idx]), AdminBase::Reject(ref reject)
            if reject.session_reject_reason == Some(reason.into())
                && reject.ref_tag_id == Some(tag)
                && reject.ref_seq_num == 1
                && reject.text.as_deref() == Some(text));
        idx += 1;
    }
    if disconnect.is_some() {
        assert_matches!(as_admin(&out[idx]), AdminBase::Logout(ref logout)
            if logout.text.as_deref() == Some(text));
        idx += 1;
    }
    assert_eq!(out.len(), idx, "{expected:?}");
    assert_eq!(
        driver.session_end().map(|end| end.context),
        disconnect,
        "{expected:?}"
    );
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        2,
        "{expected:?}"
    );
}

/// Test Cases Section 4.5.1 Scenario 2(g) puts no sequence-number qualifier on
/// `PossDupFlag(43)=Y` without `OrigSendingTime(122)`: Reject with
/// `SessionRejectReason(373)=1` and increment NextNumIn. A message in
/// sequence never reached the too-low branch these checks used to live in.
#[test]
fn poss_dup_in_sequence_missing_orig_time_rejects_and_advances() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_poss_dup_flag(Some(true));

    let out = driver.step_input(msg);

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(ref rej) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(
        rej.session_reject_reason,
        Some(SessionRejectReasonBase::RequiredTagMissing.into())
    );
    assert_eq!(rej.ref_tag_id, Some(122));
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert!(driver.session_end().is_none());
}

/// A too-low `PossDupFlag(43)=Y` message missing `OrigSendingTime(122)` draws
/// `Reject<3>` (`RequiredTagMissing`, tag 122) without disconnecting or
/// advancing `NextNumIn`.
#[test]
fn too_low_poss_dup_missing_orig_time_rejects_without_advancing() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_poss_dup_flag(Some(true));

    let out = driver.step_input(msg);

    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num: 1,
            error: ValidationError::MissingOrigSendingTime,
            ..
        }]
    );
    assert_eq!(out.len(), 1);
    assert_matches!(as_admin(&out[0]), AdminBase::Reject(ref rej)
        if rej.ref_seq_num == 1
            && rej.ref_tag_id == Some(122)
            && rej.session_reject_reason == Some(SessionRejectReasonBase::RequiredTagMissing.into())
            && rej.text.as_deref() == Some(fix_str!("Required tag missing: OrigSendingTime(122)")));
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
}

/// Scenario 2(f): `PossDupFlag(43)=Y` with `OrigSendingTime(122)` after
/// `SendingTime(52)` and MsgSeqNum as expected - Reject with `373=10` and
/// increment NextNumIn. The Logout + disconnect that follow are the
/// scenario's optional step 3.
#[test]
fn poss_dup_in_sequence_orig_time_after_sending_rejects_and_advances() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_sending_time(UtcTimestamp::now(TimePrecision::Nanos));
    msg.set_poss_dup_flag(Some(true));
    msg.set_orig_sending_time(Some(timestamp_offset_secs(10)));

    let out = driver.step_input(msg);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::InvalidOrigSendingTime
        ))
    );

    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(ref rej) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(
        rej.session_reject_reason,
        Some(SessionRejectReasonBase::SendingTimeAccuracyProblem.into())
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
}

/// Too-low `PossDupFlag(43)=Y` with `OrigSendingTime(122)` after
/// `SendingTime(52)`: Reject (`373=10`, tag 122), Logout + disconnect, and
/// `NextNumIn` stays put.
#[test]
fn too_low_poss_dup_orig_time_after_sending_rejects_and_disconnects() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_sending_time(UtcTimestamp::now(TimePrecision::Nanos));
    msg.set_poss_dup_flag(Some(true));
    msg.set_orig_sending_time(Some(timestamp_offset_secs(10)));

    let out = driver.step_input(msg);

    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num: 1,
            error: ValidationError::OrigSendingTimeAfterSendingTime,
            ..
        }]
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::InvalidOrigSendingTime
        ))
    );
    assert_eq!(out.len(), 2);
    assert_matches!(as_admin(&out[0]), AdminBase::Reject(ref rej)
        if rej.ref_seq_num == 1
            && rej.ref_tag_id == Some(122)
            && rej.session_reject_reason
                == Some(SessionRejectReasonBase::SendingTimeAccuracyProblem.into()));
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
}

/// The PossDup check must run AFTER the too-high check. A PossDup message
/// that opens a gap has to draw a ResendRequest: a Reject would leave the
/// gap unrecovered and could not even advance NextNumIn, the message not
/// being in sequence. It is revalidated in sequence when the queue drains.
#[test]
fn poss_dup_too_high_requests_resend_instead_of_rejecting() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let mut msg = test_helpers::heartbeat(5, None);
    msg.set_poss_dup_flag(Some(true));

    let out = driver.step_input(msg);

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);

    // Once 1..=4 fill the gap, the parked seq 5 is revalidated in sequence and rejected.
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
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
}

/// State matrix (FIX Session Layer Section 4.10): a too-low MsgSeqNum WITHOUT
/// PossDupFlag is a fatal desync - the dispatched message produces a
/// `Logout(SessionStatus=ReceivedMsgSeqNumTooLow)` + disconnect, and NextNumIn
/// is NOT advanced.
#[test]
fn too_low_no_poss_dup_logs_out_and_disconnects() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    // seq 1 << 5, no PossDupFlag.
    let out = driver.step_input(test_helpers::heartbeat(1, None));
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::MsgSeqNumTooLow))
    );

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let AdminBase::Logout(lo) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert_eq!(
        lo.session_status,
        Some(SessionStatusBase::ReceivedMsgSeqNumTooLow.into())
    );
    // A too-low message must not advance NextNumIn.
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
}

/// Scenario 2(e): a too-low message WITH `PossDupFlag=Y` and a valid
/// `OrigSendingTime` is a benign duplicate - silently discarded (`Handled`),
/// not dispatched, no admin reply, and NextNumIn unchanged.
#[test]
fn too_low_poss_dup_duplicate_is_discarded() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_sending_time(UtcTimestamp::now(TimePrecision::Nanos));
    msg.set_poss_dup_flag(Some(true));
    msg.set_orig_sending_time(Some(timestamp_offset_secs(-10)));

    let out = driver.step_input(msg);

    assert!(driver.session_end().is_none());
    assert!(out.is_empty());
    assert!(driver.handler().admin_in().is_empty());
    assert!(driver.handler().input_errors().is_empty());
    // A duplicate must not advance NextNumIn.
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
}

/// Scenario 14: an in-sequence message
/// with a wrong CompID is Rejected (`SessionRejectReason=CompIdProblem`),
/// followed by a Logout + disconnect (CompID problems are fatal), and the
/// in-sequence rejected message still advances NextNumIn.
#[test]
fn wrong_comp_id_rejects_then_logs_out_and_disconnects() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_sender_comp_id(fix_str!("WRONG").to_owned());

    let out = driver.step_input(msg);

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidCompId))
    );
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(rj) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(
        rj.session_reject_reason,
        Some(SessionRejectReasonBase::CompIdProblem.into())
    );
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    // The in-sequence rejected message still advances NextNumIn.
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

/// Wire-level pin for Scenario 2(o): an in-sequence message whose
/// SendingTime is outside `max_latency` must produce Reject(373=10) **followed
/// by** a Logout(35=5) and a disconnect, with NextNumIn advanced - not a bare
/// Reject that leaves the session established (FIX Session Layer Section 4.2.3).
#[test]
fn stale_sending_time_rejects_then_logs_out_and_disconnects() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_latency: Some(Duration::from_secs(2)),
        ..Default::default()
    });

    // In-sequence Heartbeat (seq 1 == next_target) with a stale SendingTime.
    let mut msg = test_helpers::heartbeat(1, None);
    msg.set_sending_time(timestamp_offset_secs(-300));

    let out = driver.step_input(msg);

    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num: 1,
            error: ValidationError::SendingTimeAccuracy { max_latency },
            ..
        }] if *max_latency == Duration::from_secs(2)
    );
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::SendingTimeAccuracyProblem
        ))
    );
    // The rejected in-sequence message still advances NextNumIn.
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    // Reject(373=10) is emitted first, then the Logout(35=5).
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(ref rj) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(
        rj.session_reject_reason.expect("reject reason must be set"),
        SessionRejectReasonBase::SendingTimeAccuracyProblem
    );
    assert_eq!(rj.ref_tag_id, Some(52));
    assert_eq!(
        rj.text.as_deref(),
        Some(fix_str!("SendingTime accuracy problem"))
    );
    assert_matches!(as_admin(&out[1]), AdminBase::Logout(ref logout)
        if logout.text.as_deref() == Some(fix_str!("SendingTime accuracy problem")));
}

/// SequenceReset<4> and Reject<3> are not special-cased out of the logon
/// gate. FIX Session Layer Section 4.3.1 / Test Cases Section 4.4.2 Scenario 2S (acceptor,
/// `Idle`) and Test Cases Section 4.3.1 Scenario 1B(e) (initiator, `LogonSent`) put
/// every non-Logon frame on the disconnect path. The "process without regard
/// to MsgSeqNum" licence a SequenceReset-Reset enjoys (Section 4.8.8, Transport
/// Section 4.5) suspends the *sequence* checks only - which makes it the sharpest
/// case: as the first frame of a connection it would otherwise drive
/// `set_next_target_msg_seq_num` on a persisted store and leave the session
/// unusable across reconnects, and a Reject would bump NextNumIn for a peer
/// that never logged on.
///
/// Scenario 2S: log an error and disconnect - Section 4.3.1 says "without
/// Logout(35=5) processing", so nothing goes on the wire and the counters
/// stay where they were.
///
/// The rest of the table is every other type a peer could open with - the
/// keep-alive pair, a ResendRequest, an application message - so the gate is
/// pinned as a whitelist, not as a list of known offenders. A Logout is the
/// one type whose verdict depends on the state: in `LogonSent` it is the
/// acceptor's way to refuse the connection, so only `Idle` treats it as a
/// non-Logon first message.
///
/// The positive controls below pin what the gate must keep admitting:
/// in `LogonSent` the peer's Logon acknowledgement and the Logout an acceptor
/// sends to refuse the connection (Scenario 1B, 1S(d)); in `LogoutSent` the
/// messages already on the wire, SequenceReset and Reject included.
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
    let msg_type = SessionMessage::msg_type(&*msg);

    let out = driver.step_input(msg);

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState)),
        "{msg_type} (logon_sent={logon_sent})"
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        expected_sender
    );
    assert!(
        out.is_empty(),
        "{msg_type} (logon_sent={logon_sent}): nothing goes on the wire"
    );
}

#[rstest]
fn pre_logon_gate_accepts_logon_response_or_refusal(
    #[values(
        test_helpers::logon(1, fix_str!("TARGET"), fix_str!("SENDER")),
        test_helpers::logout(1)
    )]
    msg: Box<Message>,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);
    let msg_type = SessionMessage::msg_type(&*msg);

    let out = driver.step_input(msg);

    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(driver.handler().admin_in(), &[(1, msg_type)]);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert!(driver.session_end().is_none());
    if msg_type == MsgTypeBase::Logout {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
        assert!(driver.deadline(TimeoutEvent::PeerClose).is_some());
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
    let _ = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    let msg_type = SessionMessage::msg_type(&*msg);

    let out = driver.step_input(msg);

    assert!(out.is_empty());
    assert!(driver.handler().input_errors().is_empty());
    assert_eq!(driver.handler().admin_in(), &[(1, msg_type)]);
    assert!(driver.session_end().is_none());
    let expected_target = if msg_type == MsgTypeBase::SequenceReset {
        100
    } else {
        2
    };
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        expected_target
    );
}

/// Negative control for the same arm: a `Logon<A>` is not traffic already
/// on the wire. FIX Transport Section 8.7 leaves Logout Pending only by
/// disconnecting or by the peer's Logout acknowledgement, so admitting one
/// would revive a session whose Logout has already been sent - and disarm
/// `logout_deadline` with it, leaving nothing to end the connection. The
/// disconnect is silent: the peer already has our Logout, and a second one
/// would only consume a `MsgSeqNum` (Section 4.6.4).
#[test]
fn on_logon_while_logout_in_flight_disconnects() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let _ = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });

    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert!(out.is_empty());
    assert!(driver.deadline(TimeoutEvent::Logout).is_some());
}

/// A well-formed second `Logon<A>` over an established session, without
/// `ResetSeqNumFlag(141)=Y`: the only mid-session re-Logon FIX Session
/// Layer Section 4.4.2 admits is the reset one, so this is a state violation, not a
/// resync. The spec covers a duplicate *connection* (Section 4.6.4: terminate
/// without sending a message, since a Reject or Logout would consume a
/// `MsgSeqNum`) rather than a duplicate Logon on the same connection; the
/// engine takes the same silent path, and both counters stay put. Clean-path
/// companion to the broken-body variant
/// `on_deserialize_error_with_header_logon_when_established_disconnects`.
#[test]
fn on_logon_second_logon_without_reset_flag_disconnects_silently() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(5))
        .unwrap();

    let out = driver.step_input(test_helpers::logon(
        5,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert!(out.is_empty(), "silent disconnect");
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 5);
}

/// `MsgSeqNum(34)=0` names no message - numbering starts at 1 (FIX Session
/// Layer Section 4.1) - and the codec lets the zero through on purpose: which zeros
/// are legal is a per-tag question (`EndSeqNo(16)=0` is one), so the session
/// layer is where tag 34 has to be judged. Zero is below every possible
/// `NextNumIn`, so it takes the too-low path of Test Cases Section 4.5.1 Scenario
/// 2(c): `Logout<5>` naming both numbers, no `Reject<3>`, then disconnect,
/// with `NextNumIn` untouched. The same verdict whether the zero arrives
/// mid-session or on the very first Logon, where Scenario 1S(d) asks for the
/// same Logout-with-Text farewell.
#[rstest]
#[case(true, test_helpers::heartbeat(0, None))]
#[case(false, test_helpers::logon(0, fix_str!("TARGET"), fix_str!("SENDER")))]
fn msg_seq_num_zero_is_too_low(#[case] logged_on: bool, #[case] msg: Box<Message>) {
    let mut driver = if logged_on {
        EngineDriver::logged_on(SessionSettings::default())
    } else {
        EngineDriver::new(SessionSettings::default())
    };

    let out = driver.step_input(msg);

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::MsgSeqNumTooLow)),
        "logged_on={logged_on}"
    );
    assert_eq!(
        out.len(),
        1,
        "no Reject accompanies the Logout (logged_on={logged_on})"
    );
    let AdminBase::Logout(lo) = as_admin(&out[0]) else {
        panic!("expected Logout (logged_on={logged_on})");
    };
    assert_eq!(
        lo.session_status,
        Some(SessionStatusBase::ReceivedMsgSeqNumTooLow.into())
    );
    assert_eq!(
        lo.text.as_deref(),
        Some(fix_str!("MsgSeqNum too low, expected 1, got 0"))
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
}
