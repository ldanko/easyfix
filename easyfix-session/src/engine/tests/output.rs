use std::{assert_matches, borrow::Cow, io};

use easyfix_core::{
    base_messages::{MsgTypeBase, SessionRejectReasonBase},
    basic_types::{DateTime, FixStr, FixString, SeqNum, TimePrecision, Utc, UtcTimestamp},
    fix_str,
    message::{HeaderAccess, SessionMessage},
    serializer::SerializeError,
    version::Version,
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, assert_msg_type, assert_reject, inbound_logon};
use crate::{
    application::{EndContext, InputAction, IoOperation, SessionEndReason, Termination},
    engine::output::text_field,
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{
        self, FailingStorage, FailureTiming, SerializeErrorSnapshot, StorageOp, nz_len, nz_seq,
    },
};

/// `Text(58)` is optional on `Reject<3>` (FIX Transport Section 5.5); empty
/// strings are omitted so serialization never fails.
#[rstest]
fn send_reject_omits_empty_text(
    #[values(
        None,
        Some(Cow::Owned(FixString::default())),
        Some(Cow::Borrowed(fix_str!("")))
    )]
    text: Option<Cow<'static, FixStr>>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().push_app_action(InputAction::Reject {
        reason: SessionRejectReasonBase::InvalidTagNumber.into(),
        text: text.clone(),
        tag: Some(999),
    });
    let out = driver.step_input(test_helpers::new_order_single(1));
    assert_eq!(out.len(), 1);
    let reject = assert_reject(
        &out[0],
        1,
        Some(999),
        SessionRejectReasonBase::InvalidTagNumber,
    );
    assert_eq!(
        reject.text, None,
        "empty Text(58) must be omitted: {text:?}"
    );

    let bytes = &driver.last_raw_wire()[0];
    assert!(
        !bytes.windows(4).any(|w| w == b"\x0158="),
        "no Text(58) field may reach the wire: {:?}",
        String::from_utf8_lossy(bytes)
    );
}

#[rstest]
fn text_field_preserves_borrowed_and_owned_storage(
    #[values(MsgTypeBase::Reject, MsgTypeBase::Logout)] msg_type: MsgTypeBase,
) {
    let literal = fix_str!("Bad tag");
    let borrowed = text_field(Some(Cow::Borrowed(literal)), msg_type);
    assert_matches!(borrowed, Some(Cow::Borrowed(text)) if text == literal);

    let owned = literal.to_owned();
    let allocation = owned.as_bytes().as_ptr();
    let result = text_field(Some(Cow::Owned(owned)), msg_type);
    assert_matches!(
        result,
        Some(Cow::Owned(text)) if text == literal && text.as_bytes().as_ptr() == allocation
    );
}

#[rstest]
#[case::heartbeat("Heartbeat", test_helpers::heartbeat_with_empty_header())]
#[case::new_order_single("NewOrderSingle", test_helpers::new_order_single_with_empty_header())]
#[tokio::test]
async fn outbound_send_stamps_empty_header_and_persists_message(
    #[case] case: &'static str,
    #[case] msg: Box<Message>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let precision = SessionSettings::default().time_precision;
    assert_eq!(driver.next_sender(), 1, "{case}");

    let before = Utc::now();
    let out = driver.step_send(msg);
    let after = Utc::now();

    assert_eq!(out.len(), 1, "{case}");
    let sent = &out[0];
    assert_eq!(sent.version(), Version::FIXT11, "{case}");
    assert_eq!(sent.sender_comp_id(), fix_str!("SENDER"), "{case}");
    assert_eq!(sent.target_comp_id(), fix_str!("TARGET"), "{case}");
    assert_eq!(sent.msg_seq_num(), 1, "{case}");
    assert_eq!(driver.next_sender(), 2, "{case}");
    assert_ne!(sent.sending_time(), UtcTimestamp::MIN_UTC, "{case}");

    let lower = UtcTimestamp::with_precision(before, precision).timestamp();
    let sending_time = sent.sending_time().timestamp();
    assert!(
        sending_time >= lower && sending_time <= after,
        "{case}: SendingTime {sending_time} should be between {lower} and {after}"
    );
    assert_eq!(sent.sending_time().precision(), precision, "{case}");
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_ok(),
        "{case}: storage should have message at seq 1"
    );
}

