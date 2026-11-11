use std::{assert_matches, borrow::Cow, cell::Cell, rc::Rc, str::from_utf8, thread, time::Duration};

use chrono::Utc;
use easyfix_core::{
    base_messages::MsgTypeBase,
    basic_types::FixString,
    message::{HeaderAccess, SessionMessage},
    serializer::SerializeError,
};
use easyfix_test_messages::Message;
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    task,
};

use super::{
    harness::{AdminGate, TestEvent, build_harness, build_harness_with_settings},
    wire::{build_peer_logon, logon_handshake, read_lone_message, wire_bytes},
};
use crate::{
    application::{EndContext, InputAction, SessionEnd, SessionEndReason, SessionHandler},
    io::{
        ControlMsg, InputStream, SessionOpening, drain_and_flush_admin_output,
        drain_and_flush_app_sends, finish_staged_sends, sender, session_loop, time::TimerBackend,
    },
    messages_storage::MessagesStorage,
    session_id::SessionId,
    test_helpers,
    test_helpers::{
        DEFAULT_MAX_MESSAGE_SIZE, DEFAULT_MAX_MESSAGE_SIZE_BYTES, EngineBuilder,
        SerializeErrorSnapshot, SessionEndSnapshot, TerminationSnapshot, nz_seq,
    },
};

/// With history disabled every commit must be flushed before the next
/// serialization reuses scratch.
#[tokio::test]
async fn drain_and_flush_admin_preserves_batch_without_history() {
    let (mut engine, mut storage) = EngineBuilder::new()
        .logged_on()
        .persist_messages(false)
        .build();
    let mut handler = test_helpers::StubHandler;

    // Two admin messages queued before any flush. Two heartbeats are a
    // minimal stand-in for the acceptor Logon-ack + ResendRequest pair.
    engine.send_heartbeat(None);
    engine.send_heartbeat(None);

    let (mut writer, reader) = io::duplex(16384);
    let written =
        drain_and_flush_admin_output(&mut writer, &mut storage, &mut engine, &mut handler)
            .await
            .expect("drain+flush should succeed");
    assert!(written, "bytes should have been written");

    let wire = wire_bytes(writer, reader).await;
    let wire_str = from_utf8(&wire).expect("wire is ASCII");

    // No admin commit may be replaced by a SequenceReset (MsgType=4) on the
    // live path; both heartbeats (MsgType=0) must reach the wire at seq 1
    // and seq 2.
    assert!(
        !wire_str.contains("\x0135=4\x01"),
        "no admin commit may be replaced by a live SequenceReset gap-fill: {wire_str:?}"
    );
    assert_eq!(
        wire_str.matches("\x0135=0\x01").count(),
        2,
        "both batched heartbeats must reach the wire intact: {wire_str:?}"
    );
    // The invariant under test is an ordering one - each commit written before
    // the next is made - so assert the offsets, not mere presence.
    let seq_1 = wire_str
        .find("\x0134=1\x01")
        .expect("heartbeat for seq 1 must be present: {wire_str:?}");
    let seq_2 = wire_str
        .find("\x0134=2\x01")
        .expect("heartbeat for seq 2 must be present: {wire_str:?}");
    assert!(
        seq_1 < seq_2,
        "heartbeats must reach the wire in seq num order: {wire_str:?}"
    );
}

