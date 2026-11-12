use std::{
    assert_matches,
    io::ErrorKind,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use easyfix_core::{
    base_messages::AdminBase,
    basic_types::{TimePrecision, UtcTimestamp},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;
use tokio::{
    io::{self, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time,
};

use super::{
    harness::{TestHandler, build_harness_with_storage},
    wire::{build_peer_logon, wire_bytes},
};
use crate::{
    application::{EndContext, IoOperation, SessionEndReason},
    initiator::SessionStart,
    io::{
        ControlMsg, SessionOpening, drain_and_flush_admin_output, drain_and_flush_app_sends,
        finalize_session, finish_staged_sends, flush_output, process_one_resend, sender,
        time::TimerBackend,
    },
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{
        self, EngineBuilder, FailingStorage, FailureTiming, SessionEndSnapshot, StorageOp,
        TerminationSnapshot, commit_heartbeat, nz_len, nz_seq,
    },
};

/// The end callback waits for the test to observe EOF. This catches transport
/// halves retained across an awaiting callback, as well as post-failure work.
#[rstest]
#[case::preloop_target(StorageOp::SetTarget, 1)]
#[case::preloop_sender(StorageOp::SetSender, 1)]
#[case::preloop_fetch(StorageOp::Fetch, 1)]
#[case::main_loop_store(StorageOp::Store, 3)]
#[case::main_loop_fetch(StorageOp::Fetch, 3)]
#[tokio::test(flavor = "local")]
async fn fatal_storage_failures_close_transport_sender_and_notify_once(
    #[case] op: StorageOp,
    #[case] nth: usize,
) {
    let mut storage = FailingStorage::new();
    storage.fail_on(op, nth, FailureTiming::Before);
    let storage_trace = storage.trace.clone();
    let mut harness = build_harness_with_storage(SessionSettings::default(), storage);
    let log = harness.handler.log();
    harness.handler.on_session_ready(|sender| {
        for _ in 0..4 {
            sender
                .send(test_helpers::new_order_single_with_empty_header())
                .unwrap();
        }
    });
    let release = harness.handler.gate_end();
    let live_sender = harness.sender.clone();
    let (server, mut peer) = io::duplex(65536);
    let (reader, writer) = io::split(server);
    let (task, _events, _control) = harness.spawn_acceptor(reader, writer, build_peer_logon(1, 30));

    let mut bytes = Vec::new();
    time::timeout(Duration::from_secs(2), peer.read_to_end(&mut bytes))
        .await
        .expect("transport must close before the end callback completes")
        .unwrap();
    assert!(storage_trace.borrow().failed, "{op:?} #{nth}");
    assert_eq!(live_sender.backlog_len(), 0);
    assert_matches!(
        live_sender.send(test_helpers::new_order_single_with_empty_header()),
        Err(sender::SendError::Closed(_))
    );
    assert_eq!(
        log.ended(),
        [SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::StorageError),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        }]
    );
    assert_eq!(log.output_errors(), 0);
    assert_eq!(log.app_out().len(), if nth == 3 { 2 } else { 0 });
    if op == StorageOp::SetSender && nth == 1 {
        assert_eq!(log.admin_out().len(), 1);
        assert!(bytes.is_empty());
    }
    assert!(
        !bytes.windows(6).any(|v| v == b"\x0135=4\x01"),
        "failure must not generate GapFill"
    );
    release.send(()).unwrap();
    let storage = time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(log.ended().len(), 1);
    assert_eq!(storage.trace.borrow().calls.last(), Some(&op));
}

#[tokio::test(flavor = "local")]
async fn producer_number_collision_preserves_original_and_ends_task() {
    let storage = FailingStorage::new();
    let mut harness = build_harness_with_storage(SessionSettings::default(), storage);
    let log = harness.handler.log();
    harness.handler.on_session_ready(|sender| {
        let mut collision = test_helpers::new_order_single_with_empty_header();
        collision.set_msg_seq_num(1);
        sender.send(collision).unwrap();
        sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
    });
    let release = harness.handler.gate_end();
    let live_sender = harness.sender.clone();
    let (server, mut peer) = io::duplex(65536);
    let (reader, writer) = io::split(server);
    let (task, _events, _control) = harness.spawn_acceptor(reader, writer, build_peer_logon(1, 30));

    let mut bytes = Vec::new();
    time::timeout(Duration::from_secs(2), peer.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    release.send(()).unwrap();
    let storage = task.await.unwrap();
    assert_eq!(storage.records.len(), 1);
    assert_eq!(storage.records[&nz_seq(1)], bytes);
    assert_eq!(storage.sender.get(), 2);
    assert_eq!(log.app_out().len(), 1);
    assert_eq!(log.output_errors(), 0);
    assert_eq!(
        log.ended(),
        [SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::StorageError),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        }]
    );
    assert_eq!(storage.trace.borrow().calls.last(), Some(&StorageOp::Store));
    assert_eq!(live_sender.backlog_len(), 0);
    assert_matches!(
        live_sender.send(test_helpers::new_order_single_with_empty_header()),
        Err(sender::SendError::Closed(_))
    );
}