#[rstest]
#[case::heartbeat("Heartbeat", test_helpers::heartbeat_with_empty_header())]
#[case::new_order_single("NewOrderSingle", test_helpers::new_order_single_with_empty_header())]
fn outbound_send_preserves_preset_header_fields(
    #[values(
        UtcTimestamp::now(TimePrecision::Nanos),
        UtcTimestamp::with_secs(DateTime::from_timestamp(1_700_000_000, 0).unwrap())
    )]
    preset_time: UtcTimestamp,
    #[case] case: &'static str,
    #[case] mut msg: Box<Message>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    msg.set_sender_comp_id(fix_str!("CUSTOM_SENDER").to_owned());
    msg.set_target_comp_id(fix_str!("CUSTOM_TARGET").to_owned());
    msg.set_sending_time(preset_time);
    msg.set_msg_seq_num(42);

    let out = driver.step_send(msg);
    assert_eq!(out.len(), 1, "{case}");
    assert_eq!(out[0].sender_comp_id(), fix_str!("CUSTOM_SENDER"), "{case}");
    assert_eq!(out[0].target_comp_id(), fix_str!("CUSTOM_TARGET"), "{case}");
    assert_eq!(out[0].sending_time(), preset_time, "{case}");
    assert_eq!(out[0].msg_seq_num(), 42, "{case}");
    assert_eq!(driver.next_sender(), 1, "{case}");
}

#[tokio::test]
async fn finalize_archives_staged_app_message_for_resend() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.stage_app_order();
    driver.step_finalize();

    assert!(driver.last_raw_wire().is_empty());
    assert_eq!(driver.next_sender(), 2);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_ok()
    );
}

/// Failed serialization on either live send or post-disconnect archive reports
/// `on_output_error`, clears engine stamps, leaves storage empty, and releases
/// the sequence number for the next message (Section 4.1).
#[rstest]
#[tokio::test]
async fn outbound_serialize_failure_reports_error_and_releases_seq_num(
    #[values(false, true)] archive_only: bool,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_message_size: const { nz_len(140) },
        ..Default::default()
    });

    if archive_only {
        driver.stage_app_order();
        driver.step_finalize();
        assert!(driver.last_raw_wire().is_empty());
    } else {
        assert!(driver.send_app_order().is_empty());
    }

    let errors = driver.handler_mut().take_output_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].error,
        SerializeErrorSnapshot::MaxMessageSizeExceeded
    );
    assert_eq!(errors[0].msg.msg_seq_num(), 0);
    assert_eq!(errors[0].msg.sending_time(), UtcTimestamp::MIN_UTC);
    assert_eq!(driver.next_sender(), 1);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_err()
    );

    if !archive_only {
        let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg_seq_num(), 1);
    }
}

/// Serialization failure undoes only engine stamps, leaving a producer-set
/// `MsgSeqNum` intact.
#[test]
fn serialize_failure_leaves_a_producer_numbered_message_alone() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_message_size: const { nz_len(140) },
        ..Default::default()
    });
    let counter_before = driver.next_sender();

    let mut msg = test_helpers::new_order_single_with_empty_header();
    msg.set_msg_seq_num(7);
    assert!(driver.step_send(msg).is_empty());

    let errors = driver.handler_mut().take_output_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(driver.next_sender(), counter_before);
    assert_eq!(errors[0].msg.msg_seq_num(), 7);
    assert_eq!(errors[0].msg.sending_time(), UtcTimestamp::MIN_UTC);
}

/// A serialization failure at `MAX - 1` keeps `MAX - 1` available; only once a
/// subsequent message succeeds does the counter reach `MAX` and end the session.
#[test]
fn serialize_failure_at_the_ceiling_keeps_last_usable_number_available() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_message_size: const { nz_len(140) },
        ..Default::default()
    });
    driver.set_next_sender(SeqNum::MAX - 1);

    assert!(driver.send_app_order().is_empty());
    let errors = driver.handler_mut().take_output_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(driver.next_sender(), SeqNum::MAX - 1);
    assert_eq!(errors[0].msg.msg_seq_num(), 0);
    assert_eq!(errors[0].msg.sending_time(), UtcTimestamp::MIN_UTC);
    assert!(driver.session_end().is_none());

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_eq!(driver.next_sender(), SeqNum::MAX);
    driver.assert_closing(SessionEndReason::SeqNumExhausted);
}

#[test]
fn on_user_send_allocates_sequential_seq_nums() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    for expected_seq in 1..=3 {
        let out = driver.send_app_order();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg_seq_num(), expected_seq);
    }
    assert_eq!(driver.next_sender(), 4);
}

