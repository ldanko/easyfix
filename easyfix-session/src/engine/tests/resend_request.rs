use std::{assert_matches, num::NonZeroUsize, time::Duration};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    basic_types::SeqNum,
    fix_str,
    message::HeaderAccess,
};
use easyfix_test_messages::{Body, Message};
use rstest::rstest;
use tokio::time;

use super::{
    resend_support::{assert_resend_request, assert_single_resend_request},
    support::{EngineDriver, RecordedInputError, TimeoutEvent, assert_msg_type},
};
use crate::{
    application::{
        EndContext, InputAction, SessionEndReason, Termination, TimeoutKind, ValidationError,
    },
    initiator::SessionStart,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, as_admin, nz_seq},
};

#[track_caller]
fn driver_with_sent_orders(count: SeqNum) -> EngineDriver {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    for _ in 0..count {
        assert_eq!(
            driver
                .step_send(test_helpers::new_order_single_with_empty_header())
                .len(),
            1
        );
    }
    driver
}

#[track_caller]
fn assert_replayed_seq_nums(out: &[Message], expected: impl IntoIterator<Item = SeqNum>) {
    let mut actual = Vec::with_capacity(out.len());
    for msg in out {
        assert_eq!(msg.poss_dup_flag(), Some(true));
        actual.push(msg.msg_seq_num());
    }
    let expected: Vec<SeqNum> = expected.into_iter().collect();
    assert_eq!(actual, expected);
}

// --- ResendRequest ---

#[test]
fn on_resend_request_normal() {
    let mut driver = driver_with_sent_orders(9);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 10);

    let out = driver.step_input(test_helpers::resend_request(1, 1, 5));
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert_replayed_seq_nums(&out, 1..=5);
}

#[test]
fn on_resend_request_end_zero_normalized() {
    let mut driver = driver_with_sent_orders(9);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 10);

    // end_seq_no=0 normalized to next_sender-1=9.
    let out = driver.step_input(test_helpers::resend_request(1, 1, 0));
    assert_replayed_seq_nums(&out, 1..=9);
}

#[test]
fn on_resend_request_too_high_seq() {
    let mut driver = driver_with_sent_orders(9);

    // msg seq=5, but target expects 1 -> too high (manual check).
    // Peer's retransmission (1..=3) completes before our own ResendRequest (1..=4)
    // goes out (FIX Session Layer Section 4.8.8).
    let out = driver.step_input(test_helpers::resend_request(5, 1, 3));
    assert_eq!(out.len(), 4);
    assert_replayed_seq_nums(&out[..3], 1..=3);
    assert_resend_request(&out[3], 1, 4);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);

    // Filling 1..=4 drains the parked ResendRequest at seq 5 without re-replaying.
    for seq in 1..=4 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
}

#[test]
fn on_resend_request_consecutive_requests() {
    let mut driver = driver_with_sent_orders(19);

    let out1 = driver.step_input(test_helpers::resend_request(1, 1, 5));
    assert_replayed_seq_nums(&out1, 1..=5);

    let out2 = driver.step_input(test_helpers::resend_request(2, 10, 15));
    assert_replayed_seq_nums(&out2, 10..=15);
}

/// A ResendRequest whose own MsgSeqNum is too low (below NextNumIn, no
/// PossDup) is a fatal desync like any inbound message - Logout + disconnect.
#[test]
fn on_resend_request_too_low_logs_out_and_disconnects() {
    let mut driver = driver_with_sent_orders(9);
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    // ResendRequest MsgSeqNum=1 << expected 5.
    let out = driver.step_input(test_helpers::resend_request(1, 1, 3));
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::MsgSeqNumTooLow))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