#[rstest]
#[tokio::test]
async fn no_history_sends_admin_and_app_but_never_calls_message_storage(
    #[values(false, true)] manages_admin: bool,
) {
    let (mut engine, _) = EngineBuilder::new()
        .logged_on()
        .persist_messages(false)
        .build();
    engine.session_settings_mut().manages_admin_output = manages_admin;
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::Store, 1, FailureTiming::Before);
    let mut handler = TestHandler::standalone();
    let (mut writer, reader) = io::duplex(65536);
    engine.send_heartbeat(None);
    drain_and_flush_admin_output(&mut writer, &mut storage, &mut engine, &mut handler)
        .await
        .unwrap();
    let (tx, mut rx) = sender::channel(TimerBackend::Tokio);
    tx.send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    tx.send(test_helpers::heartbeat(0, None)).unwrap();
    drain_and_flush_app_sends(
        &mut writer,
        &mut storage,
        &mut engine,
        &mut handler,
        &mut rx,
    )
    .await
    .unwrap();
    let bytes = wire_bytes(writer, reader).await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(
        text.matches("\x0135=0\x01").count(),
        usize::from(!manages_admin) + 1
    );
    assert_eq!(text.matches("\x0135=D\x01").count(), 1);
    assert_eq!(handler.log().admin_out().len(), 2);
    assert_eq!(handler.log().app_out().len(), 1);
    assert_eq!(storage.sender.get(), 4);
    assert!(
        !storage
            .trace
            .borrow()
            .calls
            .iter()
            .any(|op| matches!(op, StorageOp::Store | StorageOp::Fetch))
    );
    assert!(storage.records.is_empty());
}

#[tokio::test]
async fn app_send_drain_reports_serialization_error_without_disconnecting() {
    let (mut engine, _) = EngineBuilder::new()
        .logged_on()
        .max_message_size(nz_len(64))
        .persist_messages(false)
        .build();
    let mut storage = FailingStorage::new();
    storage.max_message_size = 64;
    let mut handler = TestHandler::standalone();
    let (tx, mut rx) = sender::channel(TimerBackend::Tokio);
    tx.send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    let (mut writer, reader) = io::duplex(1024);
    assert!(
        !drain_and_flush_app_sends(
            &mut writer,
            &mut storage,
            &mut engine,
            &mut handler,
            &mut rx
        )
        .await
        .unwrap()
    );
    assert_eq!(handler.log().output_errors(), 1);
    assert_eq!(handler.log().app_out().len(), 1);
    assert_eq!(storage.sender.get(), 1);
    assert!(storage.records.is_empty());
    assert!(!engine.should_disconnect());
    assert!(wire_bytes(writer, reader).await.is_empty());
}

#[tokio::test]
async fn no_history_resend_ignores_even_existing_records_and_app_policy() {
    let (mut engine, _) = EngineBuilder::new()
        .logged_on()
        .persist_messages(false)
        .build();
    let mut storage = FailingStorage::new();
    storage.records.insert(
        nz_seq(1),
        b"invalid archive that must not be parsed".to_vec(),
    );
    storage.fail_on(StorageOp::Fetch, 1, FailureTiming::Before);
    let mut handler = TestHandler::standalone();
    let mut range = Some(1..=3);
    let (mut writer, reader) = io::duplex(65536);
    while process_one_resend(&mut range, &mut storage, &mut engine, &mut handler)
        .await
        .unwrap()
    {
        flush_output(&mut writer, &mut storage, &mut engine)
            .await
            .unwrap();
    }
    engine.flush_resend_gap().unwrap();
    flush_output(&mut writer, &mut storage, &mut engine)
        .await
        .unwrap();
    let bytes = wire_bytes(writer, reader).await;
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("\x0134=1\x01"));
    assert!(text.contains("\x0136=4\x01"));
    assert!(text.contains("\x01123=Y\x01"));
    assert_eq!(handler.log().gap_fill_calls(), 0);
    assert!(storage.trace.borrow().calls.is_empty());
}