#[rstest]
fn sender_counter_failure_after_store_stops_before_output(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
) {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::SetSender, 1, timing);
    let mut driver = EngineDriver::logged_on_with_storage(SessionSettings::default(), storage);

    assert!(
        driver
            .step_send(test_helpers::heartbeat_with_empty_header())
            .is_empty()
    );
    driver.assert_closing(SessionEndReason::StorageError);
    assert_eq!(driver.storage().trace.borrow().serialized, 1);
    assert_eq!(
        driver.storage().trace.borrow().calls.last(),
        Some(&StorageOp::SetSender)
    );

    // Subsequent send must not touch failed storage.
    assert!(
        driver
            .step_send(test_helpers::heartbeat_with_empty_header())
            .is_empty()
    );
}

#[rstest]
fn backend_store_failure_leaves_sender_counter_unchanged(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
    #[values(false, true)] archive_only: bool,
) {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::Store, 1, timing);
    let mut driver = EngineDriver::logged_on_with_storage(SessionSettings::default(), storage);

    if archive_only {
        driver.stage_app(test_helpers::heartbeat_with_empty_header());
        driver.step_finalize();
    } else {
        assert!(
            driver
                .step_send(test_helpers::heartbeat_with_empty_header())
                .is_empty()
        );
    }

    assert_eq!(driver.storage().sender.get(), 1);
    assert!(
        !driver
            .storage()
            .trace
            .borrow()
            .calls
            .contains(&StorageOp::SetSender)
    );
    assert_eq!(
        driver.storage().trace.borrow().calls.last(),
        Some(&StorageOp::Store)
    );
    driver.assert_closing(SessionEndReason::StorageError);
}

#[test]
fn disabled_history_serializes_first_send_to_transient_arena_without_advancing_on_error() {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::Store, 1, FailureTiming::Before);
    let mut driver = EngineDriver::logged_on_with_storage(
        SessionSettings {
            max_message_size: const { nz_len(140) },
            persist_messages: false,
            ..Default::default()
        },
        storage,
    );

    assert!(driver.send_app_order().is_empty());
    let errors = driver.handler_mut().take_output_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].msg.msg_seq_num(), 0);
    assert_eq!(errors[0].msg.sending_time(), UtcTimestamp::MIN_UTC);
    assert_eq!(driver.storage().sender.get(), 1);
    assert!(
        !driver
            .storage()
            .trace
            .borrow()
            .calls
            .contains(&StorageOp::SetSender)
    );

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    assert_eq!(driver.storage().sender.get(), 2);
    assert!(driver.storage().records.is_empty());
    assert!(
        !driver
            .storage()
            .trace
            .borrow()
            .calls
            .contains(&StorageOp::Store)
    );
    assert!(driver.session_end().is_none());
}

#[test]
fn fatal_latch_survives_earlier_disconnect_reason() {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::SetSender, 1, FailureTiming::Before);
    let mut driver = EngineDriver::with_storage(SessionSettings::default(), storage);

    driver.step_transport_error(Termination::IoError {
        operation: IoOperation::Read,
        error: io::ErrorKind::ConnectionReset.into(),
    });
    driver.stage_app(test_helpers::heartbeat_with_empty_header());
    driver.step_finalize();

    let end = driver.assert_end_context(EndContext::Logon);
    assert_matches!(
        &end.termination,
        Termination::IoError { operation: IoOperation::Read, error }
            if error.kind() == io::ErrorKind::ConnectionReset
    );
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
}

#[test]
fn fatal_latch_records_storage_error_alongside_unconfirmed_reset() {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::SetSender, 1, FailureTiming::Before);
    let mut driver = EngineDriver::with_storage(SessionSettings::default(), storage);

    assert!(driver.open_initiator(SessionStart::Reset).is_empty());
    driver.assert_closing_reset(SessionEndReason::StorageError, true);
    assert!(
        driver
            .step_input(test_helpers::heartbeat(1, None))
            .is_empty()
    );
}

#[rstest]
#[tokio::test]
async fn logon_serialize_error_disables_final_archive_and_app_sends(
    #[values(false, true)] reset_unconfirmed: bool,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.handler_mut().set_on_admin_msg_out(|msg| {
        if SessionMessage::msg_type(msg) == MsgTypeBase::Logon {
            msg.set_sender_comp_id(FixString::default());
        }
    });

    let start = if reset_unconfirmed {
        SessionStart::Reset
    } else {
        SessionStart::Resume
    };
    assert!(driver.open_initiator(start).is_empty());
    assert_eq!(driver.handler().output_errors().len(), 1);
    assert_eq!(
        driver.handler().output_errors()[0].error,
        SerializeErrorSnapshot::EmptyValue
    );

    let end = driver.session_end().unwrap();
    assert_eq!(end.reset_unconfirmed, reset_unconfirmed);
    assert_matches!(
        end.termination,
        Termination::SerializeError(SerializeError::EmptyValue)
    );

    assert!(driver.send_app_order().is_empty());
    driver.stage_app_order();
    driver.step_finalize();
    assert_eq!(driver.next_sender(), 1);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_err()
    );
}

