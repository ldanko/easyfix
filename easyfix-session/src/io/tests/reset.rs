use std::{assert_matches, io::ErrorKind, time::Duration};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::{Body, Message};
use rstest::rstest;
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    task, time,
};

use super::{
    harness::{FaultReader, TestEvent, build_harness_with_settings},
    reset_peer::{
        GateWriter, gated_reset_peer, running_reset_harness, running_reset_peer,
        running_reset_transport,
    },
};
use crate::{
    application::{EndContext, InputAction, IoOperation, SessionEndReason},
    initiator::SessionStart,
    io::{ControlMsg, SessionOpening},
    messages_storage::MessagesStorage,
    test_helpers::{self, SessionEndSnapshot, TerminationSnapshot, nz_seq},
};

#[rstest]
#[tokio::test(flavor = "local", start_paused = true)]
async fn failed_reset_logon_writes_keep_the_committed_reset_and_failure_reason(
    #[values(false, true)] at_connect: bool,
    #[values(false, true)] write_timeout: bool,
) {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.write_timeout = Duration::from_secs(5);
    let (mut events, task, mut wire, mut buffer, mut gate) = if at_connect {
        let mut harness = build_harness_with_settings(settings);
        harness
            .storage
            .set_next_sender_msg_seq_num(nz_seq(40))
            .unwrap();
        harness
            .storage
            .set_next_target_msg_seq_num(nz_seq(40))
            .unwrap();
        let (server, wire) = io::duplex(65536);
        let (reader, writer) = io::split(server);
        let (writer, gate) = GateWriter::new(writer, true);
        let (task, events, _control) = harness.spawn(
            SessionOpening::SendLogon(SessionStart::Reset),
            reader,
            writer,
        );
        (events, task, wire, Vec::new(), gate)
    } else {
        let (mut peer, gate) = gated_reset_peer(settings).await;
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
        assert_eq!(peer.read().await.msg_seq_num(), 2);
        peer.control
            .send(ControlMsg::ResetRunningSession)
            .await
            .unwrap();
        let id = peer.probe().await;
        gate.armed.set(true);
        peer.send(&test_helpers::heartbeat(2, Some(id))).await;
        assert_matches!(
            peer.events.recv().await.unwrap(),
            TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
        );
        assert_eq!(peer.sender.backlog_len(), 0);
        (peer.events, peer.task, peer.wire, peer.buffer, gate)
    };
    let pending_bytes = gate.entered.recv().await.unwrap();
    let pending = Message::from_bytes(&pending_bytes).unwrap();
    assert_eq!(pending.msg_seq_num(), 1);
    assert_matches!(pending.try_as_admin(), Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true));
    if write_timeout {
        time::advance(Duration::from_secs(5)).await;
    } else {
        gate.release.send(Err(ErrorKind::BrokenPipe)).unwrap();
    }
    let expected = SessionEndSnapshot {
        context: if at_connect {
            EndContext::Logon
        } else {
            EndContext::Reset
        },
        termination: TerminationSnapshot::IoError {
            operation: IoOperation::Write,
            kind: if write_timeout {
                ErrorKind::TimedOut
            } else {
                ErrorKind::BrokenPipe
            },
        },
        reset_unconfirmed: true,
    };
    assert_matches!(events.recv().await.unwrap(), TestEvent::SessionEnd(end) if end == expected);
    let mut storage = task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
    assert_eq!(storage.next_target_msg_seq_num().get(), 1);
    assert_eq!(
        storage.fetch(nz_seq(1), nz_seq(1)).await,
        Ok(pending_bytes.as_slice())
    );
    for seq in [2, 3, 40] {
        assert!(storage.fetch(nz_seq(seq), nz_seq(seq)).await.is_err());
    }
    wire.read_to_end(&mut buffer).await.unwrap();
    assert!(buffer.is_empty());
    assert!(events.try_recv().is_err());
}