/// A batch of staged application messages must also preserve scratch until
/// each first transmission completes.
#[tokio::test]
async fn drain_and_flush_app_sends_preserves_batch_without_history() {
    let (mut engine, mut storage) = EngineBuilder::new()
        .logged_on()
        .persist_messages(false)
        .build();
    let mut handler = test_helpers::StubHandler;

    let (tx, mut app_rx) = sender::channel::<Message>(TimerBackend::Tokio);
    tx.send(test_helpers::new_order_single_with_empty_header())
        .expect("send first");
    tx.send(test_helpers::new_order_single_with_empty_header())
        .expect("send second");

    let (mut writer, reader) = io::duplex(16384);
    let written = drain_and_flush_app_sends(
        &mut writer,
        &mut storage,
        &mut engine,
        &mut handler,
        &mut app_rx,
    )
    .await
    .expect("drain+flush should succeed");
    assert!(written, "bytes should have been written");

    let wire = wire_bytes(writer, reader).await;
    let wire_str = from_utf8(&wire).expect("wire is ASCII");

    assert!(
        !wire_str.contains("\x0135=4\x01"),
        "no app commit may be replaced by a live SequenceReset gap-fill: {wire_str:?}"
    );
    assert_eq!(
        wire_str.matches("\x0135=D\x01").count(),
        2,
        "both staged messages must reach the wire intact: {wire_str:?}"
    );
    // Ordering, not presence: the drain's contract is that each commit is
    // written before the next is made.
    let seq_1 = wire_str
        .find("\x0134=1\x01")
        .expect("staged message at seq 1 must be present: {wire_str:?}");
    let seq_2 = wire_str
        .find("\x0134=2\x01")
        .expect("staged message at seq 2 must be present: {wire_str:?}");
    assert!(
        seq_1 < seq_2,
        "staged messages must reach the wire in seq num order: {wire_str:?}"
    );
}

/// Application that stages one more message every time it sees one going out.
/// Stands in for a producer task scheduled at one of the drain's `.await`
/// points - the drain flushes per commit, so on the single-threaded runtime a
/// producer really does get to run between iterations.
struct RestagingHandler {
    tx: sender::Sender<Message>,
}

#[derive(Default)]
struct InvalidLogoutHandler {
    errors: usize,
}

impl SessionHandler<Message> for InvalidLogoutHandler {
    fn on_output_error(&mut self, _: Box<Message>, _: &SerializeError) {
        self.errors += 1;
    }

    async fn on_session_ready(&mut self, _: &SessionId, _: sender::Sender<Message>) {}

    async fn on_session_end(&mut self, _: &SessionId, _: SessionEnd) {}

    async fn on_app_msg_in(&mut self, _: Box<Message>) -> InputAction {
        InputAction::Accept
    }

    fn on_admin_msg_out(&mut self, msg: &mut Message) {
        msg.header.sender_comp_id = Default::default();
    }
}

#[tokio::test]
async fn failed_logout_serialization_ends_without_waiting_for_an_impossible_ack() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    engine.on_control_logout(None, None, false);
    let mut handler = InvalidLogoutHandler::default();
    let (mut writer, reader) = io::duplex(16384);

    assert!(
        !drain_and_flush_admin_output(&mut writer, &mut storage, &mut engine, &mut handler)
            .await
            .expect("serialization failure is reported to the application")
    );
    assert_eq!(handler.errors, 1);
    assert!(engine.should_disconnect());
    assert!(engine.logout_deadline().is_none());
    assert!(wire_bytes(writer, reader).await.is_empty());
}

impl SessionHandler<Message> for RestagingHandler {
    fn on_output_error(&mut self, _msg: Box<Message>, _error: &SerializeError) {}

    async fn on_session_ready(&mut self, _: &SessionId, _: sender::Sender<Message>) {}

    async fn on_session_end(&mut self, _: &SessionId, _: SessionEnd) {}

    async fn on_app_msg_in(&mut self, _: Box<Message>) -> InputAction {
        InputAction::Accept
    }

    fn on_app_msg_out(&mut self, _: &mut Message) {
        self.tx
            .send(test_helpers::new_order_single_with_empty_header())
            .expect("restage should succeed");
    }
}

/// The drain stops at the backlog it entered with. It is used on a terminating
/// iteration, so an unbounded `while let Some(_) = try_recv()` would let a
/// producer that keeps enqueueing extend it forever and the session would never
/// reach its `break` - the same window `finalize_session` keeps shut by staying
/// synchronous.
#[tokio::test]
async fn drain_and_flush_app_sends_stops_at_the_backlog_it_entered_with() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();

    let (tx, mut app_rx) = sender::channel::<Message>(TimerBackend::Tokio);
    let mut handler = RestagingHandler { tx: tx.clone() };

    tx.send(test_helpers::new_order_single_with_empty_header())
        .expect("send first");
    tx.send(test_helpers::new_order_single_with_empty_header())
        .expect("send second");

    let (mut writer, reader) = io::duplex(16384);
    drain_and_flush_app_sends(
        &mut writer,
        &mut storage,
        &mut engine,
        &mut handler,
        &mut app_rx,
    )
    .await
    .expect("drain+flush should succeed");

    assert_eq!(
        app_rx.len(),
        2,
        "the two messages staged during the drain must be left for `finalize_session`"
    );

    let wire = wire_bytes(writer, reader).await;
    let wire_str = from_utf8(&wire).expect("wire is ASCII");

    assert_eq!(
        wire_str.matches("\x0135=D\x01").count(),
        2,
        "only the backlog present on entry may reach the wire: {wire_str:?}"
    );
}

