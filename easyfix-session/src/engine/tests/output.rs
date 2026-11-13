use std::{assert_matches, borrow::Cow, io};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    basic_types::{DateTime, FixStr, FixString, SeqNum, TimePrecision, Utc, UtcTimestamp},
    fix_str,
    message::{HeaderAccess, SessionMessage},
    serializer::SerializeError,
    version::Version,
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, assert_msg_type};
use crate::{
    application::{EndContext, InputAction, IoOperation, SessionEndReason, Termination},
    engine::output::text_field,
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{
        self, FailingStorage, FailureTiming, SerializeErrorSnapshot, StorageOp, as_admin, nz_len,
        nz_seq,
    },
};

/// `Text(58)` is optional on `Reject<3>` (FIX Transport Section 5.5), so an
/// application that has nothing to add beyond `SessionRejectReason(373)` omits
/// the field. All spellings of "no text" must reach that same encoding: an
/// empty value is not a legal FIX field - Session Layer reserves
/// `SessionRejectReason = 4, Tag specified without a value` for it - so
/// emitting `58=` would fail serialization and, before the Reject ever got a
/// seq num on the wire, cost the whole message.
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
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(reject) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(
        reject.text, None,
        "empty Text(58) must be omitted: {text:?}"
    );
    assert_eq!(reject.ref_seq_num, 1);
    assert_eq!(reject.ref_tag_id, Some(999));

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
    assert_matches!(result, Some(Cow::Owned(text))
        if text == literal && text.as_bytes().as_ptr() == allocation);
}

#[rstest]
#[case::heartbeat("Heartbeat", test_helpers::heartbeat_with_empty_header())]
#[case::new_order_single("NewOrderSingle", test_helpers::new_order_single_with_empty_header())]
fn outbound_send_stamps_empty_header_fields_and_increments_sender_counter(
    #[case] case: &'static str,
    #[case] msg: Box<Message>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let precision = SessionSettings::default().time_precision;
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        1,
        "{case}"
    );

    let before = Utc::now();
    let out = driver.step_send(msg);
    let after = Utc::now();

    assert_eq!(out.len(), 1, "{case}");
    let sent = &out[0];
    assert_eq!(sent.version(), Version::FIXT11, "{case}");
    assert_eq!(sent.sender_comp_id(), fix_str!("SENDER"), "{case}");
    assert_eq!(sent.target_comp_id(), fix_str!("TARGET"), "{case}");
    assert_eq!(sent.msg_seq_num(), 1, "{case}");
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        2,
        "{case}"
    );
    assert_ne!(sent.sending_time(), UtcTimestamp::MIN_UTC, "{case}");

    // Stamping truncates to the session precision, so apply the same
    // truncation to the lower bound before comparing timestamps.
    let lower = UtcTimestamp::with_precision(before, precision).timestamp();
    let sending_time = sent.sending_time().timestamp();
    assert!(
        sending_time >= lower && sending_time <= after,
        "{case}: SendingTime {sending_time} should be between {lower} and {after}"
    );
    assert_eq!(sent.sending_time().precision(), precision, "{case}");
}

#[rstest]
#[case::heartbeat("Heartbeat", test_helpers::heartbeat_with_empty_header())]
#[case::new_order_single("NewOrderSingle", test_helpers::new_order_single_with_empty_header())]
fn outbound_send_preserves_preset_sending_time(
    #[values(
        UtcTimestamp::now(TimePrecision::Nanos),
        UtcTimestamp::with_secs(DateTime::from_timestamp(1_700_000_000, 0).unwrap())
    )]
    preset_time: UtcTimestamp,
    #[case] case: &'static str,
    #[case] mut msg: Box<Message>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    msg.set_sending_time(preset_time);
    let out = driver.step_send(msg);
    assert_eq!(out.len(), 1, "{case}");
    assert_eq!(
        out[0].sending_time(),
        preset_time,
        "{case}: {preset_time:?}"
    );
}

#[rstest]
#[case::heartbeat("Heartbeat", test_helpers::heartbeat_with_empty_header())]
#[case::new_order_single("NewOrderSingle", test_helpers::new_order_single(42))]
fn outbound_send_preserves_preset_seq_num_without_incrementing_sender_counter(
    #[case] case: &'static str,
    #[case] mut msg: Box<Message>,
) {
    msg.set_msg_seq_num(42);
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_send(msg);
    assert_eq!(out.len(), 1, "{case}");
    assert_eq!(out[0].msg_seq_num(), 42, "{case}");
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        1,
        "{case}"
    );
}

