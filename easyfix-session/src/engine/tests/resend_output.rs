use std::assert_matches;

use easyfix_core::{
    basic_types::{TimePrecision, Utc},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::{Body, Message};
use rstest::rstest;

use super::support::{EngineDriver, assert_gap_fill};
use crate::{
    application::SessionEndReason,
    engine::validate_gap_fill_fits,
    messages_storage::{InMemoryStorage, MessagesStorage},
    settings::SessionSettings,
    test_helpers::{self, nz_len, nz_seq, serialize_message, timestamp_offset_secs},
};

/// Session Layer Section 4.8.5: Logon, Logout, ResendRequest, Heartbeat,
/// TestRequest, and SequenceReset are gap-filled on resend, while Reject(35=3)
/// and application messages are retransmitted.
#[rstest]
#[case::heartbeat("Heartbeat", test_helpers::heartbeat(1, None), true)]
#[case::test_request("TestRequest", test_helpers::test_request(1, fix_str!("REQ")), true)]
#[case::resend_request("ResendRequest", test_helpers::resend_request(1, 1, 5), true)]
#[case::sequence_reset("SequenceReset", test_helpers::sequence_reset(1, 5, true), true)]
#[case::logon("Logon", test_helpers::logon(1, fix_str!("TARGET"), fix_str!("SENDER")), true)]
#[case::logout("Logout", test_helpers::logout(1), true)]
#[case::reject("Reject", test_helpers::reject(1, 1), false)]
#[case::new_order_single("NewOrderSingle", test_helpers::new_order_single(1), false)]
fn resend_as_gap_fill_covers_every_admin_message_but_reject(
    #[case] name: &'static str,
    #[case] msg: Box<Message>,
    #[case] gap_fill: bool,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let expected_type = SessionMessage::msg_type(&*msg);
    let raw = serialize_message(&msg);
    driver
        .storage_mut()
        .store(nz_seq(1), |buf| {
            buf[..raw.len()].copy_from_slice(&raw);
            Ok(raw.len())
        })
        .unwrap();
    driver.set_next_sender(2);

    let out = driver.step_input(test_helpers::resend_request(1, 1, 1));
    assert_eq!(out.len(), 1, "{name}");
    if gap_fill {
        assert_gap_fill(&out[0], 1, 2);
    } else {
        assert_eq!(SessionMessage::msg_type(&out[0]), expected_type, "{name}");
        assert_eq!(out[0].msg_seq_num(), 1, "{name}");
        assert_eq!(out[0].poss_dup_flag(), Some(true), "{name}");
    }
}

#[test]
fn corrupt_history_is_fatal_without_gap_fill() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .store(nz_seq(1), |buf| {
            let corrupt = b"corrupt record";
            buf[..corrupt.len()].copy_from_slice(corrupt);
            Ok(corrupt.len())
        })
        .unwrap();
    driver.set_next_sender(2);

    assert!(
        driver
            .step_input(test_helpers::resend_request(1, 1, 1))
            .is_empty()
    );
    driver.assert_closing(SessionEndReason::StorageError);
}

#[test]
fn replay_serialization_failure_is_fatal_without_gap_fill() {
    let mut source = EngineDriver::logged_on(SessionSettings::default());
    assert_eq!(source.send_app_order().len(), 1);
    let storage: InMemoryStorage = source.into_storage();

    // Replay into a driver with max_message_size too small for the stored order.
    let mut driver = EngineDriver::logged_on_with_storage(
        SessionSettings {
            max_message_size: const { nz_len(140) },
            ..Default::default()
        },
        storage,
    );
    assert!(
        driver
            .step_input(test_helpers::resend_request(1, 1, 1))
            .is_empty()
    );
    driver.assert_closing(SessionEndReason::StorageError);
}

#[test]
fn consecutive_admin_messages_collapse_into_single_gap_fill() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        persist_messages: false,
        ..Default::default()
    });
    driver.set_next_sender(5);

    let out = driver.step_input(test_helpers::resend_request(1, 3, 4));
    assert_eq!(out.len(), 1);
    assert_gap_fill(&out[0], 3, 5);
}