/// A range naming no message draws Reject 373=5 on tag 7 and still advances
/// NextNumIn (Testcases Section 4.5.13 Scenario 14(e)). `BeginSeqNo(7)=0` names none
/// because sequence numbers start at 1 (Session Layer Section 4.1) - queueing it
/// would put a gap-fill stamped `MsgSeqNum(34)=0` on the wire. An inverted
/// range is none of the three forms Section 4.8.2 admits - unchecked it queues an
/// empty range and the peer gets silence.
#[rstest]
#[case("zero begin", 1, 0, 0)]
#[case("inverted range", 1, 10, 5)]
#[case("zero begin above gap", 3, 0, 0)]
#[case("inverted range above gap", 3, 10, 5)]
fn on_resend_request_with_a_range_naming_no_message_rejects_before_callback(
    #[case] name: &'static str,
    #[case] seq: u32,
    #[case] begin: u32,
    #[case] end: u32,
) {
    let mut driver = driver_with_sent_orders(19);

    let out = driver.step_input(test_helpers::resend_request(seq, begin, end));
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num,
            error: ValidationError::InvalidResendRange,
            ..
        }] if *seq_num == seq,
        "{name}"
    );
    assert!(driver.handler().admin_in().is_empty(), "{name}");

    let expected_len = if seq == 1 { 1 } else { 2 };
    assert_eq!(out.len(), expected_len, "{name}");
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(reject) = as_admin(&out[0]) else {
        panic!("expected Reject: {name}");
    };
    assert_eq!(
        reject.session_reject_reason,
        Some(SessionRejectReasonBase::ValueIsIncorrect.into()),
        "{name}"
    );
    assert_eq!(reject.ref_tag_id, Some(7), "{name}: BeginSeqNo");
    assert_eq!(reject.ref_seq_num, seq, "{name}");

    if seq == 1 {
        // Scenario 14(e): an in-sequence Reject consumes the number.
        assert_eq!(
            driver.storage().next_target_msg_seq_num().get(),
            2,
            "{name}"
        );
    } else {
        assert_eq!(
            driver.storage().next_target_msg_seq_num().get(),
            1,
            "{name}"
        );
        assert_resend_request(&out[1], 1, 2);
        let admin_before = driver.handler().admin_in().len();
        let errors_before = driver.handler().input_errors().len();
        for missing in 1..seq {
            let reply = driver.step_input(test_helpers::heartbeat(missing, None));
            assert!(
                reply.is_empty(),
                "{name}: no extra Reject or retransmission after draining seq {seq}"
            );
        }
        // The rejected request consumes its number after recovery,
        // without another callback, Reject, or retransmission.
        assert_eq!(
            driver.storage().next_target_msg_seq_num().get(),
            seq + 1,
            "{name}"
        );
        assert_eq!(
            driver.handler().admin_in().len(),
            admin_before + usize::try_from(seq - 1).unwrap(),
            "{name}"
        );
        assert_eq!(
            driver.handler().input_errors().len(),
            errors_before,
            "{name}"
        );
    }
}

/// Boundary the range check must not swallow: `begin == end` requests a
/// single message (Section 4.8.2).
#[test]
fn on_resend_request_single_message_range_accepted() {
    let mut driver = driver_with_sent_orders(9);

    let out = driver.step_input(test_helpers::resend_request(1, 5, 5));
    assert_replayed_seq_nums(&out, [5]);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

/// `EndSeqNo(16)=0` is infinity, so it is exempt from the `begin > end`
/// check: open-ended from a seq num we have not reached is well-formed and
/// must not draw a Reject.
///
/// Silence here is a decision, not an oversight. Unlike a zero or inverted
/// range, this one is judged against our counters rather than against the
/// value itself, and a peer that outlived our storage sends it legitimately,
/// so Rejecting would blame the wrong side. The engine logs a warning
/// instead (not asserted here; no log-capture harness in this suite).
#[test]
fn on_resend_request_begin_above_next_sender_with_end_zero_accepted() {
    let mut driver = driver_with_sent_orders(2);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 3);

    let out = driver.step_input(test_helpers::resend_request(1, 5, 0));
    assert!(out.is_empty(), "empty normalized range emits nothing");
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

/// A second sequence gap after the first one was fully recovered must
/// trigger a fresh ResendRequest (Session Layer 4.8.1; Scenario 2(b)).
/// Guards against suppression-forever: the `resend_range` left over from
/// the first gap is stale once NextNumIn has moved past its end and must
/// not suppress requests for later gaps.
#[test]
fn second_gap_after_recovery_sends_fresh_resend_request() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    // First gap: heartbeat seq 3 while expecting 1 -> RR 1..=2, 3 parked.
    let out = driver.step_input(test_helpers::heartbeat(3, None));
    assert_single_resend_request(&out, 1, 2);
    // Peer redelivers 1 and 2; the parked 3 is then drained.
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert!(
        driver
            .step_input(test_helpers::heartbeat(2, None))
            .is_empty()
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 4);
    // Second gap: heartbeat 6 -> RR 4..=5.
    let out = driver.step_input(test_helpers::heartbeat(6, None));
    assert_single_resend_request(&out, 4, 5);
}