/// `SendingTime(52)` is the time of transmission, not of staging (Test
/// Cases Scenario 16, the note under both rows). The runtime is
/// single-threaded, so a blocking sleep between `send` and the read keeps
/// the session task off the CPU for exactly that long - the stamp on the
/// wire must postdate the staging by at least that much.
#[tokio::test(flavor = "local")]
async fn sending_time_is_stamped_at_transmission_not_at_staging() {
    let harness = build_harness();
    let sender = harness.sender.clone();
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let first_msg = build_peer_logon(1, 30);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, first_msg);

    logon_handshake(&mut client_io, &mut events_rx).await;

    let staged_at = Utc::now();
    sender
        .send(test_helpers::new_order_single_with_empty_header())
        .expect("stage");
    thread::sleep(Duration::from_millis(200));

    let order = read_lone_message(&mut client_io).await;
    assert_eq!(order.msg_seq_num(), 2);
    let held = order.sending_time().timestamp() - staged_at;
    assert!(
        held.num_milliseconds() >= 190,
        "SendingTime must be stamped at transmission, {held} after staging"
    );

    control_tx.send(ControlMsg::Disconnect).await.unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    session_task.await.unwrap();
}

/// If a `Logout<5>` fails serialization, any admin messages queued behind it
/// must be dropped rather than stamped under the rolled-back sequence number.
#[tokio::test]
async fn logout_serialize_error_drops_remaining_admin_output() {
    struct CorruptLogoutHandler {
        output_errors: usize,
    }

    impl SessionHandler<Message> for CorruptLogoutHandler {
        async fn on_session_ready(&mut self, _: &SessionId, _: sender::Sender<Message>) {}
        async fn on_session_end(&mut self, _: &SessionId, _: SessionEnd) {}
        async fn on_app_msg_in(&mut self, _: Box<Message>) -> InputAction {
            InputAction::Accept
        }
        fn on_admin_msg_out(&mut self, msg: &mut Message) {
            if SessionMessage::msg_type(&*msg) == MsgTypeBase::Logout {
                msg.header.sender_comp_id = Default::default();
            }
        }
        fn on_output_error(&mut self, _: Box<Message>, _: &SerializeError) {
            self.output_errors += 1;
        }
    }

    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    engine.on_control_logout(None, None, false);
    // Simulate a second admin message queued behind Logout (e.g. a ResendRequest
    // from request_next_queued_gap).
    engine.send_heartbeat(None);

    let mut handler = CorruptLogoutHandler { output_errors: 0 };
    let (mut writer, reader) = io::duplex(8192);
    let written =
        drain_and_flush_admin_output(&mut writer, &mut storage, &mut engine, &mut handler)
            .await
            .expect("SerializeError ends the session without returning OutputError");
    assert!(!written);
    assert_eq!(handler.output_errors, 1);
    assert!(!engine.has_admin_output());
    assert_eq!(storage.next_sender_msg_seq_num().get(), 1);
    assert!(engine.allows_final_archive());
    assert_eq!(
        engine.session_end().map(SessionEndSnapshot::from),
        Some(SessionEndSnapshot {
            context: EndContext::LocalLogout,
            termination: TerminationSnapshot::SerializeError(SerializeErrorSnapshot::EmptyValue),
            reset_unconfirmed: false,
        })
    );
    assert!(wire_bytes(writer, reader).await.is_empty());
}

