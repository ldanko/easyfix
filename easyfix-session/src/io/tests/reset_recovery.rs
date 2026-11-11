use std::{assert_matches, time::Duration};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use rstest::rstest;
use tokio::{io::AsyncReadExt, sync::mpsc, time};

use super::{
    harness::{AdminGate, TestEvent, build_harness_with_settings},
    reset_peer::{running_reset_harness, running_reset_peer},
};
use crate::{
    application::{EndContext, InputAction, SessionEndReason},
    io::ControlMsg,
    messages_storage::MessagesStorage,
    test_helpers,
    test_helpers::{SessionEndSnapshot, TerminationSnapshot, nz_seq},
};

#[tokio::test(flavor = "local", start_paused = true)]
async fn reset_probe_keeps_output_heartbeats_alive_while_holding_app_sends() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = Some(1.try_into().unwrap());
    let mut peer = running_reset_peer(settings).await;
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let id = peer.probe().await;
    peer.sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    for seq in 3..=4 {
        time::advance(Duration::from_secs(1)).await;
        let heartbeat = peer.read().await;
        assert_eq!(heartbeat.msg_seq_num(), seq);
        assert_matches!(heartbeat.try_as_admin(), Some(AdminBase::Heartbeat(h)) if h.test_req_id.is_none());
        peer.assert_silent();
        assert!(!peer.task.is_finished());
    }
    peer.send(&test_helpers::heartbeat(2, Some(id))).await;
    let logon = peer.read().await;
    assert_eq!(logon.msg_seq_num(), 1);
    assert_matches!(logon.try_as_admin(), Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true) && l.heart_bt_int == 1);
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    peer.send(&test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        1,
        Some(true),
        None,
    ))
    .await;
    let order = peer.read().await;
    assert_eq!(order.msg_seq_num(), 2);
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    peer.control.send(ControlMsg::Disconnect).await.unwrap();
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    let storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 3);
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
}

#[rstest]
#[case::inbound_gap(true)]
#[case::keep_alive_probe(false)]
#[tokio::test(flavor = "local", start_paused = true)]
async fn running_reset_request_aborts_cleanly_when_session_is_not_clean(#[case] inbound_gap: bool) {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = if inbound_gap {
        None
    } else {
        Some(1.try_into().unwrap())
    };
    let mut peer = running_reset_peer(settings).await;
    if inbound_gap {
        peer.send(&test_helpers::heartbeat(3, None)).await;
        let rr = peer.read().await;
        assert_matches!(rr.try_as_admin(), Some(AdminBase::ResendRequest(_)));
    } else {
        time::advance(Duration::from_millis(1200)).await;
        loop {
            let msg = peer.read().await;
            if matches!(msg.try_as_admin(), Some(AdminBase::TestRequest(_))) {
                break;
            }
        }
    }
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let logout = peer.read().await;
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(l))
        if l.text.as_deref() == Some(fix_str!("Cannot reset sequence numbers during active recovery or keep-alive probe")));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ResetPreparationAborted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    let mut storage = peer.task.await.unwrap();
    assert!(storage.fetch(nz_seq(1), nz_seq(1)).await.is_ok());
    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
}

#[rstest]
#[case::sequence_gap(0)]
#[case::resend_request(1)]
#[case::simultaneous_reset(2)]
#[tokio::test(flavor = "local", start_paused = true)]
async fn running_reset_probe_aborts_on_disruption_on_the_wire(#[case] kind: u8) {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.accept_reset_in_session = true;
    let mut peer = running_reset_peer(settings).await;
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let _ = peer.probe().await;
    match kind {
        0 => peer.send(&test_helpers::heartbeat(5, None)).await,
        1 => peer.send(&test_helpers::resend_request(2, 1, 2)).await,
        _ => {
            peer.send(&test_helpers::logon_with_options(
                1,
                fix_str!("TARGET"),
                fix_str!("SENDER"),
                0,
                Some(true),
                None,
            ))
            .await;
        }
    }
    let logout = peer.read().await;
    assert_eq!(logout.msg_seq_num(), 3);
    let expected_reason = if kind == 2 {
        SessionEndReason::InvalidLogonState
    } else {
        SessionEndReason::ResetPreparationAborted
    };
    let expected_text = match kind {
        0 => fix_str!("Sequence number reset preparation aborted by sequence gap"),
        1 => fix_str!("Sequence number reset preparation aborted by ResendRequest"),
        _ => fix_str!("Simultaneous sequence number reset is not supported"),
    };
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(l))
        if l.text.as_deref() == Some(expected_text));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(reason),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        }) if reason == expected_reason
    );
    let mut storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 4);
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
    assert!(storage.fetch(nz_seq(1), nz_seq(1)).await.is_ok());
    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn running_reset_request_aborts_during_active_outgoing_resend() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut harness = build_harness_with_settings(settings);
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (action_tx, action_rx) = mpsc::unbounded_channel();
    harness.handler.admin_gate = Some(AdminGate {
        kind: MsgTypeBase::ResendRequest,
        skip: 0,
        entered: entered_tx,
        action: action_rx,
    });
    let mut peer = running_reset_harness(harness).await;

    for seq in 2..=3 {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
        let order = peer.read().await;
        assert_eq!(order.msg_seq_num(), seq);
    }

    // Pause in `on_admin_msg_in(ResendRequest)` so `ResetRunningSession` is
    // already queued in `control_rx` when the loop pops the range into
    // `active_resend` (emptying `pending_resends`) right before `try_recv()`.
    peer.send(&test_helpers::resend_request(2, 2, 3)).await;
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::ResendRequest)
    );
    entered_rx.recv().await.unwrap();
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    action_tx.send(InputAction::Accept).unwrap();

    let logout = peer.read().await;
    assert_eq!(logout.msg_seq_num(), 4);
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(l))
        if l.text.as_deref() == Some(fix_str!("Cannot reset sequence numbers during active recovery or keep-alive probe")));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ResetPreparationAborted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    let mut storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 5);
    assert_eq!(storage.next_target_msg_seq_num().get(), 3);
    assert!(storage.fetch(nz_seq(2), nz_seq(3)).await.is_ok());
    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
}