/// While the first gap is still outstanding, another too-high message
/// whose implied request is covered by the outstanding range must NOT
/// produce a duplicate ResendRequest (`send_redundant_resend_requests`
/// disabled).
#[test]
fn covered_gap_request_stays_suppressed_while_outstanding() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_single_resend_request(&out, 1, 4);
    // Second too-high message: the implied request is still 1..=4
    // (clamped to the parked 5) - covered, so suppressed.
    let out = driver.step_input(test_helpers::heartbeat(7, None));
    assert!(out.is_empty(), "covered request must stay suppressed");
}

/// With `send_redundant_resend_requests` the covered request goes out again -
/// the same clamped range - for peers known to drop a `ResendRequest<2>`.
#[test]
fn covered_gap_request_repeats_with_send_redundant_resend_requests() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        send_redundant_resend_requests: true,
        ..Default::default()
    });
    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_single_resend_request(&out, 1, 4);

    let out = driver.step_input(test_helpers::heartbeat(7, None));
    assert_single_resend_request(&out, 1, 4);
}

#[rstest]
fn inbound_queue_limit_is_optional(#[values(false, true)] limited: bool) {
    assert!(
        SessionSettings::default()
            .max_inbound_queued_messages
            .is_none()
    );
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_inbound_queued_messages: limited.then_some(const { NonZeroUsize::new(100).unwrap() }),
        ..Default::default()
    });

    let first = driver.step_input(test_helpers::heartbeat(2, None));
    assert_single_resend_request(&first, 1, 1);
    for seq in 3..=101 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);

    let out = driver.step_input(test_helpers::heartbeat(102, None));

    if !limited {
        assert!(out.is_empty());
        assert!(driver.session_end().is_none());
        assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
        // Delivering seq 1 drains all 101 parked messages (2..=102).
        assert!(
            driver
                .step_input(test_helpers::heartbeat(1, None))
                .is_empty()
        );
        assert_eq!(driver.storage().next_target_msg_seq_num().get(), 103);
        return;
    }

    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::InboundQueueLimitExceeded
        ))
    );
    assert_eq!(out.len(), 1, "only one farewell Logout");
    assert_matches!(as_admin(&out[0]), AdminBase::Logout(logout)
    if logout.text.as_deref() == Some(fix_str!(
        "Inbound queue limit 100 exceeded, expecting MsgSeqNum 1"
    )));
}

#[test]
fn inbound_queue_at_limit_replaces_an_existing_sequence_number() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_inbound_queued_messages: NonZeroUsize::new(1),
        ..Default::default()
    });

    let mut original = test_helpers::new_order_single(2);
    if let Body::NewOrderSingle(ref mut order) = *original.body {
        order.cl_ord_id = fix_str!("ORIGINAL").to_owned();
    }
    let out = driver.step_input(original);
    assert_single_resend_request(&out, 1, 1);

    let mut replacement = test_helpers::new_order_single(2);
    if let Body::NewOrderSingle(ref mut order) = *replacement.body {
        order.cl_ord_id = fix_str!("REPLACEMENT").to_owned();
    }
    let out = driver.step_input(replacement);
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);

    // Closing the gap delivers the replacement rather than the original.
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 3);
    assert_eq!(driver.handler().app_in().len(), 1);
    assert_matches!(
        &*driver.handler().app_in()[0].body,
        Body::NewOrderSingle(order) if order.cl_ord_id == fix_str!("REPLACEMENT")
    );
}