/// A `Logout<5>` serialization failure in `LogoutSent` must close the
/// transport without draining staged application sends onto the wire, while
/// still archiving them in storage for later recovery.
#[tokio::test(flavor = "local")]
async fn logout_serialize_error_in_logout_sent_archives_staged_app_without_sending() {
    let mut harness = build_harness();
    let (entered_tx, mut entered_rx) = mpsc::unbounded_channel();
    let (action_tx, action_rx) = mpsc::unbounded_channel();
    harness.handler.admin_gate = Some(AdminGate {
        kind: MsgTypeBase::Heartbeat,
        skip: 0,
        entered: entered_tx,
        action: action_rx,
    });
    let sender = harness.sender.clone();
    let mut events_rx = harness.events_rx;
    let _control_tx = harness.control_tx;

    let (server_io, mut client_io) = io::duplex(16384);
    let (server_reader, server_writer) = io::split(server_io);
    let first_msg = build_peer_logon(1, 30);
    let session_task = task::spawn_local(async move {
        let input = InputStream::new(server_reader, DEFAULT_MAX_MESSAGE_SIZE);
        let mut storage = harness.storage;
        session_loop(
            SessionOpening::FirstMessage(Ok(first_msg)),
            input,
            server_writer,
            harness.engine,
            &mut storage,
            harness.handler,
            harness.sender,
            harness.app_rx,
            harness.control_rx,
        )
        .await;
        storage
    });

    logon_handshake(&mut client_io, &mut events_rx).await;

    let hb_bytes = test_helpers::serialize_message(&test_helpers::heartbeat(2, None));
    client_io.write_all(&hb_bytes).await.unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    entered_rx.recv().await.unwrap();

    sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    let oversized_text = FixString::from_ascii_lossy(vec![b'x'; DEFAULT_MAX_MESSAGE_SIZE_BYTES]);
    action_tx
        .send(InputAction::Logout {
            session_status: None,
            text: Some(Cow::Owned(oversized_text)),
            disconnect: false,
        })
        .unwrap();

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::LocalLogout,
            termination: TerminationSnapshot::SerializeError(
                SerializeErrorSnapshot::MaxMessageSizeExceeded
            ),
            reset_unconfirmed: false,
        })
    );
    let mut storage = session_task.await.unwrap();

    let mut trailing = Vec::new();
    client_io.read_to_end(&mut trailing).await.unwrap();
    assert!(
        trailing.is_empty(),
        "neither the failed Logout nor staged app sends may reach the wire: {:?}",
        String::from_utf8_lossy(&trailing)
    );
    assert_eq!(storage.next_sender_msg_seq_num().get(), 3);
    let archived = storage.fetch(nz_seq(2), nz_seq(2)).await.unwrap();
    assert!(
        from_utf8(archived)
            .expect("wire is ASCII")
            .contains("\x0135=D\x01")
    );
}