#[tokio::test]
async fn finalization_without_history_releases_backlog_without_numbering_or_hooks() {
    let (mut engine, _) = EngineBuilder::new()
        .logged_on()
        .persist_messages(false)
        .build();
    let mut storage = FailingStorage::new();
    let mut handler = TestHandler::standalone();
    let (tx, mut rx) = sender::channel(TimerBackend::Tokio);
    for _ in 0..4 {
        tx.send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
    }
    finish_staged_sends(&mut engine, &mut storage, &mut handler, &mut rx);
    finalize_session(&mut engine, &mut handler).await;
    assert_eq!(tx.backlog_len(), 0);
    assert!(handler.log().app_out().is_empty());
    assert!(storage.trace.borrow().calls.is_empty());
    assert_matches!(
        tx.send(test_helpers::new_order_single_with_empty_header()),
        Err(sender::SendError::Closed(_))
    );
}

struct BrokenWriter;

impl AsyncWrite for BrokenWriter {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(ErrorKind::BrokenPipe.into()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Pending
    }
}

#[tokio::test(flavor = "local")]
async fn failure_during_final_drain_stops_and_closes_transport_before_callback() {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::Store, 4, FailureTiming::Before);
    let mut harness = build_harness_with_storage(SessionSettings::default(), storage);
    let log = harness.handler.log();
    let release = harness.handler.gate_end();
    for _ in 0..5 {
        harness
            .sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
    }
    let live_sender = harness.sender.clone();
    let (server, mut peer) = io::duplex(65536);
    // InputStream owns the whole duplex transport: dropping it is
    // necessary to let the peer see EOF, regardless of writer behavior.
    let (task, _events, _control) = harness.spawn_initiator(server, BrokenWriter);

    let mut bytes = Vec::new();
    time::timeout(Duration::from_secs(2), peer.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert!(bytes.is_empty());
    assert_eq!(
        log.ended(),
        [SessionEndSnapshot {
            context: EndContext::Logon,
            termination: TerminationSnapshot::IoError {
                operation: IoOperation::Write,
                kind: ErrorKind::BrokenPipe
            },
            reset_unconfirmed: false
        }]
    );
    assert_eq!(live_sender.backlog_len(), 0);
    assert_matches!(
        live_sender.send(test_helpers::new_order_single_with_empty_header()),
        Err(sender::SendError::Closed(_))
    );
    release.send(()).unwrap();
    let storage = task.await.unwrap();
    assert!(storage.trace.borrow().failed);
    assert_eq!(storage.trace.borrow().calls.last(), Some(&StorageOp::Store));
    assert_eq!(storage.records.len(), 3);
    assert_eq!(log.app_out().len(), 3);
    assert_eq!(log.ended().len(), 1);
}