#[test]
fn inbound_queue_capacity_is_released_after_gap_recovery() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_inbound_queued_messages: NonZeroUsize::new(1),
        ..Default::default()
    });

    let out = driver.step_input(test_helpers::heartbeat(2, None));
    assert_single_resend_request(&out, 1, 1);
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 3);

    // Slot was freed, so parking seq 4 succeeds without hitting the limit of 1.
    let out = driver.step_input(test_helpers::heartbeat(4, None));
    assert!(driver.session_end().is_none());
    assert_single_resend_request(&out, 3, 3);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 3);
}

/// Drop-and-request for an unparseable too-high message extends the
/// request THROUGH its seq num even when a parseable message is already
/// parked in the queue - the clamp to the lowest parked message applies
/// only to the park-and-request strategy (Session Layer 4.8.2 sanctions
/// both; redundant redelivery of a parked seq num is ignored as a
/// PossDup duplicate).
#[test]
fn broken_too_high_requests_through_even_with_queued_messages() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let out = driver.step_input(test_helpers::heartbeat(7, None));
    assert_single_resend_request(&out, 5, 6);
    // Broken-body message at 9: cannot be parked - request through 9.
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(9),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);
    assert_single_resend_request(&out, 5, 9);
}

/// The full drop-and-request loop across TWO gaps: a broken-body too-high
/// message arriving after an earlier gap was recovered must still trigger
/// its ResendRequest - otherwise the dropped message is never redelivered
/// and inbound processing stalls.
#[test]
fn broken_too_high_after_recovered_gap_requests_resend() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    // First gap recovered: 3 parked, 1..=2 redelivered, 3 drained.
    let out = driver.step_input(test_helpers::heartbeat(3, None));
    assert_single_resend_request(&out, 1, 2);
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert!(
        driver
            .step_input(test_helpers::heartbeat(2, None))
            .is_empty()
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 4);
    // Broken-body message at 8 -> drop-and-request 4..=8.
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(8),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);
    assert_single_resend_request(&out, 4, 8);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 4);
}

/// Initiator sent NextExpectedMsgSeqNum(789); the peer's too-high Logon
/// response records an implicit-resend suppression range. That range must
/// be finite: once the implicit recovery completes, later gaps must get
/// their own ResendRequest.
#[test]
fn gap_after_tag_789_implicit_resend_is_requested() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    let logon_out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(logon_out.len(), 1);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);

    // Peer's Logon response is too high (seq 5, expecting 1) and carries
    // 789=2 == our NextNumOut, so no outbound resend is implied. The
    // explicit ResendRequest for our inbound gap is suppressed - the
    // resend is implied by our own tag 789.
    let msg = test_helpers::logon_with_options(
        5,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        None,
        Some(2),
    );
    let out = driver.step_input(msg);
    assert!(
        out.is_empty(),
        "explicit ResendRequest is implied by tag 789"
    );
    // Implicit recovery completes: 1..=4 redelivered, parked Logon drained.
    for seq in 1..=4 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
    // A later gap must be requested despite the recorded 789 range.
    let out = driver.step_input(test_helpers::heartbeat(9, None));
    assert_single_resend_request(&out, 6, 8);
}