/// Retransmission sets `PossDupFlag(43)=Y`, moves original `SendingTime(52)` to
/// `OrigSendingTime(122)`, and restamps `SendingTime` (Section 4.8.4).
#[test]
fn resend_sets_poss_dup_and_orig_sending_time() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let original_sending_time = timestamp_offset_secs(-60);
    let mut original = test_helpers::new_order_single_with_empty_header();
    original.set_sending_time(original_sending_time);
    assert_eq!(driver.step_send(original).len(), 1);

    let out = driver.step_input(test_helpers::resend_request(1, 1, 1));
    assert_eq!(out.len(), 1);
    let resent = &out[0];

    assert_eq!(resent.poss_dup_flag(), Some(true));
    assert_eq!(resent.orig_sending_time(), Some(original_sending_time));

    let restamped = resent.sending_time().timestamp();
    assert!(restamped > original_sending_time.timestamp());
    assert!((Utc::now() - restamped).num_seconds() < 5);
}

#[rstest]
fn resend_preserves_poss_resend(
    #[values(None, Some(false), Some(true))] poss_resend: Option<bool>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let mut original = test_helpers::new_order_single_with_empty_header();
    original.header.poss_resend = poss_resend;
    let sent = driver.step_send(original);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].msg_seq_num(), 1);

    let out = driver.step_input(test_helpers::resend_request(1, 1, 1));
    assert_eq!(out.len(), 1);
    let resent = &out[0];

    assert_matches!(&*resent.body, Body::NewOrderSingle(_));
    assert_eq!(resent.msg_seq_num(), 1);
    assert_eq!(resent.header.poss_resend, poss_resend);
    assert_eq!(resent.poss_dup_flag(), Some(true));
}

// Sequence: gap(3), resend(4), gap(5..=6), resend(7).
#[test]
fn multiple_non_consecutive_gaps() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    for is_app in [false, false, false, true, false, false, true] {
        let msg = if is_app {
            test_helpers::new_order_single_with_empty_header()
        } else {
            test_helpers::heartbeat_with_empty_header()
        };
        assert_eq!(driver.step_send(msg).len(), 1);
    }

    let out = driver.step_input(test_helpers::resend_request(1, 3, 7));
    assert_eq!(out.len(), 4);
    assert_gap_fill(&out[0], 3, 4);
    assert_eq!(out[1].msg_seq_num(), 4);
    assert_eq!(out[1].poss_dup_flag(), Some(true));
    assert_matches!(&*out[1].body, Body::NewOrderSingle(_));
    assert_gap_fill(&out[2], 5, 7);
    assert_eq!(out[3].msg_seq_num(), 7);
    assert_eq!(out[3].poss_dup_flag(), Some(true));
    assert_matches!(&*out[3].body, Body::NewOrderSingle(_));
}

#[test]
fn gap_fill_probe_checks_budget_and_tracks_time_precision() {
    let session_id = test_helpers::default_session_id();
    assert_matches!(
        validate_gap_fill_fits::<Message>(&session_id, 4096, TimePrecision::Nanos),
        Ok(())
    );
    let required = validate_gap_fill_fits::<Message>(&session_id, 64, TimePrecision::Nanos)
        .expect_err("64 bytes cannot hold a gap fill");
    assert!(required > 64, "reported requirement {required} <= 64");

    let required_at = |precision| {
        validate_gap_fill_fits::<Message>(&session_id, 1, precision)
            .expect_err("1 byte cannot hold a gap fill")
    };
    let secs = required_at(TimePrecision::Secs);
    let millis = required_at(TimePrecision::Millis);
    let nanos = required_at(TimePrecision::Nanos);
    assert_eq!(millis, secs + 4, "millis = secs + '.' + 3 digits");
    assert_eq!(nanos, secs + 10, "nanos = secs + '.' + 9 digits");
}