#[tokio::test]
async fn first_transmission_borrows_committed_chunk_across_delayed_writes() {
    let (mut engine, _) = EngineBuilder::new().build();
    let mut storage = FailingStorage::new();
    let expected = commit_heartbeat(&mut engine, &mut storage);
    let pointer = storage.records[&nz_seq(1)].as_ptr() as usize;
    struct SlowWriter {
        pointer: usize,
        bytes: Vec<u8>,
        stalled: bool,
    }
    impl AsyncWrite for SlowWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            assert_eq!(buf.as_ptr() as usize, self.pointer + self.bytes.len());
            if !self.stalled {
                self.stalled = true;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.stalled = false;
            self.bytes.push(buf[0]);
            Poll::Ready(Ok(1))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
    let mut writer = SlowWriter {
        pointer,
        bytes: Vec::new(),
        stalled: false,
    };
    assert!(
        flush_output(&mut writer, &mut storage, &mut engine)
            .await
            .unwrap()
    );
    assert_eq!(writer.bytes, expected);
    assert_eq!(storage.records[&nz_seq(1)], expected);
    assert_eq!(storage.trace.borrow().serialized, 1);
}

#[tokio::test]
async fn gap_fill_policy_and_retransmission_preserve_original_record() {
    let (mut engine, _) = EngineBuilder::new().logged_on().build();
    let mut storage = FailingStorage::new();
    let mut original = test_helpers::new_order_single_with_empty_header();
    let original_time = UtcTimestamp::unix_epoch(TimePrecision::Millis);
    original.set_sending_time(original_time);
    assert!(
        engine
            .prepare_user_send(original, &mut storage, &mut test_helpers::StubHandler)
            .unwrap()
    );
    let original_bytes = storage.records[&nz_seq(1)].clone();
    let (mut writer, reader) = io::duplex(65536);
    flush_output(&mut writer, &mut storage, &mut engine)
        .await
        .unwrap();
    assert_eq!(wire_bytes(writer, reader).await, original_bytes);

    let mut handler = TestHandler::standalone();
    for gap_fill in [true, false] {
        handler.should_gap_fill(move |_| gap_fill);
        let mut range = Some(1..=1);
        let (mut writer, reader) = io::duplex(65536);
        assert!(
            process_one_resend(&mut range, &mut storage, &mut engine, &mut handler)
                .await
                .unwrap()
        );
        engine.flush_resend_gap().unwrap();
        flush_output(&mut writer, &mut storage, &mut engine)
            .await
            .unwrap();
        let bytes = wire_bytes(writer, reader).await;
        let msg = Message::from_bytes(&bytes).unwrap();
        if gap_fill {
            assert_matches!(msg.try_as_admin(), Some(AdminBase::SequenceReset(reset)) if reset.gap_fill_flag == Some(true));
        } else {
            assert_eq!(msg.poss_dup_flag(), Some(true));
            assert_eq!(msg.orig_sending_time(), Some(original_time));
            assert!(msg.sending_time() > original_time);
        }
        assert_eq!(
            storage.fetch(nz_seq(1), nz_seq(1)).await.unwrap(),
            original_bytes
        );
    }
    assert_eq!(storage.trace.borrow().serialized, 1);
    assert_eq!(handler.log().gap_fill_calls(), 2);
}

#[tokio::test(flavor = "local")]
async fn no_history_logon_recovery_resend_request_and_reconnect_keep_counters() {
    time::timeout(Duration::from_secs(3), async {
        let mut storage = FailingStorage::new();
        storage.sender = nz_seq(5);
        storage
            .records
            .insert(nz_seq(2), b"old bytes must be ignored".to_vec());
        storage.fail_on(StorageOp::Fetch, 1, FailureTiming::Before);
        for connection in 0..2 {
            let settings = SessionSettings {
                persist_messages: false,
                enable_next_expected_msg_seq_num: true,
                ..Default::default()
            };
            let harness = build_harness_with_storage(settings, storage);
            let log = harness.handler.log();
            let live_sender = harness.sender.clone();
            let (server, mut peer) = io::duplex(65536);
            let (reader, writer) = io::split(server);
            let logon = test_helpers::logon_with_options(
                if connection == 0 { 1 } else { 3 },
                fix_str!("TARGET"),
                fix_str!("SENDER"),
                30,
                None,
                Some(if connection == 0 { 2 } else { 6 }),
            );
            let (task, _events, control) = harness.spawn_acceptor(reader, writer, logon);
            let mut buffer = Vec::new();
            let response = test_helpers::read_one_message(&mut peer, &mut buffer).await;
            assert_eq!(response.msg_seq_num(), 5 + connection);
            assert_matches!(response.try_as_admin(), Some(AdminBase::Logon(_)));
            if connection == 0 {
                let gap = test_helpers::read_one_message(&mut peer, &mut buffer).await;
                assert_eq!(gap.msg_seq_num(), 2);
                assert_matches!(gap.try_as_admin(), Some(AdminBase::SequenceReset(reset)) if reset.gap_fill_flag == Some(true) && reset.new_seq_no == 5);
                peer.write_all(&test_helpers::serialize_message(
                    &test_helpers::resend_request(2, 1, 5),
                ))
                .await
                .unwrap();
                let gap = test_helpers::read_one_message(&mut peer, &mut buffer).await;
                assert_eq!(gap.msg_seq_num(), 1);
                assert_matches!(gap.try_as_admin(), Some(AdminBase::SequenceReset(reset)) if reset.gap_fill_flag == Some(true) && reset.new_seq_no == 6);
            }
            control.send(ControlMsg::Disconnect).await.unwrap();
            storage = task.await.unwrap();
            assert_eq!(
                log.ended(),
                [SessionEndSnapshot {
                    context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
                    termination: TerminationSnapshot::LocalClose,
                    reset_unconfirmed: false
                }]
            );
            assert_eq!(log.gap_fill_calls(), 0);
            assert_eq!(live_sender.backlog_len(), 0);
            assert_eq!(storage.sender.get(), 6 + connection);
            assert_eq!(storage.target.get(), 3 + connection);
            assert!(!storage.trace.borrow().calls.iter().any(|op| matches!(
                op,
                StorageOp::Store | StorageOp::Fetch | StorageOp::Reset
            )));
        }
        assert_eq!(storage.records[&nz_seq(2)], b"old bytes must be ignored");
    })
    .await
    .expect("both connections finish without recovery timeout");
}

#[rstest]
#[tokio::test(flavor = "local")]
async fn failures_after_incoming_callback_and_during_replay_stop_live_tasks(
    #[values(false, true)] replay: bool,
) {
    let mut storage = FailingStorage::new();
    storage.fail_on(
        if replay {
            StorageOp::Fetch
        } else {
            StorageOp::SetTarget
        },
        if replay { 5 } else { 2 },
        FailureTiming::After,
    );
    let mut harness = build_harness_with_storage(SessionSettings::default(), storage);
    let log = harness.handler.log();
    if replay {
        harness.handler.on_session_ready(|sender| {
            for _ in 0..2 {
                sender
                    .send(test_helpers::new_order_single_with_empty_header())
                    .unwrap();
            }
        });
    }
    let release = harness.handler.gate_end();
    let live_sender = harness.sender.clone();
    let (server, mut peer) = io::duplex(65536);
    let (reader, writer) = io::split(server);
    let (task, _events, _control) = harness.spawn_acceptor(reader, writer, build_peer_logon(1, 30));

    let mut buffer = Vec::new();
    for expected in 1..=if replay { 3 } else { 1 } {
        let msg = time::timeout(
            Duration::from_secs(2),
            test_helpers::read_one_message(&mut peer, &mut buffer),
        )
        .await
        .unwrap();
        assert_eq!(msg.msg_seq_num(), expected);
    }
    let input = if replay {
        test_helpers::resend_request(2, 2, 3)
    } else {
        test_helpers::new_order_single(2)
    };
    peer.write_all(&test_helpers::serialize_message(&input))
        .await
        .unwrap();
    time::timeout(Duration::from_secs(2), peer.read_to_end(&mut buffer))
        .await
        .unwrap()
        .unwrap();
    if replay {
        let resent = Message::from_bytes(&buffer).unwrap();
        assert_eq!(resent.msg_seq_num(), 2);
        assert_eq!(resent.poss_dup_flag(), Some(true));
    } else {
        assert!(buffer.is_empty());
        assert_eq!(log.app_in(), 1);
    }
    assert_eq!(
        log.ended(),
        [SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::StorageError),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        }]
    );
    assert_eq!(live_sender.backlog_len(), 0);
    assert_matches!(
        live_sender.send(test_helpers::new_order_single_with_empty_header()),
        Err(sender::SendError::Closed(_))
    );
    release.send(()).unwrap();
    let storage = task.await.unwrap();
    assert!(storage.trace.borrow().failed);
    assert_eq!(log.ended().len(), 1);
}