#[rstest]
#[case::unsent_count_cap(false, true)]
#[case::sent_count_cap(true, true)]
#[case::sent_no_count_cap(true, false)]
#[tokio::test(flavor = "local", start_paused = true)]
async fn reset_send_gates_preserve_disconnect_storage_and_the_count_cap(
    #[case] sent: bool,
    #[case] count_cap: bool,
) {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.max_outbound_queued_messages = Some(1.try_into().unwrap());
    let mut peer = running_reset_peer(settings).await;
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let id = peer.probe().await;
    if sent {
        peer.send(&test_helpers::heartbeat(2, Some(id))).await;
        let logon = peer.read().await;
        assert_eq!(logon.msg_seq_num(), 1);
        assert_matches!(logon.try_as_admin(), Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true));
        assert_matches!(
            peer.events.recv().await.unwrap(),
            TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
        );
    }
    let count = if count_cap { 2 } else { 1 };
    for _ in 0..count {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
    }
    if !count_cap {
        peer.control.send(ControlMsg::Disconnect).await.unwrap();
    }
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(reason) if reason == SessionEndSnapshot {
            context: EndContext::Closing(if count_cap { SessionEndReason::SlowConsumer } else { SessionEndReason::ApplicationForcedDisconnect }),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: sent,
        }
    );
    let mut storage = peer.task.await.unwrap();
    let first = if sent { 2 } else { 3 };
    assert_eq!(storage.next_sender_msg_seq_num().get(), first + count);
    assert_eq!(
        storage.next_target_msg_seq_num().get(),
        if sent { 1 } else { 2 }
    );
    for seq in first..first + count {
        let order =
            Message::from_bytes(storage.fetch(nz_seq(seq), nz_seq(seq)).await.unwrap()).unwrap();
        assert_eq!(order.msg_seq_num(), seq);
        assert_matches!(&*order.body, Body::NewOrderSingle(_));
        assert_eq!(order.poss_dup_flag(), None);
    }
    let initial = Message::from_bytes(storage.fetch(nz_seq(1), nz_seq(1)).await.unwrap()).unwrap();
    assert_matches!(initial.try_as_admin(), Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == if sent { Some(true) } else { None });
    assert!(
        storage
            .fetch(nz_seq(first + count), nz_seq(first + count))
            .await
            .is_err()
    );
    assert!(peer.buffer.is_empty());
    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
    assert!(peer.events.try_recv().is_err());
}

#[rstest]
#[tokio::test(flavor = "local", start_paused = true)]
async fn eof_and_read_failure_after_reset_logon_preserve_unconfirmed_history(
    #[values(false, true)] fail_read: bool,
) {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let harness = build_harness_with_settings(settings);
    let (server, wire) = io::duplex(65536);
    let (reader, writer) = io::split(server);
    let (fault_reader, fault) = FaultReader::new(reader);
    let mut peer = running_reset_transport(harness, wire, fault_reader, writer).await;
    peer.sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    assert_eq!(peer.read().await.msg_seq_num(), 2);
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
    assert_eq!(peer.sender.backlog_len(), 0);
    if fail_read {
        fault.send(ErrorKind::ConnectionReset).unwrap();
    } else {
        peer.wire.shutdown().await.unwrap();
    }
    let expected = SessionEndSnapshot {
        context: EndContext::Reset,
        termination: if fail_read {
            TerminationSnapshot::IoError {
                operation: IoOperation::Read,
                kind: ErrorKind::ConnectionReset,
            }
        } else {
            TerminationSnapshot::PeerClose
        },
        reset_unconfirmed: true,
    };
    assert_matches!(peer.events.recv().await.unwrap(), TestEvent::SessionEnd(end) if end == expected);
    let mut storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
    assert_eq!(storage.next_target_msg_seq_num().get(), 1);
    assert_eq!(
        storage.fetch(nz_seq(1), nz_seq(1)).await,
        Ok(test_helpers::serialize_message(&logon).as_slice())
    );
    for seq in [2, 3] {
        assert!(storage.fetch(nz_seq(seq), nz_seq(seq)).await.is_err());
    }
    assert!(peer.buffer.is_empty());
    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
    assert!(peer.events.try_recv().is_err());
}

