use std::{assert_matches, borrow::Cow};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase, SessionStatusBase},
    fix_str,
    message::HeaderAccess,
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, RecordedInputError, assert_msg_type};
use crate::{
    application::{EndContext, InputAction, SessionEndReason, ValidationError},
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, FailingStorage, FailureTiming, StorageOp, as_admin},
};

// --- Reject ---

#[test]
fn on_reject_normal() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::reject(1, 1));
    assert!(out.is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

/// `SeqPolicy::SkipTooHigh` on `Reject<3>`: an out-of-sequence `Reject` must
/// neither trigger a `ResendRequest` cascade nor advance `NextNumIn` past the
/// missing sequence numbers below it.
#[test]
fn on_reject_too_high_skips_resend_without_advancing_target() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::reject(4, 1));
    assert!(out.is_empty());
    assert_eq!(driver.handler().admin_in().len(), 1);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);

    // Next normal message above the gap still requests the missing prefix from 1.
    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::ResendRequest(rr) if rr.begin_seq_no == 1 && rr.end_seq_no == 4
    );
}

#[rstest]
fn target_counter_failures_stop_admin_processing_and_future_dispatch(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
    #[values(
        test_helpers::heartbeat(1, None),
        test_helpers::sequence_reset(1, 5, true),
        test_helpers::reject(1, 1)
    )]
    msg: Box<Message>,
) {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::SetTarget, 1, timing);
    let mut driver = EngineDriver::logged_on_with_storage(SessionSettings::default(), storage);

    let out = driver.step_input(msg);
    assert!(out.is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::StorageError))
    );

    // Subsequent inputs must not touch the failed storage (FailingStorage
    // panics if any storage method is called after a failure).
    let out = driver.step_input(test_helpers::heartbeat(2, None));
    assert!(out.is_empty());
}

#[rstest]
fn target_counter_failure_stops_application_action_before_reply(
    #[values(FailureTiming::Before, FailureTiming::After)] timing: FailureTiming,
    #[values(
        InputAction::Accept,
        InputAction::Disconnect,
        InputAction::Reject {
            reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
            text: None,
            tag: None,
        },
    )]
    action: InputAction,
) {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::SetTarget, 1, timing);
    let mut driver = EngineDriver::logged_on_with_storage(SessionSettings::default(), storage);
    driver.handler_mut().push_app_action(action);

    let out = driver.step_input(test_helpers::new_order_single(1));
    assert!(out.is_empty());
    assert_eq!(driver.handler().app_in().len(), 1);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::StorageError))
    );
}

// --- on_input ---

#[test]
fn on_input_app_message_too_high() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    // msg seq=5, target expects 1 -> too high
    let out = driver.step_input(test_helpers::new_order_single(5));
    assert!(driver.handler().app_in().is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);
    let AdminBase::ResendRequest(ref rr) = as_admin(&out[0]) else {
        panic!("expected ResendRequest");
    };
    assert_eq!(rr.begin_seq_no, 1);
    assert_eq!(rr.end_seq_no, 4);

    // Closing the gap delivers the parked app message.
    for seq in 1..=4 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert_eq!(driver.handler().app_in().len(), 1);
    assert_eq!(driver.handler().app_in()[0].msg_seq_num(), 5);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
}

#[test]
fn on_input_before_logon() {
    // Not logged on, non-Logon message -> Disconnect
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.step_input(test_helpers::heartbeat(1, None));
    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num: 1,
            error: ValidationError::UnexpectedMessage,
            ..
        }]
    );
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    // Scenario 2S: the InvalidLogonState abort disconnects *without*
    // emitting a Logout or Reject - nothing precedes the bare disconnect.
    assert!(out.is_empty());
}

// --- application input actions ---

#[test]
fn process_app_input_accept() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().push_app_action(InputAction::Accept);

    let out = driver.step_input(test_helpers::new_order_single(1));
    assert!(out.is_empty());
    assert_eq!(driver.handler().app_in().len(), 1);
    assert_eq!(driver.handler().app_in()[0].msg_seq_num(), 1);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

#[test]
fn process_app_input_reject() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().push_app_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: Some(Cow::Borrowed(fix_str!("bad value"))),
        tag: Some(44),
    });

    let out = driver.step_input(test_helpers::new_order_single(1));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(ref reject) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(
        reject.session_reject_reason,
        Some(SessionRejectReasonBase::ValueIsIncorrect.into())
    );
    assert_eq!(reject.ref_seq_num, 1);
    assert_eq!(reject.ref_tag_id, Some(44));
    assert_eq!(reject.text.as_deref(), Some(fix_str!("bad value")));

    // Target seq incremented.
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

#[test]
fn process_app_input_logout_with_disconnect() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().push_app_action(InputAction::Logout {
        session_status: None,
        text: Some(Cow::Borrowed(fix_str!("bad credentials"))),
        disconnect: true,
    });

    let out = driver.step_input(test_helpers::new_order_single(1));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    // The refused message was still received: a reconnecting peer carries on
    // from 2, and expecting 1 again would draw a resend of what the
    // application already saw.
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

/// `Logout { disconnect: false }` starts the logout exchange, and the peer's
/// response arrives one past the refused message - so the refused message's
/// number must be consumed here, or that response is "too high" and the
/// exchange stalls on a ResendRequest the peer never answers.
#[test]
fn process_app_input_logout_without_disconnect() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().push_app_action(InputAction::Logout {
        session_status: Some(SessionStatusBase::SessionLogoutComplete.into()),
        text: None,
        disconnect: false,
    });

    let out = driver.step_input(test_helpers::new_order_single(1));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    // The peer's Logout response, numbered right after the refused message,
    // is in sequence and completes the exchange.
    let out = driver.step_input(test_helpers::logout(2));
    assert!(
        out.is_empty(),
        "no ResendRequest: the refused message's number was consumed"
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::LocalLogout)
    );
}

#[test]
fn process_app_input_disconnect() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .handler_mut()
        .push_app_action(InputAction::Disconnect);

    let out = driver.step_input(test_helpers::new_order_single(1));
    assert!(out.is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}
