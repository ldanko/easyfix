use std::{assert_matches, borrow::Cow, time::Duration};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use tokio::{io::AsyncReadExt, task, time};

use super::{
    harness::{TestEvent, build_harness_with_settings},
    reset_peer::running_reset_harness,
};
use crate::{
    application::{EndContext, InputAction, SessionEndReason, TimeoutKind},
    io::ControlMsg,
    messages_storage::MessagesStorage,
    test_helpers::{self, SessionEndSnapshot, TerminationSnapshot, nz_seq},
};

/// An in-flight `on_admin_msg_in(Logon)` callback for a confirming reset ACK
/// finishes before the loop checks the expired reset-ACK deadline (engine tests
/// cover the full `InputAction` matrix on confirmed reset ACKs).
#[tokio::test(flavor = "local", start_paused = true)]
async fn confirmed_ack_callback_finishes_before_its_expired_budget_is_considered() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.auto_disconnect_after_no_logon_response = Duration::from_secs(10);
    let mut harness = build_harness_with_settings(settings);
    let (mut started, release) = harness.handler.gate_admin_in(MsgTypeBase::Logon, 1);
    let mut peer = running_reset_harness(harness).await;
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let id = peer.probe().await;
    peer.send(&test_helpers::heartbeat(2, Some(id))).await;
    let logon = peer.read().await;
    assert_eq!(logon.msg_seq_num(), 1);
    assert_matches!(logon.try_as_admin(), Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    time::advance(Duration::from_secs(9)).await;
    peer.send(&test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        0,
        Some(true),
        None,
    ))
    .await;
    started.recv().await.unwrap();
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    time::advance(Duration::from_secs(2)).await;
    release.send(InputAction::Accept).unwrap();

    task::yield_now().await;
    peer.assert_silent();
    assert!(!peer.task.is_finished());
    peer.control.send(ControlMsg::Disconnect).await.unwrap();
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let mut storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
    assert_eq!(
        storage.fetch(nz_seq(1), nz_seq(1)).await,
        Ok(test_helpers::serialize_message(&logon).as_slice())
    );
    assert!(peer.buffer.is_empty());
    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
    assert!(peer.events.try_recv().is_err());
}

/// An in-flight `on_admin_msg_in(Heartbeat)` callback for the reset barrier
/// probe finishes even past the preparation deadline, emits `Logon(141=Y)`, and
/// arms a fresh ACK timeout budget afterward.
#[tokio::test(flavor = "local", start_paused = true)]
async fn reset_probe_callback_finishes_before_the_new_ack_budget_is_checked() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.running_session_reset_timeout = Duration::from_secs(30);
    settings.auto_disconnect_after_no_logon_response = Duration::from_secs(10);
    let mut harness = build_harness_with_settings(settings);
    let (mut started_rx, release) = harness.handler.gate_admin_in(MsgTypeBase::Heartbeat, 0);
    let mut peer = running_reset_harness(harness).await;
    let started = time::Instant::now();
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let id = peer.probe().await;
    time::advance(Duration::from_secs(29)).await;
    peer.send(&test_helpers::heartbeat(2, Some(id))).await;
    started_rx.recv().await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(29));
    time::advance(Duration::from_secs(2)).await;
    release.send(InputAction::Accept).unwrap();

    let logon = peer.read().await;
    let sent_at = time::Instant::now();
    assert_eq!(started.elapsed(), Duration::from_secs(31));
    assert_eq!(logon.msg_seq_num(), 1);
    assert_matches!(logon.try_as_admin(), Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );

    time::advance(Duration::from_secs(9)).await;
    task::yield_now().await;
    peer.assert_silent();
    assert!(!peer.task.is_finished());
    time::advance(Duration::from_secs(1)).await;
    let logout = peer.read().await;
    assert_eq!(sent_at.elapsed(), Duration::from_secs(10));
    assert_eq!(logout.msg_seq_num(), 2);
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(l)) if l.text.as_deref() == Some(fix_str!("Sequence number reset not acknowledged")));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::Logon)),
            termination: TerminationSnapshot::Timeout(TimeoutKind::Logon),
            reset_unconfirmed: true
        })
    );
    let mut storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 3);
    assert_eq!(storage.next_target_msg_seq_num().get(), 1);
    assert_eq!(
        storage.fetch(nz_seq(1), nz_seq(1)).await,
        Ok(test_helpers::serialize_message(&logon).as_slice())
    );
}

/// Rejecting the barrier probe past the preparation deadline runs the callback
/// outcome (`Reject<3>`) first, then fires the expired `ResetPreparation`
/// timeout (`Logout<5>`) because the barrier remained unsatisfied.
#[tokio::test(flavor = "local", start_paused = true)]
async fn reset_probe_callback_outcome_precedes_the_expired_preparation_budget() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut harness = build_harness_with_settings(settings);
    let (mut entered_rx, release) = harness.handler.gate_admin_in(MsgTypeBase::Heartbeat, 0);
    let mut peer = running_reset_harness(harness).await;
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let id = peer.probe().await;
    time::advance(Duration::from_secs(29)).await;
    peer.send(&test_helpers::heartbeat(2, Some(id))).await;
    entered_rx.recv().await.unwrap();
    time::advance(Duration::from_secs(2)).await;
    release
        .send(InputAction::Reject {
            reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
            tag: None,
            text: Some(Cow::Borrowed(fix_str!("Application reject"))),
        })
        .unwrap();
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    let reject = peer.read().await;
    assert_eq!(reject.msg_seq_num(), 3);
    assert_matches!(reject.try_as_admin(), Some(AdminBase::Reject(r)) if r.text.as_deref() == Some(fix_str!("Application reject")));
    let logout = peer.read().await;
    assert_eq!(logout.msg_seq_num(), 4);
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(l)) if l.text.as_deref() == Some(fix_str!("Sequence number reset preparation timed out (no response to TestRequest)")));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::ResetPreparation)),
            termination: TerminationSnapshot::Timeout(TimeoutKind::ResetPreparation),
            reset_unconfirmed: false,
        })
    );
    let mut storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 5);
    assert_eq!(storage.next_target_msg_seq_num().get(), 3);
    for seq in [1, 2] {
        assert!(storage.fetch(nz_seq(seq), nz_seq(seq)).await.is_ok());
    }
    let mut remainder = Vec::new();
    peer.wire.read_to_end(&mut remainder).await.unwrap();
    assert!(remainder.is_empty());
    assert!(peer.buffer.is_empty());
}