#[rstest]
#[case::heartbeat("Heartbeat", test_helpers::heartbeat_with_empty_header())]
#[case::new_order_single("NewOrderSingle", test_helpers::new_order_single_with_empty_header())]
fn outbound_send_preserves_preset_comp_ids(
    #[case] case: &'static str,
    #[case] mut msg: Box<Message>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    msg.set_sender_comp_id(fix_str!("CUSTOM_SENDER").to_owned());
    msg.set_target_comp_id(fix_str!("CUSTOM_TARGET").to_owned());
    let out = driver.step_send(msg);
    assert_eq!(out.len(), 1, "{case}");
    assert_eq!(out[0].sender_comp_id(), fix_str!("CUSTOM_SENDER"), "{case}");
    assert_eq!(out[0].target_comp_id(), fix_str!("CUSTOM_TARGET"), "{case}");
}

#[rstest]
#[case::heartbeat("Heartbeat", test_helpers::heartbeat_with_empty_header())]
#[case::new_order_single("NewOrderSingle", test_helpers::new_order_single_with_empty_header())]
#[tokio::test]
async fn outbound_send_persists_message_in_storage(
    #[case] case: &'static str,
    #[case] msg: Box<Message>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_send(msg);
    assert_eq!(out.len(), 1, "{case}");
    let seq_num = out[0].msg_seq_num();

    let bytes = driver
        .storage_mut()
        .fetch(nz_seq(seq_num), nz_seq(seq_num))
        .await;
    assert!(
        bytes.is_ok(),
        "{case}: storage should have message at seq {seq_num}"
    );
}

#[tokio::test]
async fn finalize_archives_staged_app_message_for_resend() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    driver.step_finalize();

    // No wire output produced on archive, but storage holds seq 1.
    assert!(driver.last_raw_wire().is_empty());
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn outbound_send_serialize_failure_reports_output_error_and_releases_seq_num() {
    // max_message_size too small for a NewOrderSingle with filled header.
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_message_size: const { nz_len(140) },
        ..Default::default()
    });

    let out = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert!(out.is_empty(), "a failed commit must not emit output");

    let errors = driver.handler_mut().take_output_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].error,
        SerializeErrorSnapshot::MaxMessageSizeExceeded
    );
    // Only a message that is sent consumes a sequence number (FIX Session
    // Layer Section 4.1): the number goes back to the counter, and the stamps are
    // cleared on the message so fixing and re-staging it cannot produce a
    // duplicate number or a stale time.
    assert_eq!(errors[0].msg.msg_seq_num(), 0);
    assert_eq!(errors[0].msg.sending_time(), UtcTimestamp::MIN_UTC);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        1,
        "a failed commit must release its sequence number"
    );
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_err()
    );

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(
        out[0].msg_seq_num(),
        1,
        "the next message takes the number the failed one never used"
    );
}

/// The engine undoes only its own stamps. A number the producer set itself
/// never touched the counter, so there is nothing to release and the number
/// stays on the message - keeping it consistent with the counter is the
/// producer's business, as it was before the failure.
#[test]
fn serialize_failure_leaves_a_producer_numbered_message_alone() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_message_size: const { nz_len(140) },
        ..Default::default()
    });
    let counter_before = driver.storage().next_sender_msg_seq_num();

    let mut msg = test_helpers::new_order_single_with_empty_header();
    msg.set_msg_seq_num(7);
    let out = driver.step_send(msg);
    assert!(out.is_empty());

    let errors = driver.handler_mut().take_output_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(driver.storage().next_sender_msg_seq_num(), counter_before);
    assert_eq!(errors[0].msg.msg_seq_num(), 7);
    assert_eq!(
        errors[0].msg.sending_time(),
        UtcTimestamp::MIN_UTC,
        "the SendingTime stamp was the engine's and is undone"
    );
}

/// A serialization failure at `MAX - 1` never commits the counter or latches
/// `SeqNumExhausted`: `MAX - 1` stays available for a subsequent message, and
/// only once that message succeeds does the counter reach `MAX` and end the
/// session.
#[test]
fn serialize_failure_at_the_ceiling_keeps_last_usable_number_available() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_message_size: const { nz_len(140) },
        ..Default::default()
    });
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();

    let out = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert!(out.is_empty());

    let errors = driver.handler_mut().take_output_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        SeqNum::MAX - 1
    );
    assert_eq!(errors[0].msg.msg_seq_num(), 0);
    assert_eq!(errors[0].msg.sending_time(), UtcTimestamp::MIN_UTC);
    assert!(driver.session_end().is_none());

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        SeqNum::MAX
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
}

#[tokio::test]
async fn finalize_archive_serialize_failure_releases_seq_num_and_stores_nothing() {
    // Post-disconnect drain: on failure we don't push output (we're
    // disconnected), the storage is left empty, and the seq num goes back to
    // the counter for the next drained message, so what is persisted for
    // resend stays contiguous.
    let mut driver = EngineDriver::logged_on(SessionSettings {
        max_message_size: const { nz_len(140) },
        ..Default::default()
    });
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    driver.step_finalize();

    assert!(driver.last_raw_wire().is_empty());
    let errors = driver.handler_mut().take_output_errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(
        errors[0].error,
        SerializeErrorSnapshot::MaxMessageSizeExceeded
    );
    assert!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .is_err()
    );
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 1);
    assert_eq!(errors[0].msg.msg_seq_num(), 0);
    assert_eq!(errors[0].msg.sending_time(), UtcTimestamp::MIN_UTC);
}

