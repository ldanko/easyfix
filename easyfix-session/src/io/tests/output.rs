use std::{
    assert_matches,
    io::ErrorKind,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use easyfix_core::{base_messages::MsgTypeBase, basic_types::SeqNum, message::SessionMessage};
use tokio::{
    io::{self, AsyncWrite, BufWriter},
    time,
};

use super::{
    harness::{TestEvent, build_harness},
    wire::{build_peer_logon, read_lone_message, wire_bytes},
};
use crate::{
    application::{EndContext, SessionEndReason},
    engine::PendingOutput,
    io::{ControlMsg, OutputError, flush_output},
    test_helpers::{
        EngineBuilder, SessionEndSnapshot, TerminationSnapshot, commit_heartbeat, nz_seq,
        read_one_message,
    },
};

#[tokio::test]
async fn flush_empty_output_returns_false() {
    let (mut engine, mut storage) = EngineBuilder::new().build();
    let (mut writer, _reader) = io::duplex(1024);

    let result = flush_output(&mut writer, &mut storage, &mut engine).await;
    assert!(
        !result.expect("flush should succeed"),
        "no bytes should have been written"
    );
}

#[tokio::test]
async fn flush_stored_message() {
    let (mut engine, mut storage) = EngineBuilder::new().build();
    let expected_bytes = commit_heartbeat(&mut engine, &mut storage);

    let (mut writer, reader) = io::duplex(8192);

    let result = flush_output(&mut writer, &mut storage, &mut engine).await;
    assert!(
        result.expect("flush should succeed"),
        "bytes should have been written"
    );

    // Verify written bytes
    let buf = wire_bytes(writer, reader).await;
    assert_eq!(buf, expected_bytes);
}

#[tokio::test]
async fn flush_transient_message() {
    let (mut engine, mut storage) = EngineBuilder::new().build();

    let data = b"8=FIXT.1.1\x019=5\x0135=0\x0110=000\x01";
    engine.push_transient_bytes(data);

    let (mut writer, reader) = io::duplex(8192);

    let result = flush_output(&mut writer, &mut storage, &mut engine).await;
    assert!(
        result.expect("flush should succeed"),
        "bytes should have been written"
    );

    let buf = wire_bytes(writer, reader).await;
    assert_eq!(buf, data);
}

#[tokio::test]
async fn flush_coalesces_adjacent_transient_entries_and_preserves_interleaved_stored_order() {
    struct RecordingWriter {
        writes: Vec<Vec<u8>>,
    }

    impl AsyncWrite for RecordingWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.writes.push(buf.to_vec());
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let (mut engine, mut storage) = EngineBuilder::new().build();
    let first = b"8=FIXT.1.1\x019=5\x0135=0\x0110=001\x01";
    let second = b"8=FIXT.1.1\x019=5\x0135=0\x0110=002\x01";
    let third = b"8=FIXT.1.1\x019=5\x0135=0\x0110=003\x01";

    engine.push_transient_bytes(first);
    engine.push_transient_bytes(second);
    let stored = commit_heartbeat(&mut engine, &mut storage);
    engine.push_transient_bytes(third);

    let mut writer = RecordingWriter { writes: Vec::new() };
    let result = flush_output(&mut writer, &mut storage, &mut engine).await;
    assert!(result.expect("flush should succeed"));

    let mut coalesced = first.to_vec();
    coalesced.extend_from_slice(second);
    assert_eq!(writer.writes, vec![coalesced, stored, third.to_vec()]);
}

#[tokio::test]
async fn flush_multiple_pending_in_order() {
    let (mut engine, mut storage) = EngineBuilder::new().build();

    let bytes1 = commit_heartbeat(&mut engine, &mut storage);
    let bytes2 = commit_heartbeat(&mut engine, &mut storage);

    let (mut writer, reader) = io::duplex(16384);

    let result = flush_output(&mut writer, &mut storage, &mut engine).await;
    assert!(result.expect("flush should succeed"));

    let buf = wire_bytes(writer, reader).await;

    let mut expected = bytes1;
    expected.extend_from_slice(&bytes2);
    assert_eq!(buf, expected);
}

#[tokio::test]
async fn missing_stored_message_is_fatal_without_gap_fill() {
    let (mut engine, mut storage) = EngineBuilder::new().build();
    engine.push_pending(PendingOutput::Stored(nz_seq(SeqNum::MAX)));
    engine.push_pending(PendingOutput::Stored(nz_seq(1)));
    let (mut writer, reader) = io::duplex(1024);
    for _ in 0..2 {
        assert_matches!(
            flush_output(&mut writer, &mut storage, &mut engine).await,
            Err(OutputError::Fatal(_))
        );
    }
    assert_eq!(
        engine.session_end().map(SessionEndSnapshot::from),
        Some(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::StorageError),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    assert!(wire_bytes(writer, reader).await.is_empty());
}

#[tokio::test]
async fn flush_write_error_on_closed_writer() {
    let (mut engine, mut storage) = EngineBuilder::new().build();
    commit_heartbeat(&mut engine, &mut storage);

    // Create duplex and immediately drop the reader to close the pipe
    let (mut writer, reader) = io::duplex(64);
    drop(reader);

    let result = flush_output(&mut writer, &mut storage, &mut engine).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn flush_write_timeout_on_stalled_writer() {
    let (mut engine, mut storage) = EngineBuilder::new().build();

    // Use a very short write timeout so the test fails fast
    engine.session_settings_mut().write_timeout = Duration::from_millis(100);

    commit_heartbeat(&mut engine, &mut storage);

    // Create a duplex with a tiny buffer and never read from it,
    // so the write will stall
    let (mut writer, _reader) = io::duplex(1);

    // duplex(1) means 1 byte buffer - the message is much larger
    let result = flush_output(&mut writer, &mut storage, &mut engine).await;
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert_matches!(err, OutputError::Io(error) if error.kind() == ErrorKind::TimedOut);
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn buffered_writer_flushes_logon_heartbeat_and_logout_to_peer() {
    let harness = build_harness();
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let buffered_writer = BufWriter::with_capacity(8192, server_writer);
    let (task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, buffered_writer, build_peer_logon(1, 5));

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    let mut rbuf = Vec::new();
    let logon = time::timeout(
        Duration::from_secs(1),
        read_one_message(&mut client_io, &mut rbuf),
    )
    .await
    .expect("Logon must be flushed through BufWriter");
    assert_eq!(SessionMessage::msg_type(&*logon), MsgTypeBase::Logon);
    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::SessionReady);

    let hb = time::timeout(
        Duration::from_secs(6),
        read_one_message(&mut client_io, &mut rbuf),
    )
    .await
    .expect("Heartbeat must be flushed through BufWriter");
    assert_eq!(SessionMessage::msg_type(&*hb), MsgTypeBase::Heartbeat);

    control_tx
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: true,
        })
        .await
        .unwrap();
    let logout = time::timeout(Duration::from_secs(1), read_lone_message(&mut client_io))
        .await
        .expect("farewell Logout must be flushed before BufWriter is dropped");
    assert_eq!(SessionMessage::msg_type(&*logout), MsgTypeBase::Logout);

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    task.await.unwrap();
}