/// Scenario 10a: a `SequenceReset-GapFill` whose own MsgSeqNum is ABOVE
/// NextNumIn signals a gap before it - the session issues a ResendRequest
/// to fill the gap and does NOT advance NextNumIn.
#[test]
fn on_sequence_reset_gap_fill_too_high_triggers_resend() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(2))
        .unwrap();
    // GapFill MsgSeqNum=5 > NextNumIn=2 -> gap before this message.
    let out = driver.step_input(test_helpers::sequence_reset(5, 10, true));
    assert_single_resend_request(&out, 2, 4);
    // The too-high GapFill is parked, not processed - NextNumIn unchanged.
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

// --- out-of-order queue draining ---

#[test]
fn queued_app_message_drains_when_gap_closes() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::new_order_single(3));
    assert_single_resend_request(&out, 1, 2);
    assert!(driver.handler().app_in().is_empty());

    // Partial recovery (seq 1) leaves seq 3 parked.
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert!(driver.handler().app_in().is_empty());

    // Seq 2 closes the gap and delivers seq 3 to the application.
    assert!(
        driver
            .step_input(test_helpers::heartbeat(2, None))
            .is_empty()
    );
    assert_eq!(driver.handler().app_in().len(), 1);
    assert_eq!(driver.handler().app_in()[0].msg_seq_num(), 3);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 4);
}

#[test]
fn queued_logon_consumes_its_seq_num_without_second_callback() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.step_input(test_helpers::logon(
        5,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_resend_request(&out[1], 1, 4);
    assert_eq!(driver.handler().admin_in().len(), 1);

    // Gap-fill 1 -> 5 triggers drain of parked Logon(5): advances NextNumIn to 6
    // without re-invoking on_admin_msg_in for the Logon.
    assert!(
        driver
            .step_input(test_helpers::sequence_reset(1, 5, true))
            .is_empty()
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
    assert_eq!(driver.handler().admin_in().len(), 2); // Logon + SequenceReset only
}

#[test]
fn queued_out_of_order_app_messages_drain_in_sequence_order() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    // Feed seq 5, 4, 3 - all too high (target expects 1), all parked.
    for seq in [5, 4, 3] {
        let _ = driver.step_input(test_helpers::new_order_single(seq));
    }
    assert!(driver.handler().app_in().is_empty());

    // Gap-fill 1 -> 3 drains 3, 4, 5 in strict order.
    assert!(
        driver
            .step_input(test_helpers::sequence_reset(1, 3, true))
            .is_empty()
    );
    let delivered: Vec<SeqNum> = driver
        .handler()
        .app_in()
        .iter()
        .map(|msg| msg.msg_seq_num())
        .collect();
    assert_eq!(delivered, vec![3, 4, 5]);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
}

#[tokio::test(start_paused = true)]
async fn recovery_budget_follows_progress_and_restarts_for_a_new_gap() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let start = driver.now();
    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_single_resend_request(&out, 1, 4);
    assert_eq!(
        driver.deadline(TimeoutEvent::InboundRecovery),
        Some(start + Duration::from_secs(30))
    );

    time::advance(Duration::from_secs(20)).await;
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert_eq!(
        driver.deadline(TimeoutEvent::InboundRecovery),
        Some(start + Duration::from_secs(50))
    );

    time::advance(Duration::from_secs(20)).await;
    assert!(
        driver
            .step_timeout(TimeoutEvent::InboundRecovery)
            .is_empty()
    );
    assert!(
        driver.session_end().is_none(),
        "progress permits recovery longer than 30s"
    );
    assert!(
        driver
            .step_input(test_helpers::sequence_reset(2, 4, true))
            .is_empty()
    );
    assert_eq!(
        driver.deadline(TimeoutEvent::InboundRecovery),
        Some(start + Duration::from_secs(70))
    );

    time::advance(Duration::from_secs(20)).await;
    assert!(
        driver
            .step_input(test_helpers::heartbeat(4, None))
            .is_empty()
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
    assert!(driver.deadline(TimeoutEvent::InboundRecovery).is_none());
    time::advance(Duration::from_secs(60)).await;
    assert!(
        driver
            .step_timeout(TimeoutEvent::InboundRecovery)
            .is_empty()
    );
    assert!(driver.session_end().is_none());

    let out = driver.step_input(test_helpers::heartbeat(7, None));
    assert_single_resend_request(&out, 6, 6);
    assert_eq!(
        driver.deadline(TimeoutEvent::InboundRecovery),
        Some(start + Duration::from_secs(150))
    );
}

#[tokio::test(start_paused = true)]
async fn widening_a_recovery_range_does_not_renew_its_budget() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        inbound_recovery_timeout: Duration::from_secs(5),
        ..Default::default()
    });
    let out = driver.step_input(test_helpers::heartbeat(3, None));
    assert_single_resend_request(&out, 1, 2);
    let deadline = driver.deadline(TimeoutEvent::InboundRecovery).unwrap();

    time::advance(Duration::from_secs(4)).await;
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(9),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);
    assert_single_resend_request(&out, 1, 9);
    assert_eq!(
        driver.deadline(TimeoutEvent::InboundRecovery),
        Some(deadline)
    );
    assert!(
        driver
            .step_timeout(TimeoutEvent::InboundRecovery)
            .is_empty()
    );
    assert!(driver.session_end().is_none());

    time::advance(Duration::from_secs(1)).await;
    let out = driver.step_timeout(TimeoutEvent::InboundRecovery);
    assert_eq!(out.len(), 1, "timeout sends only one farewell");
    assert_matches!(as_admin(&out[0]), AdminBase::Logout(_));
    assert!(
        driver
            .step_timeout(TimeoutEvent::InboundRecovery)
            .is_empty(),
        "repeated timeout sends no second farewell"
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::InboundRecovery))
    );
    assert_matches!(
        end.termination,
        Termination::Timeout(TimeoutKind::InboundRecovery)
    );
}

