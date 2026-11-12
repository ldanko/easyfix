use std::{assert_matches, time::Duration};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use rstest::rstest;
use tokio::{io::AsyncReadExt, time};

use super::{
    harness::{TestEvent, build_harness_with_settings},
    reset_peer::{running_reset_harness, running_reset_peer},
};
use crate::{
    application::{EndContext, InputAction, SessionEndReason},
    io::ControlMsg,
    messages_storage::MessagesStorage,
    test_helpers::{self, SessionEndSnapshot, TerminationSnapshot},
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

/// Requesting a running reset while an outgoing resend is active (`resend_batch_size = 1`)
/// finishes draining the resend stream before emitting the barrier `TestRequest`,
/// then resets cleanly after the matching `Heartbeat`.
#[tokio::test(flavor = "local", start_paused = true)]
async fn running_reset_during_active_outgoing_resend_drains_resend_then_completes() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut harness = build_harness_with_settings(settings);
    let (mut entered_rx, action_tx) = harness.handler.gate_admin_in(MsgTypeBase::ResendRequest, 0);
    let mut peer = running_reset_harness(harness).await;

    for seq in 2..=3 {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
        let order = peer.read().await;
        assert_eq!(order.msg_seq_num(), seq);
    }

    // Queue `ResetRunningSession` while the loop is about to start resending 2..=3.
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

    // Resent orders 2 and 3 arrive first (not interleaved with TestRequest).
    for seq in 2..=3 {
        let resent = peer.read().await;
        assert_eq!(resent.msg_seq_num(), seq);
        assert_eq!(resent.poss_dup_flag(), Some(true));
    }

    // Only after the resend drains does the barrier TestRequest go out at seq 4.
    let probe = peer.read().await;
    assert_eq!(probe.msg_seq_num(), 4);
    let AdminBase::TestRequest(tr) = probe.try_as_admin().unwrap() else {
        panic!("expected barrier TestRequest after resend drained");
    };
    let id = tr.test_req_id.into_owned();

    // Answering the probe completes the reset and sends Logon(141=Y, 34=1).
    peer.send(&test_helpers::heartbeat(3, Some(id))).await;
    let logon = peer.read().await;
    assert_eq!(logon.msg_seq_num(), 1);
    assert_matches!(
        logon.try_as_admin(),
        Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true)
    );
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );

    peer.send(&test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        0,
        Some(true),
        None,
    ))
    .await;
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
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
}

/// When `ResetRunningSession` queues its barrier `TestRequest` behind an active
/// multi-batch resend (`resend_batch_size = 1`), cancelling via `Disconnect` or
/// `Logout` before the resend finishes must drop that unsent `TestRequest`
/// instead of writing it to TCP.
#[rstest]
#[case::disconnect(true)]
#[case::logout(false)]
#[tokio::test(flavor = "local", start_paused = true)]
async fn cancelling_pending_reset_during_active_resend_drops_unsent_probe(
    #[case] disconnect: bool,
) {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut harness = build_harness_with_settings(settings);
    let (mut entered_rx, action_tx) = harness.handler.gate_admin_in(MsgTypeBase::ResendRequest, 0);
    let mut peer = running_reset_harness(harness).await;

    for seq in 2..=4 {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
        let order = peer.read().await;
        assert_eq!(order.msg_seq_num(), seq);
    }

    // Queue ResetRunningSession followed immediately by Disconnect/Logout while
    // ResendRequest(2..=4) is paused in on_admin_msg_in. On resume, the loop
    // picks up active_resend = 2..=4, consumes ResetRunningSession (holding the
    // probe in admin_output), replays one batch, then consumes Disconnect/Logout.
    peer.send(&test_helpers::resend_request(2, 2, 4)).await;
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::ResendRequest)
    );
    entered_rx.recv().await.unwrap();
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    if disconnect {
        peer.control.send(ControlMsg::Disconnect).await.unwrap();
    } else {
        peer.control
            .send(ControlMsg::Logout {
                session_status: None,
                text: None,
                disconnect: false,
            })
            .await
            .unwrap();
    }
    action_tx.send(InputAction::Accept).unwrap();

    if disconnect {
        // One resend batch ran between the two control_rx.try_recv() calls;
        // then Disconnect ended the loop without sending the unsent probe.
        let resent = peer.read().await;
        assert_eq!(resent.msg_seq_num(), 2);
        assert_eq!(resent.poss_dup_flag(), Some(true));
        assert_matches!(
            peer.events.recv().await.unwrap(),
            TestEvent::SessionEnd(SessionEndSnapshot {
                context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
                termination: TerminationSnapshot::LocalClose,
                reset_unconfirmed: false
            })
        );
        let mut rest = Vec::new();
        peer.wire.read_to_end(&mut rest).await.unwrap();
        assert!(
            rest.is_empty() && peer.buffer.is_empty(),
            "unsent reset probe must not be written on Disconnect"
        );
        let storage = peer.task.await.unwrap();
        assert_eq!(storage.next_sender_msg_seq_num().get(), 5);
    } else {
        // Logout drains after the active resend completes, with NO reset probe
        // ahead of Logout.
        for seq in 2..=4 {
            let resent = peer.read().await;
            assert_eq!(resent.msg_seq_num(), seq);
            assert_eq!(resent.poss_dup_flag(), Some(true));
        }
        let logout = peer.read().await;
        assert_eq!(logout.msg_seq_num(), 5);
        assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(_)));
        peer.send(&test_helpers::logout(3)).await;
        assert_matches!(
            peer.events.recv().await.unwrap(),
            TestEvent::AdminMsgIn(MsgTypeBase::Logout)
        );
        assert_matches!(
            peer.events.recv().await.unwrap(),
            TestEvent::SessionEnd(SessionEndSnapshot {
                context: EndContext::LocalLogout,
                termination: TerminationSnapshot::LocalClose,
                reset_unconfirmed: false
            })
        );
        let storage = peer.task.await.unwrap();
        assert_eq!(storage.next_sender_msg_seq_num().get(), 6);
    }
}