#[rstest]
#[case::peer_reset(true, StorageOp::Reset)]
#[case::local_reset_store(false, StorageOp::Store)]
#[tokio::test(flavor = "local")]
async fn reset_storage_failures_finalize_even_with_unconfirmed_local_reset(
    #[case] peer_reset: bool,
    #[case] fail_op: StorageOp,
) {
    let mut storage = FailingStorage::new();
    storage.sender = nz_seq(20);
    storage.target = nz_seq(30);
    storage.fail_on(fail_op, 1, FailureTiming::Before);
    let mut harness = build_harness_with_storage(
        SessionSettings {
            accept_reset_on_connect: true,
            ..Default::default()
        },
        storage,
    );
    let log = harness.handler.log();
    let release = harness.handler.gate_end();
    harness
        .sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    let live_sender = harness.sender.clone();
    let (server, mut peer) = io::duplex(65536);
    let (reader, writer) = io::split(server);
    let opening = if peer_reset {
        SessionOpening::FirstMessage(Ok(test_helpers::logon_with_options(
            1,
            fix_str!("TARGET"),
            fix_str!("SENDER"),
            30,
            Some(true),
            None,
        )))
    } else {
        SessionOpening::SendLogon(SessionStart::Reset)
    };
    let (task, _events, _control) = harness.spawn(opening, reader, writer);

    let mut bytes = Vec::new();
    time::timeout(Duration::from_secs(2), peer.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    assert!(bytes.is_empty());
    let expected = SessionEndSnapshot {
        reset_unconfirmed: !peer_reset && fail_op == StorageOp::Store,
        ..SessionEndSnapshot::closing(SessionEndReason::StorageError)
    };
    assert_eq!(log.ended(), [expected]);
    assert_eq!(live_sender.backlog_len(), 0);
    assert_matches!(
        live_sender.send(test_helpers::new_order_single_with_empty_header()),
        Err(sender::SendError::Closed(_))
    );
    release.send(()).unwrap();
    let storage = task.await.unwrap();
    assert!(storage.trace.borrow().failed);
    assert_eq!(storage.trace.borrow().calls.last(), Some(&fail_op));
    assert_eq!(log.ended().len(), 1);
}