/// If the running-reset probe `TestRequest<1>` fails serialization, the loop
/// must close immediately with `EndContext::ResetPreparation` and
/// `Termination::SerializeError` rather than stalling in `ResetProbe` until
/// `running_session_reset_timeout` (or indefinitely under `Duration::MAX`).
#[tokio::test(flavor = "local", start_paused = true)]
async fn reset_probe_serialize_error_closes_immediately_even_with_unbounded_timeout() {
    struct CorruptResetProbeHandler {
        events_tx: mpsc::UnboundedSender<TestEvent>,
        sender: sender::Sender<Message>,
        output_errors: Rc<Cell<usize>>,
    }

    impl SessionHandler<Message> for CorruptResetProbeHandler {
        async fn on_session_ready(&mut self, _: &SessionId, _: sender::Sender<Message>) {
            self.events_tx.send(TestEvent::SessionReady).unwrap();
        }
        async fn on_session_end(&mut self, _: &SessionId, end: SessionEnd) {
            self.events_tx
                .send(TestEvent::SessionEnd(SessionEndSnapshot::from(&end)))
                .unwrap();
        }
        async fn on_app_msg_in(&mut self, _: Box<Message>) -> InputAction {
            InputAction::Accept
        }
        async fn on_admin_msg_in(&mut self, msg: &Message) -> InputAction {
            if SessionMessage::msg_type(msg) == MsgTypeBase::Logon {
                self.events_tx
                    .send(TestEvent::AdminMsgIn(MsgTypeBase::Logon))
                    .unwrap();
            }
            InputAction::Accept
        }
        fn on_admin_msg_out(&mut self, msg: &mut Message) {
            if SessionMessage::msg_type(&*msg) == MsgTypeBase::TestRequest {
                // Stage while ResetProbe is definitely active.
                self.sender
                    .send(test_helpers::new_order_single_with_empty_header())
                    .unwrap();
                msg.header.sender_comp_id = Default::default();
            }
        }
        fn on_output_error(&mut self, _: Box<Message>, _: &SerializeError) {
            self.output_errors.set(self.output_errors.get() + 1);
        }
    }

    let mut settings = test_helpers::default_session_settings();
    settings.running_session_reset_timeout = Duration::MAX;
    let harness = build_harness_with_settings(settings);
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let output_errors = Rc::new(Cell::new(0));
    let handler = CorruptResetProbeHandler {
        events_tx,
        sender: harness.sender.clone(),
        output_errors: Rc::clone(&output_errors),
    };
    let control_tx = harness.control_tx;

    let (server_io, mut client_io) = io::duplex(16384);
    let (server_reader, server_writer) = io::split(server_io);
    let first_msg = build_peer_logon(1, 30);
    let session_task = task::spawn_local(async move {
        let input = InputStream::new(server_reader, DEFAULT_MAX_MESSAGE_SIZE);
        let mut storage = harness.storage;
        session_loop(
            SessionOpening::FirstMessage(Ok(first_msg)),
            input,
            server_writer,
            harness.engine,
            &mut storage,
            handler,
            harness.sender,
            harness.app_rx,
            harness.control_rx,
        )
        .await;
        storage
    });

    logon_handshake(&mut client_io, &mut events_rx).await;

    control_tx
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::ResetPreparation,
            termination: TerminationSnapshot::SerializeError(SerializeErrorSnapshot::EmptyValue),
            reset_unconfirmed: false,
        })
    );
    let mut storage = session_task.await.unwrap();
    assert_eq!(output_errors.get(), 1);

    let mut trailing = Vec::new();
    client_io.read_to_end(&mut trailing).await.unwrap();
    assert!(
        trailing.is_empty(),
        "unsent reset probe and staged app send must not reach the wire: {:?}",
        String::from_utf8_lossy(&trailing)
    );
    assert_eq!(storage.next_sender_msg_seq_num().get(), 3);
    let archived = storage.fetch(nz_seq(2), nz_seq(2)).await.unwrap();
    assert!(
        from_utf8(archived)
            .expect("wire is ASCII")
            .contains("\x0135=D\x01")
    );
}

/// `finish_staged_sends` closes `app_rx` before running finalization callbacks,
/// so a callback that attempts to re-stage through `Sender` gets
/// `SendError::Closed` instead of extending the archive loop indefinitely.
#[tokio::test]
async fn finish_staged_sends_closes_queue_before_callbacks_can_restage() {
    struct RestageDuringArchive {
        tx: sender::Sender<Message>,
        restage_closed: usize,
    }

    impl SessionHandler<Message> for RestageDuringArchive {
        async fn on_session_ready(&mut self, _: &SessionId, _: sender::Sender<Message>) {}
        async fn on_session_end(&mut self, _: &SessionId, _: SessionEnd) {}
        async fn on_app_msg_in(&mut self, _: Box<Message>) -> InputAction {
            InputAction::Accept
        }
        fn on_app_msg_out(&mut self, _msg: &mut Message) {
            if matches!(
                self.tx
                    .send(test_helpers::new_order_single_with_empty_header()),
                Err(sender::SendError::Closed(_))
            ) {
                self.restage_closed += 1;
            }
        }
        fn on_output_error(&mut self, _msg: Box<Message>, _error: &SerializeError) {}
    }

    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    let (tx, mut app_rx) = sender::channel::<Message>(TimerBackend::Tokio);
    tx.send(test_helpers::new_order_single_with_empty_header())
        .unwrap();

    let mut handler = RestageDuringArchive {
        tx,
        restage_closed: 0,
    };
    finish_staged_sends(&mut engine, &mut storage, &mut handler, &mut app_rx);

    assert_eq!(handler.restage_closed, 1);
    assert_eq!(app_rx.len(), 0);
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
}
