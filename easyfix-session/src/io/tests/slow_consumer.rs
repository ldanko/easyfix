use std::{assert_matches, num::NonZeroUsize, time::Duration};

use easyfix_core::{
    base_messages::MsgTypeBase,
    basic_types::SeqNum,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::{Body, Message};
use tokio::{
    io::{self, AsyncWriteExt, DuplexStream},
    sync::mpsc,
    task::{JoinHandle, yield_now},
    time,
};

use super::{
    harness::{TestEvent, build_harness_with_settings},
    wire::{build_peer_logon, logon_handshake},
};
use crate::{
    application::{EndContext, SessionEndReason},
    io::{ControlMsg, sender::Sender},
    messages_storage::{InMemoryStorage, MessagesStorage},
    settings::SessionSettings,
    test_helpers::{
        self, SessionEndSnapshot, TerminationSnapshot, new_order_single_with_empty_header,
        read_one_message, serialize_message,
    },
};

fn is_new_order_single(msg: &Message) -> bool {
    matches!(&*msg.body, Body::NewOrderSingle(_))
}

struct InitiatorPeer {
    wire: DuplexStream,
    buf: Vec<u8>,
    sender: Sender<Message>,
    events_rx: mpsc::UnboundedReceiver<TestEvent>,
    control_tx: mpsc::Sender<ControlMsg>,
    task: JoinHandle<InMemoryStorage>,
}

async fn start_initiator(pipe_size: usize, settings: SessionSettings) -> InitiatorPeer {
    let harness = build_harness_with_settings(settings);
    let sender = harness.sender.clone();
    let (local_io, mut wire) = io::duplex(pipe_size);
    let (reader, writer) = io::split(local_io);
    let (task, mut events_rx, control_tx) = harness.spawn_initiator(reader, writer);

    let mut buf = Vec::new();
    let logon = read_one_message(&mut wire, &mut buf).await;
    assert_eq!(SessionMessage::msg_type(&*logon), MsgTypeBase::Logon);
    assert_eq!(logon.msg_seq_num(), 1);
    wire.write_all(&serialize_message(&build_peer_logon(1, 30)))
        .await
        .unwrap();

    // Initiator delivers AdminMsgIn(Logon), then SessionReady once Established.
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::SessionReady);

    InitiatorPeer {
        wire,
        buf,
        sender,
        events_rx,
        control_tx,
        task,
    }
}

