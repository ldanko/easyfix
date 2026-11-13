use easyfix_core::{
    base_messages::{AdminBase, SequenceResetBase, SessionRejectReasonBase, SessionStatusBase},
    basic_types::SeqNum,
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{
    EngineDriver, assert_logout_status, assert_reject, assert_single_resend_request,
};
use crate::{
    application::{SessionEndReason, ValidationError},
    settings::SessionSettings,
    test_helpers,
};

fn gap_fill_below_target(seq: SeqNum, new_seq: SeqNum, poss_dup: bool) -> Box<Message> {
    let mut header = test_helpers::inbound_header(seq);
    header.poss_dup_flag = poss_dup.then_some(true);
    Box::new(Message::from_admin(
        header,
        AdminBase::SequenceReset(SequenceResetBase {
            gap_fill_flag: Some(true),
            new_seq_no: new_seq,
        }),
    ))
}

/// Scenarios 10(b), 11(a), 11(b): valid `SequenceReset-GapFill` and
/// `SequenceReset-Reset` (including equal target and out-of-sequence `MsgSeqNum`
/// for `Reset`) update `NextNumIn` without emitting a reply.
#[rstest]
#[case::gap_fill_advances(1, 1, 5, true, 5)]
#[case::reset_advances(1, 1, 10, false, 10)]
#[case::reset_equal_target_accepted(5, 99, 5, false, 5)]
#[case::reset_ignores_out_of_seq(5, 99, 10, false, 10)]
fn on_sequence_reset_valid_updates_target(
    #[case] initial_target: SeqNum,
    #[case] seq: SeqNum,
    #[case] new_seq: SeqNum,
    #[case] gap_fill: bool,
    #[case] expected_target: SeqNum,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(initial_target);

    assert!(
        driver
            .step_input(test_helpers::sequence_reset(seq, new_seq, gap_fill))
            .is_empty()
    );
    assert_eq!(driver.next_target(), expected_target);
}

/// Scenarios 10(e) and 11(c): `SequenceReset-Reset` with `NewSeqNo < NextNumIn`
/// and `SequenceReset-GapFill` with `NewSeqNo <= NextNumIn` both reject with
/// `ValueIsIncorrect` on tag `36` without changing `NextNumIn`.
#[rstest]
#[case::reset_too_low(10, 10, 5, false)]
#[case::gap_fill_equal_target(5, 5, 5, true)]
fn on_sequence_reset_invalid_new_seq_no_rejects_without_moving_target(
    #[case] target: SeqNum,
    #[case] seq: SeqNum,
    #[case] new_seq: SeqNum,
    #[case] gap_fill: bool,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(target);

    let out = driver.step_input(test_helpers::sequence_reset(seq, new_seq, gap_fill));

    driver.assert_validation_error(seq, ValidationError::InvalidNewSeqNo { expected: target });
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(out.len(), 1);
    assert_reject(
        &out[0],
        seq,
        Some(36),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert_eq!(driver.next_target(), target);
}

#[test]
fn queued_invalid_gap_fill_rejects_before_callback_after_recovery() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let out = driver.step_input(test_helpers::sequence_reset(7, 7, true));
    assert_single_resend_request(&out, 5, 6);
    assert!(driver.handler().input_errors().is_empty());
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(driver.next_target(), 5);

    assert!(
        driver
            .step_input(test_helpers::heartbeat(5, None))
            .is_empty()
    );
    assert!(driver.handler().input_errors().is_empty());

    // Closing the gap drains parked invalid GapFill(7) and rejects it before on_admin_msg_in.
    let out = driver.step_input(test_helpers::heartbeat(6, None));
    driver.assert_validation_error(7, ValidationError::InvalidNewSeqNo { expected: 7 });
    assert!(driver.handler().admin_in().iter().all(|(seq, _)| *seq != 7));
    assert_eq!(out.len(), 1);
    assert_reject(
        &out[0],
        7,
        Some(36),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert_eq!(driver.next_target(), 7);
}

/// Jumping past a parked out-of-order message (via either `Reset` or `GapFill`)
/// drops it so later gaps are not clamped by the discarded entry.
#[rstest]
fn on_sequence_reset_discards_queued_below_new_seq_no(#[values(false, true)] gap_fill: bool) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let out = driver.step_input(test_helpers::new_order_single(20));
    assert_single_resend_request(&out, 5, 19);
    assert!(driver.handler().app_in().is_empty());

    assert!(
        driver
            .step_input(test_helpers::sequence_reset(5, 30, gap_fill))
            .is_empty()
    );
    assert_eq!(driver.next_target(), 30);
    assert!(driver.handler().app_in().is_empty());

    let out = driver.step_input(test_helpers::heartbeat(35, None));
    assert_single_resend_request(&out, 30, 34);
}

/// The cut is exclusive: a message parked exactly at `NewSeqNo` stays queued
/// and is drained immediately.
#[test]
fn on_sequence_reset_keeps_queued_message_at_new_seq_no() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let out = driver.step_input(test_helpers::new_order_single(20));
    assert_single_resend_request(&out, 5, 19);
    assert!(driver.handler().app_in().is_empty());

    assert!(
        driver
            .step_input(test_helpers::sequence_reset(5, 20, false))
            .is_empty()
    );
    assert_eq!(driver.handler().app_in().len(), 1);
    assert_eq!(driver.handler().app_in()[0].msg_seq_num(), 20);
    assert_eq!(driver.next_target(), 21);
}

/// Scenario 10(c) vs 10(d): a too-low `GapFill` with `PossDupFlag=Y` is
/// ignored; without `PossDupFlag` it triggers `Logout(ReceivedMsgSeqNumTooLow)`.
#[rstest]
#[case::poss_dup_ignored(true)]
#[case::no_poss_dup_logs_out(false)]
fn on_sequence_reset_gap_fill_too_low(#[case] poss_dup: bool) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(10);

    let out = driver.step_input(gap_fill_below_target(5, 12, poss_dup));

    assert_eq!(driver.next_target(), 10);
    assert!(driver.handler().admin_in().is_empty());
    if poss_dup {
        assert!(out.is_empty());
        assert!(driver.session_end().is_none());
    } else {
        driver.assert_closing(SessionEndReason::MsgSeqNumTooLow);
        assert_eq!(out.len(), 1);
        let lo = assert_logout_status(&out[0], SessionStatusBase::ReceivedMsgSeqNumTooLow);
        assert_eq!(
            lo.text.as_deref(),
            Some(fix_str!("MsgSeqNum too low, expected 10, got 5"))
        );
    }
}