#[tokio::test(start_paused = true)]
async fn implicit_recovery_via_789_has_a_deadline_without_a_resend_request() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    let _ = driver.open_initiator(SessionStart::Resume);
    let start = driver.now();

    let out = driver.step_input(test_helpers::logon(
        5,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert!(out.is_empty());
    assert_eq!(
        driver.deadline(TimeoutEvent::InboundRecovery),
        Some(start + Duration::from_secs(30))
    );
    time::advance(Duration::from_secs(30)).await;
    let out = driver.step_timeout(TimeoutEvent::InboundRecovery);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.session_end().is_some());
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn peer_reset_clears_recovery_deadline(#[values(false, true)] logon_reset: bool) {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });
    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_single_resend_request(&out, 1, 4);
    assert!(driver.deadline(TimeoutEvent::InboundRecovery).is_some());

    time::advance(Duration::from_secs(20)).await;
    let msg = if logon_reset {
        test_helpers::logon_with_options(
            1,
            fix_str!("TARGET"),
            fix_str!("SENDER"),
            30,
            Some(true),
            None,
        )
    } else {
        test_helpers::sequence_reset(1, 6, false)
    };
    let _ = driver.step_input(msg);
    assert!(driver.deadline(TimeoutEvent::InboundRecovery).is_none());

    time::advance(Duration::from_secs(30)).await;
    assert!(
        driver
            .step_timeout(TimeoutEvent::InboundRecovery)
            .is_empty()
    );
    assert!(driver.session_end().is_none());
}

#[tokio::test(start_paused = true)]
async fn recovering_one_gap_requests_and_times_the_next_parked_gap() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::heartbeat(3, None));
    assert_single_resend_request(&out, 1, 2);
    assert!(
        driver
            .step_input(test_helpers::heartbeat(5, None))
            .is_empty()
    );

    time::advance(Duration::from_secs(20)).await;
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    // Closing 1..=2 drains parked 3 and immediately requests the next gap (4..=4).
    let out = driver.step_input(test_helpers::heartbeat(2, None));
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 4);
    assert_single_resend_request(&out, 4, 4);
    assert!(driver.deadline(TimeoutEvent::InboundRecovery).is_some());

    time::advance(Duration::from_secs(30)).await;
    let out = driver.step_timeout(TimeoutEvent::InboundRecovery);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.session_end().is_some());
}