/// Once the matching `Heartbeat(RESET-1)` satisfies the barrier while an
/// inbound gap is still open, closing that gap with a `ResendRequest` must
/// finish draining all multi-batch resent messages (`resend_batch_size = 1`)
/// AND any old-epoch `admin_output` reply before wiping storage and emitting
/// `Logon(141=Y, 34=1)`.
#[tokio::test(flavor = "local", start_paused = true)]
async fn probe_satisfied_drains_active_resend_and_old_epoch_admin_output_before_reset() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut peer = running_reset_peer(settings).await;

    for seq in 2..=4 {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
        let order = peer.read().await;
        assert_eq!(order.msg_seq_num(), seq);
    }

    // Start the running-reset barrier: probe TestRequest goes out at seq 5.
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let probe = peer.read().await;
    assert_eq!(probe.msg_seq_num(), 5);
    let AdminBase::TestRequest(tr) = probe.try_as_admin().unwrap() else {
        panic!("expected barrier TestRequest");
    };
    let id = tr.test_req_id.into_owned();

    // Peer parks TestRequest(34=4, "PEER-1"), opening gap 2..=3.
    peer.send(&test_helpers::test_request(4, fix_str!("PEER-1")))
        .await;
    let rr = peer.read().await;
    assert_eq!(rr.msg_seq_num(), 6);
    assert_matches!(
        rr.try_as_admin(),
        Some(AdminBase::ResendRequest(r)) if r.begin_seq_no == 2 && r.end_seq_no == 3
    );

    // Peer sends in-sequence Heartbeat(34=2, RESET-1): enters ProbeSatisfied
    // while gap 3 and parked seq 4 remain open.
    peer.send(&test_helpers::heartbeat(2, Some(id))).await;
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    peer.assert_silent();

    // Peer closes gap 3 with a PossDup ResendRequest(34=3, 7=2, 16=4).
    let mut peer_rr = test_helpers::resend_request(3, 2, 4);
    peer_rr.set_poss_dup_flag(Some(true));
    peer_rr.set_orig_sending_time(Some(peer_rr.sending_time()));
    peer.send(&peer_rr).await;

    // Under resend_batch_size = 1, resent orders 2..=4 must all replay from
    // intact pre-reset storage first.
    for seq in 2..=4 {
        let resent = peer.read().await;
        assert_eq!(resent.msg_seq_num(), seq);
        assert_eq!(resent.poss_dup_flag(), Some(true));
    }

    // Next, parked TestRequest(34=4, "PEER-1") drains and its Heartbeat reply
    // goes out on old-epoch seq 7 before storage is wiped.
    let old_hb = peer.read().await;
    assert_eq!(old_hb.msg_seq_num(), 7);
    assert_matches!(
        old_hb.try_as_admin(),
        Some(AdminBase::Heartbeat(h)) if h.test_req_id.as_deref() == Some(fix_str!("PEER-1"))
    );

    // Only after resend and old-epoch admin_output drain does storage reset
    // and Logon(141=Y, 34=1) go out.
    let logon = peer.read().await;
    assert_eq!(logon.msg_seq_num(), 1);
    assert_matches!(
        logon.try_as_admin(),
        Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true)
    );

    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::ResendRequest)
    );
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::TestRequest)
    );

    // Confirming the reset completes cleanly.
    peer.send(&test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        0,
        Some(true),
        None,
    ))
    .await;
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
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
}
