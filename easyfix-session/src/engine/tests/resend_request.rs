use std::{assert_matches, num::NonZeroUsize, ops::RangeInclusive, time::Duration};

use easyfix_core::{
    base_messages::{MsgTypeBase, SessionRejectReasonBase},
    basic_types::SeqNum,
    fix_str,
    message::HeaderAccess,
};
use easyfix_test_messages::{Body, Message};
use rstest::rstest;
use tokio::time;

use super::support::{
    EngineDriver, TimeoutEvent, assert_logout_text, assert_msg_type, assert_reject,
    assert_resend_request, assert_single_resend_request, inbound_logon, inbound_logon_with,
};
use crate::{
    application::{InputAction, SessionEndReason, Termination, TimeoutKind, ValidationError},
    initiator::SessionStart,
    settings::SessionSettings,
    test_helpers,
};

#[track_caller]
fn driver_with_sent_orders(count: SeqNum) -> EngineDriver {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    for _ in 0..count {
        assert_eq!(driver.send_app_order().len(), 1);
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

#[rstest]
#[case::subrange(1, 5, 1..=5)]
#[case::open_ended_zero(1, 0, 1..=9)]
#[case::single_message(5, 5, 5..=5)]
fn on_resend_request_replays_requested_range(
    #[case] begin: SeqNum,
    #[case] end: SeqNum,
    #[case] expected: RangeInclusive<SeqNum>,
) {
    let mut driver = driver_with_sent_orders(9);
    assert_eq!(driver.next_sender(), 10);

    let out = driver.step_input(test_helpers::resend_request(1, begin, end));
    assert_eq!(driver.next_target(), 2);
    assert_replayed_seq_nums(&out, expected);
}

#[test]
fn on_resend_request_too_high_seq() {
    let mut driver = driver_with_sent_orders(9);

    // Peer's retransmission (1..=3) completes before our ResendRequest (1..=4)
    // goes out (FIX Session Layer Section 4.8.8).
    let out = driver.step_input(test_helpers::resend_request(5, 1, 3));
    assert_eq!(out.len(), 4);
    assert_replayed_seq_nums(&out[..3], 1..=3);
    assert_resend_request(&out[3], 1, 4);
    assert_eq!(driver.next_target(), 1);

    // Filling 1..=4 drains parked ResendRequest at seq 5 without re-replaying.
    for seq in 1..=4 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert_eq!(driver.next_target(), 6);
}

#[test]
fn on_resend_request_consecutive_requests() {
    let mut driver = driver_with_sent_orders(19);

    let out1 = driver.step_input(test_helpers::resend_request(1, 1, 5));
    assert_replayed_seq_nums(&out1, 1..=5);

    let out2 = driver.step_input(test_helpers::resend_request(2, 10, 15));
    assert_replayed_seq_nums(&out2, 10..=15);
}

/// A `ResendRequest` whose own `MsgSeqNum` is too low (no PossDup) is a fatal
/// desync - Logout + disconnect.
#[test]
fn on_resend_request_too_low_logs_out_and_disconnects() {
    let mut driver = driver_with_sent_orders(9);
    driver.set_next_target(5);

    let out = driver.step_input(test_helpers::resend_request(1, 1, 3));
    driver.assert_closing(SessionEndReason::MsgSeqNumTooLow);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

/// Zero `BeginSeqNo(7)` or inverted range draws `Reject(373=5, tag 7)` before
/// `on_admin_msg_in` (Scenario 14(e), Section 4.8.2), advancing `NextNumIn` in
/// sequence or parking `AlreadyProcessed` above a gap.
#[rstest]
#[case::zero_begin(1, 0, 0)]
#[case::inverted_range(1, 10, 5)]
#[case::zero_begin_above_gap(3, 0, 0)]
#[case::inverted_range_above_gap(3, 10, 5)]
fn on_resend_request_with_a_range_naming_no_message_rejects_before_callback(
    #[case] seq: SeqNum,
    #[case] begin: SeqNum,
    #[case] end: SeqNum,
) {
    let mut driver = driver_with_sent_orders(19);

    let out = driver.step_input(test_helpers::resend_request(seq, begin, end));
    driver.assert_validation_error(seq, ValidationError::InvalidResendRange);
    assert!(driver.handler().admin_in().is_empty());

    let expected_len = if seq == 1 { 1 } else { 2 };
    assert_eq!(out.len(), expected_len);
    assert_reject(
        &out[0],
        seq,
        Some(7),
        SessionRejectReasonBase::ValueIsIncorrect,
    );

    if seq == 1 {
        assert_eq!(driver.next_target(), 2);
    } else {
        assert_eq!(driver.next_target(), 1);
        assert_resend_request(&out[1], 1, 2);
        let admin_before = driver.handler().admin_in().len();
        let errors_before = driver.handler().input_errors().len();
        for missing in 1..seq {
            assert!(
                driver
                    .step_input(test_helpers::heartbeat(missing, None))
                    .is_empty(),
                "no extra Reject or retransmission after draining seq {seq}"
            );
        }
        assert_eq!(driver.next_target(), seq + 1);
        assert_eq!(
            driver.handler().admin_in().len(),
            admin_before + usize::try_from(seq - 1).unwrap(),
        );
        assert_eq!(driver.handler().input_errors().len(), errors_before);
    }
}

/// `EndSeqNo(16)=0` (infinity) from a seq num above `NextNumOut` is accepted
/// without a `Reject`, emitting nothing.
#[test]
fn on_resend_request_begin_above_next_sender_with_end_zero_accepted() {
    let mut driver = driver_with_sent_orders(2);
    assert_eq!(driver.next_sender(), 3);

    let out = driver.step_input(test_helpers::resend_request(1, 5, 0));
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 2);
}

/// A second sequence gap after recovery triggers a fresh `ResendRequest`
/// (Section 4.8.1, Scenario 2(b)).
#[test]
fn second_gap_after_recovery_sends_fresh_resend_request() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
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
    assert_eq!(driver.next_target(), 4);

    let out = driver.step_input(test_helpers::heartbeat(6, None));
    assert_single_resend_request(&out, 4, 5);
}

/// While a gap is outstanding, a second too-high message covered by the
/// outstanding range is suppressed unless `send_redundant_resend_requests` is on.
#[rstest]
fn covered_gap_request_respects_send_redundant_resend_requests(
    #[values(false, true)] redundant: bool,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        send_redundant_resend_requests: redundant,
        ..Default::default()
    });
    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_single_resend_request(&out, 1, 4);

    let out = driver.step_input(test_helpers::heartbeat(7, None));
    if redundant {
        assert_single_resend_request(&out, 1, 4);
    } else {
        assert!(out.is_empty(), "covered request must stay suppressed");
    }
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
    assert_eq!(driver.next_target(), 1);

    let out = driver.step_input(test_helpers::heartbeat(102, None));
    if !limited {
        assert!(out.is_empty());
        assert!(driver.session_end().is_none());
        assert_eq!(driver.next_target(), 1);
        assert!(
            driver
                .step_input(test_helpers::heartbeat(1, None))
                .is_empty()
        );
        assert_eq!(driver.next_target(), 103);
        return;
    }

    assert_eq!(driver.next_target(), 1);
    driver.assert_closing(SessionEndReason::InboundQueueLimitExceeded);
    assert_eq!(out.len(), 1);
    assert_logout_text(
        &out[0],
        fix_str!("Inbound queue limit 100 exceeded, expecting MsgSeqNum 1"),
    );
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
    assert!(driver.step_input(replacement).is_empty());
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 1);

    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert_eq!(driver.next_target(), 3);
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
    assert_eq!(driver.next_target(), 3);

    let out = driver.step_input(test_helpers::heartbeat(4, None));
    assert!(driver.session_end().is_none());
    assert_single_resend_request(&out, 3, 3);
    assert_eq!(driver.next_target(), 3);
}