#[tokio::test(start_paused = true)]
async fn shorter_redundant_request_keeps_the_unreceived_tail_under_timeout() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        send_redundant_resend_requests: true,
        ..Default::default()
    });
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(5),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);
    assert_single_resend_request(&out, 1, 5);
    let out = driver.step_input(test_helpers::heartbeat(3, None));
    assert_single_resend_request(&out, 1, 2);
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert!(
        driver
            .step_input(test_helpers::heartbeat(2, None))
            .is_empty()
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 4);
    assert!(
        driver.deadline(TimeoutEvent::InboundRecovery).is_some(),
        "4..5 still outstanding"
    );
    time::advance(Duration::from_secs(30)).await;
    let out = driver.step_timeout(TimeoutEvent::InboundRecovery);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.session_end().is_some());
}

#[test]
fn disconnect_after_queued_input_does_not_request_the_next_gap() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::new_order_single(3));
    assert_single_resend_request(&out, 1, 2);
    assert!(
        driver
            .step_input(test_helpers::heartbeat(5, None))
            .is_empty()
    );

    driver
        .handler_mut()
        .push_app_action(InputAction::Disconnect);
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    // Closing 1..=2 drains parked app message 3, whose handler returns Disconnect.
    let out = driver.step_input(test_helpers::heartbeat(2, None));
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    assert!(out.is_empty(), "Disconnect must not produce a response");
    assert!(driver.deadline(TimeoutEvent::InboundRecovery).is_none());
}

#[test]
fn interleaved_deferred_and_already_processed_entries_drain_in_exact_order() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });
    assert_eq!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .len(),
        1
    );

    // seq 2: Deferred app message -> requests missing seq 1.
    let out = driver.step_input(test_helpers::new_order_single(2));
    assert_single_resend_request(&out, 1, 1);

    // seq 3: Accepted out-of-order ResendRequest(1..=1) -> replays 1, parks AlreadyProcessed.
    let out = driver.step_input(test_helpers::resend_request(3, 1, 1));
    assert_replayed_seq_nums(&out, [1]);

    // seq 4: Invalid-range out-of-order ResendRequest(0..=0) -> Rejects once, parks AlreadyProcessed.
    let out = driver.step_input(test_helpers::resend_request(4, 0, 0));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);

    // seq 5: Retransmitted peer reset Logon(141=Y, 43=Y) -> ignored body, parks AlreadyProcessed.
    let mut dup_reset = test_helpers::logon_with_options(
        5,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        Some(true),
        None,
    );
    dup_reset.set_poss_dup_flag(Some(true));
    dup_reset.set_orig_sending_time(Some(dup_reset.sending_time()));
    assert!(driver.step_input(dup_reset).is_empty());

    // seq 6: Deferred app message.
    assert!(
        driver
            .step_input(test_helpers::new_order_single(6))
            .is_empty()
    );
    assert!(driver.handler().app_in().is_empty());
    assert_eq!(
        driver.handler().admin_in(),
        &[(3, MsgTypeBase::ResendRequest.into())]
    );

    // Closing missing seq 1 drains 2 (Deferred), 3..=5 (AlreadyProcessed), and 6 (Deferred)
    // without re-running ResendRequest replay, Reject, or reset Logon side effects.
    let out = driver.step_input(test_helpers::heartbeat(1, None));
    assert!(out.is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 7);
    let app_seqs: Vec<SeqNum> = driver
        .handler()
        .app_in()
        .iter()
        .map(|msg| msg.msg_seq_num())
        .collect();
    assert_eq!(app_seqs, vec![2, 6]);
    assert_eq!(
        driver.handler().admin_in(),
        &[
            (3, MsgTypeBase::ResendRequest.into()),
            (1, MsgTypeBase::Heartbeat.into()),
        ]
    );
    assert_eq!(driver.handler().input_errors().len(), 1);
}
