use std::borrow::Cow;

use easyfix_core::{
    base_messages::{MsgTypeBase, SessionRejectReasonBase, SessionStatusBase},
    fix_str,
    message::HeaderAccess,
};
use easyfix_test_messages::Message;
use rstest::rstest;

use super::support::{EngineDriver, assert_msg_type, assert_reject, assert_single_resend_request};
use crate::{
    application::{EndContext, InputAction, SessionEndReason},
    settings::SessionSettings,
    test_helpers::{self, FailingStorage, FailureTiming, StorageOp},
};

// --- Reject ---

#[test]
fn on_reject_normal() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    assert!(driver.step_input(test_helpers::reject(1, 1)).is_empty());
    assert_eq!(driver.next_target(), 2);
}

/// `SeqPolicy::SkipTooHigh` on `Reject<3>`: an out-of-sequence `Reject` neither
/// triggers a `ResendRequest` cascade nor advances `NextNumIn`.
#[test]
fn on_reject_too_high_skips_resend_without_advancing_target() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    assert!(driver.step_input(test_helpers::reject(4, 1)).is_empty());
    assert_eq!(driver.handler().admin_in().len(), 1);
    assert_eq!(driver.next_target(), 1);

    let out = driver.step_input(test_helpers::heartbeat(5, None));
    assert_single_resend_request(&out, 1, 4);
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

    assert!(driver.step_input(msg).is_empty());
    driver.assert_closing(SessionEndReason::StorageError);

    // Subsequent inputs must not touch the failed storage.
    assert!(
        driver
            .step_input(test_helpers::heartbeat(2, None))
            .is_empty()
    );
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

    assert!(
        driver
            .step_input(test_helpers::new_order_single(1))
            .is_empty()
    );
    assert_eq!(driver.handler().app_in().len(), 1);
    driver.assert_closing(SessionEndReason::StorageError);
}

// --- application input actions ---

#[test]
fn process_app_input_accept() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().push_app_action(InputAction::Accept);

    assert!(
        driver
            .step_input(test_helpers::new_order_single(1))
            .is_empty()
    );
    assert_eq!(driver.handler().app_in().len(), 1);
    assert_eq!(driver.handler().app_in()[0].msg_seq_num(), 1);
    assert_eq!(driver.next_target(), 2);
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
    let reject = assert_reject(
        &out[0],
        1,
        Some(44),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert_eq!(reject.text.as_deref(), Some(fix_str!("bad value")));
    assert_eq!(driver.next_target(), 2);
}

#[rstest]
#[case::logout_disconnect(
    InputAction::Logout {
        session_status: None,
        text: Some(Cow::Borrowed(fix_str!("bad credentials"))),
        disconnect: true,
    },
    true,
    Some(SessionEndReason::ApplicationForcedDisconnect),
)]
#[case::logout_exchange(
    InputAction::Logout {
        session_status: Some(SessionStatusBase::SessionLogoutComplete.into()),
        text: None,
        disconnect: false,
    },
    true,
    None,
)]
#[case::disconnect(
    InputAction::Disconnect,
    false,
    Some(SessionEndReason::ApplicationForcedDisconnect)
)]
fn process_app_input_termination_actions(
    #[case] action: InputAction,
    #[case] emits_logout: bool,
    #[case] immediate_close: Option<SessionEndReason>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.handler_mut().push_app_action(action);

    let out = driver.step_input(test_helpers::new_order_single(1));
    assert_eq!(driver.next_target(), 2);
    if emits_logout {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
    } else {
        assert!(out.is_empty());
    }
    if let Some(reason) = immediate_close {
        driver.assert_closing(reason);
    } else {
        assert!(driver.session_end().is_none());
        // Peer's Logout response at seq 2 completes the exchange cleanly.
        assert!(driver.step_input(test_helpers::logout(2)).is_empty());
        driver.assert_end_context(EndContext::LocalLogout);
    }
}