/// Drop-and-request for an unparseable too-high message extends through its
/// seq num even when a parseable message is already parked.
#[test]
fn broken_too_high_requests_through_even_with_queued_messages() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let out = driver.step_input(test_helpers::heartbeat(7, None));
    assert_single_resend_request(&out, 5, 6);

    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(9),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);
    assert_single_resend_request(&out, 5, 9);
}

/// Drop-and-request across two gaps: a broken-body too-high message after an
/// earlier recovered gap still triggers its `ResendRequest`.
#[test]
fn broken_too_high_after_recovered_gap_requests_resend() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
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
    assert_eq!(driver.next_target(), 4);

    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(8),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);
    assert_single_resend_request(&out, 4, 8);
    assert_eq!(driver.next_target(), 4);
}

/// Tag `789` implicit-resend suppression range is finite: once recovery
/// completes, later gaps draw their own `ResendRequest`.
#[test]
fn gap_after_tag_789_implicit_resend_is_requested() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    assert_eq!(driver.open_initiator(SessionStart::Resume).len(), 1);
    assert_eq!(driver.next_sender(), 2);

    assert!(
        driver
            .step_input(inbound_logon_with(5, 30, None, Some(2)))
            .is_empty()
    );
    for seq in 1..=4 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert_eq!(driver.next_target(), 6);

    let out = driver.step_input(test_helpers::heartbeat(9, None));
    assert_single_resend_request(&out, 6, 8);
}