/// `Sender::send` is synchronous and never blocks. Under write-side
/// backpressure from a tight duplex pipe, delivery order and sequence numbers
/// must stay intact with no `PossDupFlag`.
#[tokio::test(flavor = "local")]
async fn nonblocking_send_preserves_order_under_write_backpressure() {
    const N: SeqNum = 20;

    let mut peer = start_initiator(1024, test_helpers::default_session_settings()).await;

    for _ in 0..N {
        peer.sender
            .send(new_order_single_with_empty_header())
            .expect("sender.send");
    }
    assert_eq!(
        peer.sender.backlog_len(),
        N as usize,
        "send stages, nothing more"
    );

    // Let the session task fill the pipe and park on write backpressure.
    for _ in 0..(N as usize * 4) {
        yield_now().await;
    }
    assert!(
        peer.sender.backlog_len() > 0,
        "the write side must have parked before the burst drained"
    );

    for expected in 2..=(N + 1) {
        let msg = read_one_message(&mut peer.wire, &mut peer.buf).await;
        assert!(
            is_new_order_single(&msg),
            "seq {expected}: expected NewOrderSingle, got {}",
            SessionMessage::name(&*msg)
        );
        assert_eq!(msg.msg_seq_num(), expected);
        assert_ne!(
            msg.poss_dup_flag(),
            Some(true),
            "first-send message at seq {expected} must not have PossDupFlag=Y"
        );
    }

    peer.control_tx.send(ControlMsg::Disconnect).await.unwrap();
    assert_matches!(
        peer.events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    peer.task.await.unwrap();
}

/// Exceeding `max_outbound_queued_messages` evicts the session as a
/// `SlowConsumer` and archives the remaining staged backlog to storage.
#[tokio::test(flavor = "local")]
async fn count_cap_evicts_slow_consumer() {
    const CAP: usize = 3;
    const N: SeqNum = 20;

    let mut settings = test_helpers::default_session_settings();
    settings.max_outbound_queued_messages = Some(NonZeroUsize::new(CAP).unwrap());

    let mut peer = start_initiator(8192, settings).await;

    for _ in 0..N {
        peer.sender
            .send(new_order_single_with_empty_header())
            .expect("sender.send");
    }

    assert_matches!(
        peer.events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SlowConsumer),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let storage = peer.task.await.unwrap();
    assert_eq!(
        storage.next_sender_msg_seq_num().get(),
        N + 2,
        "all staged orders must be archived in storage before task exit"
    );
}

/// When the write side stalls and the oldest staged message ages past
/// `max_outbound_lag`, the next post-flush check evicts the session as a
/// `SlowConsumer`.
#[tokio::test(flavor = "local", start_paused = true)]
async fn lag_cap_evicts_slow_consumer() {
    const N: SeqNum = 50;

    let mut settings = test_helpers::default_session_settings();
    settings.max_outbound_lag = Some(Duration::from_millis(100));

    let mut peer = start_initiator(512, settings).await;

    for _ in 0..N {
        peer.sender
            .send(new_order_single_with_empty_header())
            .expect("sender.send");
    }

    // Session flushes until the 512-byte pipe fills and parks; then virtual
    // time advances past `max_outbound_lag`.
    time::sleep(Duration::from_millis(300)).await;

    // One read frees the pipe so the flush completes and the post-flush cap
    // check observes the over-aged head.
    let _ = read_one_message(&mut peer.wire, &mut peer.buf).await;

    assert_matches!(
        peer.events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SlowConsumer),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    peer.task.await.unwrap();
}

/// The lag cap must stay suspended while an active resend holds the app-drain
/// arm and for one grace window afterwards so a healthy peer is not evicted.
#[tokio::test(flavor = "local", start_paused = true)]
async fn lag_cap_suspended_during_resend_and_grace_window() {
    const M: SeqNum = 6;
    let lag = Duration::from_millis(200);

    let mut settings = test_helpers::default_session_settings();
    settings.max_outbound_lag = Some(lag);
    let harness = build_harness_with_settings(settings);
    let sender = harness.sender.clone();
    let (server_io, mut client_io) = io::duplex(512);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 30));

    logon_handshake(&mut client_io, &mut events_rx).await;

    let mut buf = Vec::new();
    for _ in 0..M {
        sender
            .send(new_order_single_with_empty_header())
            .expect("initial send");
    }
    for expected in 2..=(M + 1) {
        let msg = read_one_message(&mut client_io, &mut buf).await;
        assert_eq!(msg.msg_seq_num(), expected);
    }

    client_io
        .write_all(&serialize_message(&test_helpers::resend_request(
            2,
            2,
            M + 1,
        )))
        .await
        .unwrap();

    // First resent message confirms resend is active.
    let first_resend = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(first_resend.msg_seq_num(), 2);
    assert_eq!(first_resend.poss_dup_flag(), Some(true));

    // Stage one fresh message during the resend and age it past `max_outbound_lag`.
    sender
        .send(new_order_single_with_empty_header())
        .expect("stage during resend");
    time::sleep(Duration::from_millis(450)).await;

    for expected in 3..=(M + 1) {
        let msg = time::timeout(
            Duration::from_secs(5),
            read_one_message(&mut client_io, &mut buf),
        )
        .await
        .expect("resent message must arrive without SlowConsumer eviction");
        assert_eq!(msg.msg_seq_num(), expected);
        assert_eq!(msg.poss_dup_flag(), Some(true));
    }

    let fresh = time::timeout(
        Duration::from_secs(5),
        read_one_message(&mut client_io, &mut buf),
    )
    .await
    .expect("staged-during-resend message must survive the grace window");
    assert_eq!(fresh.msg_seq_num(), M + 2);
    assert_ne!(
        fresh.poss_dup_flag(),
        Some(true),
        "staged-during-resend message must go out as a first-send"
    );
    assert!(is_new_order_single(&fresh));

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::ResendRequest)
    );
    control_tx.send(ControlMsg::Disconnect).await.unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    session_task.await.unwrap();
}