#[test]
fn on_user_send_allocates_sequential_seq_nums() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());

    for expected_seq in 1..=3 {
        let out = driver.step_send(test_helpers::new_order_single_with_empty_header());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg_seq_num(), expected_seq);
    }

    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 4);
}

#[rstest]
fn sender_counter_failure_after_store_stops_before_output(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
) {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::SetSender, 1, timing);
    let mut driver = EngineDriver::logged_on_with_storage(SessionSettings::default(), storage);

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert!(out.is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::StorageError))
    );
    assert_eq!(driver.storage().trace.borrow().serialized, 1);
    assert_eq!(
        driver.storage().trace.borrow().calls.last(),
        Some(&StorageOp::SetSender)
    );

    // Subsequent send must not touch failed storage.
    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert!(out.is_empty());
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
        let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
        assert!(out.is_empty());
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
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::StorageError))
    );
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

    let out = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert!(out.is_empty());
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
    // Post-disconnect archive hits SetSender failure and latches FatalStorage,
    // without overwriting the earlier transport cause.
    driver.stage_app(test_helpers::heartbeat_with_empty_header());
    driver.step_finalize();

    let end = driver.session_end().unwrap();
    assert_eq!(end.context, EndContext::Logon);
    assert_matches!(&end.termination, Termination::IoError { operation: IoOperation::Read, error }
        if error.kind() == io::ErrorKind::ConnectionReset);
    // Subsequent input must not touch failed storage.
    let out = driver.step_input(test_helpers::heartbeat(1, None));
    assert!(out.is_empty());
}

#[test]
fn fatal_latch_records_storage_error_alongside_unconfirmed_reset() {
    let mut storage = FailingStorage::new();
    // Reset succeeds (setting local_reset_unconfirmed), then stamping the
    // reset Logon fails on SetSender.
    storage.fail_on(StorageOp::SetSender, 1, FailureTiming::Before);
    let mut driver = EngineDriver::with_storage(SessionSettings::default(), storage);
    let out = driver.open_initiator(SessionStart::Reset);
    assert!(out.is_empty());
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::StorageError)
    );
    assert!(end.reset_unconfirmed);
    // Subsequent input must not touch failed storage.
    let out = driver.step_input(test_helpers::heartbeat(1, None));
    assert!(out.is_empty());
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
    let out = driver.open_initiator(start);
    assert!(out.is_empty());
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

    // App sends and final archiving are both disabled after a failed Logon.
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    driver.step_finalize();
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 1);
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

    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    assert!(out.is_empty());
    assert_eq!(driver.handler().output_errors().len(), 1);
    let end = driver.session_end().unwrap();
    assert_eq!(end.reset_unconfirmed, reset_unconfirmed);
    assert_matches!(
        end.termination,
        Termination::SerializeError(SerializeError::EmptyValue)
    );

    // Final archiving remains available after a Logout serialization failure.
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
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

    let out = driver.step_control(ControlMsg::ResetRunningSession);
    assert!(out.is_empty());
    assert_eq!(driver.handler().output_errors().len(), 1);
    let end = driver.session_end().unwrap();
    assert_eq!(end.context, EndContext::Established);
    assert!(!end.reset_unconfirmed);
    assert_matches!(
        end.termination,
        Termination::SerializeError(SerializeError::EmptyValue)
    );

    // App sends are disallowed, but final archiving remains available.
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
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

    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert!(out.is_empty());
    assert_eq!(driver.handler().output_errors().len(), 1);

    let end = driver.session_end().unwrap();
    assert_eq!(end.context, EndContext::Logon);
    assert_matches!(
        end.termination,
        Termination::SerializeError(SerializeError::EmptyValue)
    );

    // A later transport event updates `termination` without downgrading
    // `LogonAborted`, so final archiving remains suppressed at seq 1.
    driver.step_transport_error(Termination::PeerClose);
    let end = driver.session_end().unwrap();
    assert_eq!(end.context, EndContext::Logon);
    assert_matches!(end.termination, Termination::PeerClose);

    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    driver.step_finalize();
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 1);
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

    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    driver.stage_app(test_helpers::new_order_single_with_empty_header());

    let out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: true,
    });
    assert!(out.is_empty());
    assert_eq!(driver.handler().app_out_count(), 1);
    assert_eq!(driver.handler().admin_out_count(), 0);

    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert_matches!(end.termination, Termination::LocalClose);

    // FatalStorage blocks post-loop archiving and further storage access.
    let calls_after_drain = driver.storage().trace.borrow().calls.len();
    driver.step_finalize();
    assert_eq!(
        driver.storage().trace.borrow().calls.len(),
        calls_after_drain
    );
}