/// Scenario 10(a): a too-high `SequenceReset-GapFill` requests the preceding
/// gap without advancing `NextNumIn`.
#[test]
fn on_sequence_reset_gap_fill_too_high_triggers_resend() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(2);

    let out = driver.step_input(test_helpers::sequence_reset(5, 10, true));
    assert_single_resend_request(&out, 2, 4);
    assert_eq!(driver.next_target(), 2);
}

// --- out-of-order queue draining ---

#[test]
fn queued_app_message_drains_when_gap_closes() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::new_order_single(3));
    assert_single_resend_request(&out, 1, 2);
    assert!(driver.handler().app_in().is_empty());

    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert!(driver.handler().app_in().is_empty());

    assert!(
        driver
            .step_input(test_helpers::heartbeat(2, None))
            .is_empty()
    );
    assert_eq!(driver.handler().app_in().len(), 1);
    assert_eq!(driver.handler().app_in()[0].msg_seq_num(), 3);
    assert_eq!(driver.next_target(), 4);
}

#[test]
fn queued_logon_consumes_its_seq_num_without_second_callback() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.step_input(inbound_logon(5));
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_resend_request(&out[1], 1, 4);
    assert_eq!(driver.handler().admin_in().len(), 1);

    assert!(
        driver
            .step_input(test_helpers::sequence_reset(1, 5, true))
            .is_empty()
    );
    assert_eq!(driver.next_target(), 6);
    assert_eq!(driver.handler().admin_in().len(), 2); // Logon + SequenceReset only
}

#[test]
fn queued_out_of_order_app_messages_drain_in_sequence_order() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    for seq in [5, 4, 3] {
        let _ = driver.step_input(test_helpers::new_order_single(seq));
    }
    assert!(driver.handler().app_in().is_empty());

    assert!(
        driver
            .step_input(test_helpers::sequence_reset(1, 3, true))
            .is_empty()
    );
    let delivered: Vec<SeqNum> = driver
        .handler()
        .app_in()
        .iter()
        .map(HeaderAccess::msg_seq_num)
        .collect();
    assert_eq!(delivered, vec![3, 4, 5]);
    assert_eq!(driver.next_target(), 6);
}

#[tokio::test(start_paused = true)]
async fn recovery_budget_follows_progress_and_restarts_for_a_new_gap() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: None,
        ..Default::default()
    });
    let start = driver.now();
    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_single_resend_request(&out, 1, 4);
    assert_eq!(
        driver.next_deadline(),
        Some(start + Duration::from_secs(30))
    );

    time::advance(Duration::from_secs(20)).await;
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert_eq!(
        driver.next_deadline(),
        Some(start + Duration::from_secs(50))
    );

    time::advance(Duration::from_secs(20)).await;
    assert!(
        driver
            .step_timeout(TimeoutEvent::InboundRecovery)
            .is_empty()
    );
    assert!(driver.session_end().is_none());
    assert!(
        driver
            .step_input(test_helpers::sequence_reset(2, 4, true))
            .is_empty()
    );
    assert_eq!(
        driver.next_deadline(),
        Some(start + Duration::from_secs(70))
    );

    time::advance(Duration::from_secs(20)).await;
    assert!(
        driver
            .step_input(test_helpers::heartbeat(4, None))
            .is_empty()
    );
    assert_eq!(driver.next_target(), 6);
    assert!(driver.next_deadline().is_none());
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
        driver.next_deadline(),
        Some(start + Duration::from_secs(150))
    );
}