#[rstest]
#[tokio::test]
async fn logout_serialize_error_keeps_final_archive_enabled(
    #[values(false, true)] reset_unconfirmed: bool,
) {
    let mut driver = if reset_unconfirmed {
        let mut driver = EngineDriver::new(SessionSettings::default());
        let _ = driver.open_initiator(SessionStart::Reset);
        driver
    } else {
        EngineDriver::logged_on(SessionSettings::default())
    };
    let next_before = driver.storage().next_sender_msg_seq_num();
    driver.handler_mut().set_on_admin_msg_out(|msg| {
        if SessionMessage::msg_type(msg) == MsgTypeBase::Logout {
            msg.set_sender_comp_id(FixString::default());
        }
    });

    assert!(driver.step_logout(false).is_empty());
    assert_eq!(driver.handler().output_errors().len(), 1);
    let end = driver.session_end().unwrap();
    assert_eq!(end.reset_unconfirmed, reset_unconfirmed);
    assert_matches!(
        end.termination,
        Termination::SerializeError(SerializeError::EmptyValue)
    );

    driver.stage_app_order();
    driver.step_finalize();
    assert!(
        driver
            .storage_mut()
            .fetch(next_before, next_before)
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn reset_probe_serialize_error_ends_preparation_without_blocking_archive() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().set_on_admin_msg_out(|msg| {
        if SessionMessage::msg_type(msg) == MsgTypeBase::TestRequest {
            msg.set_sender_comp_id(FixString::default());
        }
    });

    assert!(
        driver
            .step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert_eq!(driver.handler().output_errors().len(), 1);
    assert_eq!(
        driver.handler().output_errors()[0].error,
        SerializeErrorSnapshot::EmptyValue
    );
    let end = driver.assert_end_context(EndContext::Established);
    assert!(!end.reset_unconfirmed);
    assert_matches!(
        end.termination,
        Termination::SerializeError(SerializeError::EmptyValue)
    );

    assert!(driver.send_app_order().is_empty());
    driver.stage_app_order();
    driver.step_finalize();
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn acceptor_logon_ack_serialize_error_preserves_archive_block_across_transport_close() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.handler_mut().set_on_admin_msg_out(|msg| {
        if SessionMessage::msg_type(msg) == MsgTypeBase::Logon {
            msg.set_sender_comp_id(FixString::default());
        }
    });

    assert!(driver.step_input(inbound_logon(1)).is_empty());
    assert_eq!(driver.handler().output_errors().len(), 1);

    let end = driver.assert_end_context(EndContext::Logon);
    assert_matches!(
        end.termination,
        Termination::SerializeError(SerializeError::EmptyValue)
    );

    // Later transport event updates termination without downgrading LogonAborted.
    driver.step_transport_error(Termination::PeerClose);
    let end = driver.assert_end_context(EndContext::Logon);
    assert_matches!(end.termination, Termination::PeerClose);

    driver.stage_app_order();
    driver.step_finalize();
    assert_eq!(driver.next_sender(), 1);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_err()
    );
}

#[test]
fn fatal_storage_during_closing_app_drain_preserves_disconnect_cause_and_halts_teardown() {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::Store, 1, FailureTiming::Before);
    let mut driver = EngineDriver::logged_on_with_storage(SessionSettings::default(), storage);

    driver.stage_app_order();
    driver.stage_app_order();

    assert!(driver.step_logout(true).is_empty());
    assert_eq!(driver.handler().app_out_count(), 1);
    assert_eq!(driver.handler().admin_out_count(), 0);

    let end = driver.assert_closing(SessionEndReason::ApplicationForcedDisconnect);
    assert_matches!(end.termination, Termination::LocalClose);

    // FatalStorage blocks post-loop archiving and further storage access.
    let calls_after_drain = driver.storage().trace.borrow().calls.len();
    driver.step_finalize();
    assert_eq!(
        driver.storage().trace.borrow().calls.len(),
        calls_after_drain
    );
}
