use std::{assert_matches, time::Duration};

use easyfix_core::{base_messages::MsgTypeBase, basic_types::SeqNum, message::SessionMessage};
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt, DuplexStream},
    sync::mpsc::{self, error::TryRecvError},
    task::JoinHandle,
    time,
};

use super::{
    harness::{TestEvent, build_harness},
    wire::{build_peer_logon, logon_handshake},
};
use crate::{
    application::{EndContext, SessionEndReason},
    io::ControlMsg,
    messages_storage::{InMemoryStorage, MessagesStorage},
    test_helpers::{self, SessionEndSnapshot, TerminationSnapshot, nz_seq, read_one_message},
};

/// Spawn an acceptor with its counters seeded at `sender_seq` /
/// `target_seq`, fed a peer Logon numbered `logon_seq`.
#[track_caller]
fn spawn_acceptor_at(
    sender_seq: SeqNum,
    target_seq: SeqNum,
    logon_seq: SeqNum,
) -> (
    JoinHandle<InMemoryStorage>,
    mpsc::UnboundedReceiver<TestEvent>,
    mpsc::Sender<ControlMsg>,
    DuplexStream,
) {
    let mut harness = build_harness();
    harness
        .storage
        .set_next_sender_msg_seq_num(nz_seq(sender_seq))
        .unwrap();
    harness
        .storage
        .set_next_target_msg_seq_num(nz_seq(target_seq))
        .unwrap();
    let (server_io, client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, events_rx, control_tx) = harness.spawn_acceptor(
        server_reader,
        server_writer,
        build_peer_logon(logon_seq, 30),
    );
    (session_task, events_rx, control_tx, client_io)
}

async fn expect_session_end(
    events_rx: &mut mpsc::UnboundedReceiver<TestEvent>,
    reason: SessionEndSnapshot,
) {
    let end = time::timeout(Duration::from_secs(5), events_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("session must end with {reason:?}"))
        .unwrap();
    assert_matches!(
        end,
        TestEvent::SessionEnd(r) if r == reason,
        "expected SessionEnd({reason:?})"
    );
}

/// A message parked in the out-of-order queue advances the counter through
/// the queued-drain path; hitting the ceiling there must exit the loop.
#[tokio::test(flavor = "local")]
async fn queued_message_closing_incoming_numbering_ends_the_session() {
    let (session_task, mut events_rx, _control_tx, mut client_io) =
        spawn_acceptor_at(1, SeqNum::MAX - 2, SeqNum::MAX - 1);

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    let mut buf = Vec::new();
    let ack = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(SessionMessage::msg_type(&*ack), MsgTypeBase::Logon);
    let resend_request = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(
        SessionMessage::msg_type(&*resend_request),
        MsgTypeBase::ResendRequest
    );
    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::SessionReady);

    // Fill the gap so the counter lands on MAX - 1, where the queued
    // Logon is waiting: draining it exhausts the numbering.
    let gap_fill = test_helpers::sequence_reset_bytes(SeqNum::MAX - 2, SeqNum::MAX - 1, true);
    client_io.write_all(&gap_fill).await.unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::SequenceReset)
    );

    expect_session_end(
        &mut events_rx,
        SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SeqNumExhausted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        },
    )
    .await;
    session_task.await.unwrap();
}

/// Applying `NewSeqNo = MAX` ends the session in the terminating iteration
/// before the queued-message drain can dispatch newly reachable input.
#[tokio::test(flavor = "local")]
async fn sequence_reset_to_max_logs_out_without_dispatching_queued_input() {
    let (session_task, mut events_rx, _control_tx, mut client_io) = spawn_acceptor_at(1, 1, 1);
    logon_handshake(&mut client_io, &mut events_rx).await;

    client_io
        .write_all(&test_helpers::heartbeat_bytes(SeqNum::MAX))
        .await
        .unwrap();
    let mut buf = Vec::new();
    let resend_request = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(
        SessionMessage::msg_type(&*resend_request),
        MsgTypeBase::ResendRequest
    );
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Empty));

    client_io
        .write_all(&test_helpers::sequence_reset_bytes(2, SeqNum::MAX, true))
        .await
        .unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::SequenceReset)
    );

    let logout = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(SessionMessage::msg_type(&*logout), MsgTypeBase::Logout);
    expect_session_end(
        &mut events_rx,
        SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SeqNumExhausted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        },
    )
    .await;
    session_task.await.unwrap();
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));

    let mut rest = Vec::new();
    client_io.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "nothing may follow the Logout: {rest:?}");
}

/// An initiator whose outgoing numbering is already exhausted cannot stamp its
/// opening `Logon<A>`, so it ends before `on_session_ready` with an empty wire.
#[tokio::test(flavor = "local")]
async fn initiator_with_exhausted_outgoing_numbering_never_announces_the_session() {
    let mut harness = build_harness();
    harness
        .storage
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_initiator(server_reader, server_writer);

    expect_session_end(
        &mut events_rx,
        SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SeqNumExhausted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        },
    )
    .await;

    let mut buf = Vec::new();
    client_io.read_to_end(&mut buf).await.unwrap();
    assert!(buf.is_empty(), "no Logon may reach the wire: {buf:?}");

    session_task.await.unwrap();
}