/// Holding application sends across the running-reset barrier and `ResetSent`
/// suspends `max_outbound_lag` and releases the staged order once the peer
/// acknowledges the reset.
#[tokio::test(flavor = "local", start_paused = true)]
async fn running_session_reset_holds_app_sends_until_ack() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.max_outbound_lag = Some(Duration::from_secs(1));
    let mut peer = running_reset_peer(settings).await;
    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let id = peer.probe().await;
    peer.sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    time::advance(Duration::from_secs(3)).await;
    task::yield_now().await;
    peer.assert_silent();
    assert!(!peer.task.is_finished());
    peer.send(&test_helpers::heartbeat(2, Some(id))).await;
    let logon = peer.read().await;
    assert_eq!(logon.msg_seq_num(), 1);
    assert_matches!(logon.try_as_admin(), Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true));
    time::advance(Duration::from_secs(2)).await;
    task::yield_now().await;
    peer.assert_silent();
    peer.send(&test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        0,
        Some(true),
        None,
    ))
    .await;
    let order = peer.read().await;
    assert_eq!(order.msg_seq_num(), 2);
    assert_matches!(&*order.body, Body::NewOrderSingle(_));
    peer.assert_silent();
    for expected in [MsgTypeBase::Heartbeat, MsgTypeBase::Logon] {
        assert_matches!(peer.events.recv().await.unwrap(), TestEvent::AdminMsgIn(kind) if kind == expected);
    }
    peer.control.send(ControlMsg::Disconnect).await.unwrap();
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    let mut storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 3);
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
    assert_eq!(
        storage.fetch(nz_seq(2), nz_seq(2)).await,
        Ok(test_helpers::serialize_message(&order).as_slice())
    );
    assert!(storage.fetch(nz_seq(3), nz_seq(3)).await.is_err());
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
    // ResendRequest(2..=4) is paused in on_admin_msg_in.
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
        // Logout drains after the active resend completes, with no reset probe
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
/// and any old-epoch `admin_output` reply before wiping storage and emitting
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

    peer.control
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    let id = peer.probe().await;

    // Peer parks TestRequest(34=4, "PEER-1"), opening gap 2..=3.
    peer.send(&test_helpers::test_request(4, fix_str!("PEER-1")))
        .await;
    let rr = peer.read().await;
    assert_eq!(rr.msg_seq_num(), 6);
    assert_matches!(
        rr.try_as_admin(),
        Some(AdminBase::ResendRequest(r)) if r.begin_seq_no == 2 && r.end_seq_no == 3
    );

    // In-sequence probe Heartbeat enters ProbeSatisfied while gap 3 stays open.
    peer.send(&test_helpers::heartbeat(2, Some(id))).await;
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    peer.assert_silent();

    // Closing gap 3 with a PossDup ResendRequest(34=3, 7=2, 16=4) must replay
    // 2..=4 from intact storage and answer parked TestRequest(4) before reset.
    let mut peer_rr = test_helpers::resend_request(3, 2, 4);
    peer_rr.set_poss_dup_flag(Some(true));
    peer_rr.set_orig_sending_time(Some(peer_rr.sending_time()));
    peer.send(&peer_rr).await;

    for seq in 2..=4 {
        let resent = peer.read().await;
        assert_eq!(resent.msg_seq_num(), seq);
        assert_eq!(resent.poss_dup_flag(), Some(true));
    }

    let old_hb = peer.read().await;
    assert_eq!(old_hb.msg_seq_num(), 7);
    assert_matches!(
        old_hb.try_as_admin(),
        Some(AdminBase::Heartbeat(h)) if h.test_req_id.as_deref() == Some(fix_str!("PEER-1"))
    );

    let logon = peer.read().await;
    assert_eq!(logon.msg_seq_num(), 1);
    assert_matches!(
        logon.try_as_admin(),
        Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true)
    );

    for expected in [MsgTypeBase::ResendRequest, MsgTypeBase::TestRequest] {
        assert_matches!(
            peer.events.recv().await.unwrap(),
            TestEvent::AdminMsgIn(kind) if kind == expected
        );
    }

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