#[tokio::test(start_paused = true)]
async fn widening_a_recovery_range_does_not_renew_its_budget() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: None,
        inbound_recovery_timeout: Duration::from_secs(5),
        ..Default::default()
    });
    let out = driver.step_input(test_helpers::heartbeat(3, None));
    assert_single_resend_request(&out, 1, 2);
    let deadline = driver.next_deadline().unwrap();

    time::advance(Duration::from_secs(4)).await;
    let error = test_helpers::body_reject_error(
        fix_str!("D"),
        test_helpers::inbound_header(9),
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    let out = driver.step_deserialize_error(error);
    assert_single_resend_request(&out, 1, 9);
    assert_eq!(driver.next_deadline(), Some(deadline));
    assert!(
        driver
            .step_timeout(TimeoutEvent::InboundRecovery)
            .is_empty()
    );
    assert!(driver.session_end().is_none());

    time::advance(Duration::from_secs(1)).await;
    let out = driver.step_timeout(TimeoutEvent::InboundRecovery);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(
        driver
            .step_timeout(TimeoutEvent::InboundRecovery)
            .is_empty()
    );
    assert_eq!(driver.next_target(), 1);
    let end = driver.assert_closing(SessionEndReason::Timeout(TimeoutKind::InboundRecovery));
    assert_matches!(
        end.termination,
        Termination::Timeout(TimeoutKind::InboundRecovery)
    );
}

#[tokio::test(start_paused = true)]
async fn implicit_recovery_via_789_has_a_deadline_without_a_resend_request() {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: None,
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    let _ = driver.open_initiator(SessionStart::Resume);
    let start = driver.now();

    assert!(
        driver
            .step_input(inbound_logon_with(5, 0, None, None))
            .is_empty()
    );
    assert_eq!(
        driver.next_deadline(),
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
        heartbeat_interval: None,
        accept_reset_in_session: true,
        ..Default::default()
    });
    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_single_resend_request(&out, 1, 4);
    assert!(driver.next_deadline().is_some());

    time::advance(Duration::from_secs(20)).await;
    let msg = if logon_reset {
        inbound_logon_with(1, 0, Some(true), None)
    } else {
        test_helpers::sequence_reset(1, 6, false)
    };
    let _ = driver.step_input(msg);
    assert!(driver.next_deadline().is_none());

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
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: None,
        ..Default::default()
    });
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
    assert_eq!(driver.next_target(), 4);
    assert_single_resend_request(&out, 4, 4);
    assert!(driver.next_deadline().is_some());

    time::advance(Duration::from_secs(30)).await;
    let out = driver.step_timeout(TimeoutEvent::InboundRecovery);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.session_end().is_some());
}

#[tokio::test(start_paused = true)]
async fn shorter_redundant_request_keeps_the_unreceived_tail_under_timeout() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        heartbeat_interval: None,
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
    assert_eq!(driver.next_target(), 4);
    assert!(driver.next_deadline().is_some(), "4..5 still outstanding");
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
    let out = driver.step_input(test_helpers::heartbeat(2, None));
    driver.assert_closing(SessionEndReason::ApplicationForcedDisconnect);
    assert!(out.is_empty());
    assert!(driver.next_deadline().is_none());
}

#[test]
fn interleaved_deferred_and_already_processed_entries_drain_in_exact_order() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    });
    assert_eq!(driver.send_app_order().len(), 1);

    let out = driver.step_input(test_helpers::new_order_single(2));
    assert_single_resend_request(&out, 1, 1);

    let out = driver.step_input(test_helpers::resend_request(3, 1, 1));
    assert_replayed_seq_nums(&out, [1]);

    let out = driver.step_input(test_helpers::resend_request(4, 0, 0));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);

    let mut dup_reset = inbound_logon_with(5, 30, Some(true), None);
    dup_reset.set_poss_dup_flag(Some(true));
    dup_reset.set_orig_sending_time(Some(dup_reset.sending_time()));
    assert!(driver.step_input(dup_reset).is_empty());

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

    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
    assert_eq!(driver.next_target(), 7);
    let app_seqs: Vec<SeqNum> = driver
        .handler()
        .app_in()
        .iter()
        .map(HeaderAccess::msg_seq_num)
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
