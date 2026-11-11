use std::assert_matches;

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    deserializer::{DeserializeErrorKind, LogoutReason},
    fix_str,
};
use rstest::rstest;
use tokio::time::{Duration, advance};

use super::{
    reset_peer_support::reset_test_session,
    reset_support::commit_reset_admin,
    support::assert_msg_type,
};
use crate::{
    application::{EndContext, InputAction, SessionEndReason},
    engine::InputResult,
    messages_storage::MessagesStorage,
    test_helpers,
    test_helpers::{EngineBuilder, accept_input, as_admin, nz_seq, take_admin},
};

#[rstest]
#[tokio::test]
async fn invalid_peer_reset_heartbeat_preserves_storage(#[values(false, true)] established: bool) {
    let (mut engine, mut storage, history) = reset_test_session(established);
    let request = test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        -1,
        Some(true),
        None,
    );
    assert_matches!(
        engine.process_input_without_callback(request, &mut storage),
        Ok(InputResult::Handled)
    );
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert_eq!(storage.next_sender_msg_seq_num().get(), 40);
    assert_eq!(storage.next_target_msg_seq_num().get(), 40);
    assert_eq!(
        storage.fetch(nz_seq(1), nz_seq(1)).await.unwrap(),
        history.as_slice()
    );
    for msg_type in [MsgTypeBase::Reject, MsgTypeBase::Logout] {
        let mut reply = take_admin(&mut engine);
        assert_msg_type(&reply, msg_type);
        assert!(engine.fill_header(&mut reply, &mut storage).unwrap());
        assert!(engine.commit_send(reply, &mut storage).is_ok());
    }
    assert_eq!(storage.next_sender_msg_seq_num().get(), 42);
    assert_eq!(storage.next_target_msg_seq_num().get(), 40);
    assert_eq!(
        storage.fetch(nz_seq(1), nz_seq(1)).await.unwrap(),
        history.as_slice()
    );
    assert!(!engine.has_admin_output());
}

#[rstest]
fn logout_sent_error_paths_keep_the_first_logout_only(#[values(0, 1, 2)] case: u8) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    engine.on_control_logout(None, None, false);
    let _ = commit_reset_admin(&mut engine, &mut storage);
    let reason = match case {
        0 => {
            engine
                .on_deserialize_error(
                    DeserializeErrorKind::Logout(LogoutReason::MsgSeqNumMissing).into(),
                    &mut storage,
                )
                .unwrap();
            EndContext::Closing(SessionEndReason::MsgSeqNumNotFound)
        }
        1 => {
            engine
                .on_deserialize_error(
                    DeserializeErrorKind::Logout(LogoutReason::BeginStringMismatch).into(),
                    &mut storage,
                )
                .unwrap();
            EndContext::Closing(SessionEndReason::InvalidBeginString)
        }
        _ => {
            engine.on_oversized_message(10_000);
            EndContext::Closing(SessionEndReason::MessageTooLarge)
        }
    };
    assert_eq!(engine.session_end().map(|end| end.context), Some(reason));
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
    assert_eq!(storage.next_target_msg_seq_num().get(), 1);
    assert!(!engine.has_admin_output());
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn repeated_normal_logout_keeps_the_original_state(
    #[values(false, true)] acknowledged: bool,
) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    if acknowledged {
        accept_input(&mut engine, test_helpers::logout(1), &mut storage);
    } else {
        engine.send_logout(None, None);
    }
    let mut original_state = engine.state.logon_state;
    for drained in [false, true] {
        advance(Duration::from_secs(1)).await;
        engine.on_control_logout(None, None, false);
        engine.send_logout(None, None);
        if drained {
            engine.mark_logout_written();
        }
        assert_eq!(engine.state.logon_state, original_state);
        if !drained {
            let mut logout = take_admin(&mut engine);
            assert!(engine.fill_header(&mut logout, &mut storage).unwrap());
            assert!(engine.commit_send(logout, &mut storage).is_ok());
            engine.mark_logout_written();
            if !acknowledged {
                assert!(engine.logout_deadline().is_some());
            }
            original_state = engine.state.logon_state;
        }
        assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
        assert!(!engine.has_admin_output());
    }
}

#[rstest]
fn suppressing_logout_preserves_the_application_action(#[values(false, true)] disconnect: bool) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    engine.on_control_logout(None, None, false);
    let _ = commit_reset_admin(&mut engine, &mut storage);
    let before = engine.state.logon_state;
    let InputResult::AdminMsg(msg) = engine
        .on_input(test_helpers::heartbeat(1, None), &mut storage)
        .unwrap()
    else {
        panic!("expected Heartbeat callback")
    };
    engine
        .process_admin_input(
            msg,
            InputAction::Logout {
                session_status: None,
                text: None,
                disconnect,
            },
            &mut storage,
        )
        .unwrap();
    assert_eq!(engine.state.logon_state, before);
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
    assert!(!engine.has_admin_output());
    assert_eq!(
        engine.session_end().map(|end| end.context),
        disconnect.then_some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
}

#[rstest]
fn invalid_ack_body_values_end_the_session_after_confirming_reset(
    #[values(false, true)] negative_heartbeat: bool,
) {
    let (mut engine, mut storage) = super::reset_support::running_reset_sent_engine();
    engine.session_settings.enable_next_expected_msg_seq_num = true;
    let ack = test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        if negative_heartbeat { -1 } else { 30 },
        Some(true),
        if negative_heartbeat { None } else { Some(0) },
    );
    assert_matches!(
        engine.process_input_without_callback(ack, &mut storage),
        Ok(InputResult::Handled)
    );
    assert!(!engine.state.local_reset_unconfirmed);
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert_eq!(
        storage.next_target_msg_seq_num().get(),
        if negative_heartbeat { 2 } else { 1 }
    );
    if negative_heartbeat {
        let mut reject = take_admin(&mut engine);
        assert_matches!(as_admin(&reject), AdminBase::Reject(reject)
                if reject.ref_tag_id == Some(108)
                && reject.session_reject_reason == Some(SessionRejectReasonBase::ValueIsIncorrect.into()));
        assert!(engine.fill_header(&mut reject, &mut storage).unwrap());
        assert!(engine.commit_send(reject, &mut storage).is_ok());
    }
    let mut logout = take_admin(&mut engine);
    assert_msg_type(&logout, MsgTypeBase::Logout);
    assert!(engine.fill_header(&mut logout, &mut storage).unwrap());
    assert!(engine.commit_send(logout, &mut storage).is_ok());
    assert!(!engine.has_admin_output());
}
