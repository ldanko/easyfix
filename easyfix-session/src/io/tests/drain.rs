use std::{
    assert_matches,
    borrow::Cow,
    cell::{Cell, RefCell},
    num::NonZeroUsize,
    rc::Rc,
    str::from_utf8,
    thread,
    time::Duration,
};

use chrono::Utc;
use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    basic_types::{FixString, SeqNum},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::{Body, BusinessMessageReject, BusinessRejectReason, Header, Message};
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    task, time,
};

use super::{
    harness::{
        TestEvent, TestHandler, build_harness, build_harness_with_settings,
        build_harness_with_storage,
    },
    reset_peer::gated_reset_peer,
    wire::{build_peer_logon, logon_handshake, read_lone_message, wire_bytes},
};
use crate::{
    application::{EndContext, InputAction, SessionEndReason},
    io::{ControlMsg, drain_outbound, sender},
    messages_storage::MessagesStorage,
    test_helpers::{
        self, DEFAULT_MAX_MESSAGE_SIZE_BYTES, EngineBuilder, SerializeErrorSnapshot,
        SessionEndSnapshot, TerminationSnapshot, as_admin, nz_seq, read_one_message,
    },
};

/// With history disabled a batch of admin messages still reaches the wire
/// intact and in sequence order via the transient arena.
#[tokio::test]
async fn drain_and_flush_admin_preserves_batch_without_history() {
    let (mut engine, mut storage) = EngineBuilder::new()
        .logged_on()
        .persist_messages(false)
        .build();
    let mut handler = test_helpers::StubHandler;

    // Two admin messages queued before any flush. Two heartbeats are a
    // minimal stand-in for the acceptor Logon-ack + ResendRequest pair.
    engine.stage_heartbeat();
    engine.stage_heartbeat();

    let (mut writer, reader) = io::duplex(16384);
    let written = drain_outbound(
        &mut writer,
        &mut storage,
        &mut engine,
        &mut handler,
        0,
        None,
    )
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

/// A batch of staged application messages with history disabled also reaches
/// the wire intact and in sequence order via the transient arena.
#[tokio::test]
async fn drain_and_flush_app_sends_preserves_batch_without_history() {
    let (mut engine, mut storage) = EngineBuilder::new()
        .logged_on()
        .persist_messages(false)
        .build();
    let mut handler = test_helpers::StubHandler;

    let tx = engine.test_sender();
    tx.send(test_helpers::new_order_single_with_empty_header())
        .expect("send first");
    tx.send(test_helpers::new_order_single_with_empty_header())
        .expect("send second");

    let (mut writer, reader) = io::duplex(16384);
    let app_budget = engine.outbound_app_len();
    let written = drain_outbound(
        &mut writer,
        &mut storage,
        &mut engine,
        &mut handler,
        app_budget,
        None,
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

/// The drain stops at the backlog it entered with. It is used on a terminating
/// iteration, so an unbounded `while let Some(_) = try_recv()` would let a
/// producer that keeps enqueueing extend it forever and the session would never
/// reach its `break` - the same window `finalize_session` keeps shut by staying
/// synchronous.
#[tokio::test]
async fn drain_and_flush_app_sends_stops_at_the_backlog_it_entered_with() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();

    let tx = engine.test_sender();
    let mut handler = TestHandler::standalone();
    let restage_tx = tx.clone();
    // Stand in for a producer task scheduled at one of the drain's `.await`
    // points - the drain flushes per commit, so on the single-threaded runtime
    // a producer really does get to run between iterations.
    handler.on_app_msg_out(move |_| {
        restage_tx
            .send(test_helpers::new_order_single_with_empty_header())
            .expect("restage should succeed");
    });

    tx.send(test_helpers::new_order_single_with_empty_header())
        .expect("send first");
    tx.send(test_helpers::new_order_single_with_empty_header())
        .expect("send second");

    let (mut writer, reader) = io::duplex(16384);
    let app_budget = engine.outbound_app_len();
    drain_outbound(
        &mut writer,
        &mut storage,
        &mut engine,
        &mut handler,
        app_budget,
        None,
    )
    .await
    .expect("drain+flush should succeed");

    assert_eq!(
        engine.outbound_app_len(),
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
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    engine.on_control_logout(None, None, false);
    // Simulate a second admin message queued behind Logout (e.g. a ResendRequest
    // from request_next_queued_gap).
    engine.stage_heartbeat();

    let mut handler = TestHandler::standalone();
    handler.on_admin_msg_out(|msg| {
        if SessionMessage::msg_type(&*msg) == MsgTypeBase::Logout {
            msg.header.sender_comp_id = Default::default();
        }
    });
    let (mut writer, reader) = io::duplex(8192);
    let written = drain_outbound(
        &mut writer,
        &mut storage,
        &mut engine,
        &mut handler,
        0,
        None,
    )
    .await
    .expect("SerializeError ends the session without returning OutputError");
    assert!(!written);
    assert_eq!(handler.log().output_errors(), 1);
    assert!(!engine.has_admin_output());
    assert!(engine.next_deadline().is_none());
    assert_eq!(storage.next_sender_msg_seq_num().get(), 1);
    assert!(engine.can_archive_on_end());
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
/// transport without sending application messages staged after `Logout<5>`,
/// while still archiving them in storage for later recovery.
#[tokio::test(flavor = "local")]
async fn logout_serialize_error_in_logout_sent_archives_staged_app_without_sending() {
    let mut harness = build_harness();
    let (mut entered_rx, action_tx) = harness.handler.gate_admin_in(MsgTypeBase::Heartbeat, 0);
    let sender = harness.sender.clone();
    // Stage the application message *after* Logout is queued (while preparing
    // Logout in `on_admin_msg_out`) so it sits behind Logout in the unified
    // FIFO queue and must not leak onto the wire after Logout fails.
    harness.handler.on_admin_msg_out(move |msg| {
        if SessionMessage::msg_type(&*msg) == MsgTypeBase::Logout {
            sender
                .send(test_helpers::new_order_single_with_empty_header())
                .unwrap();
        }
    });

    let (server_io, mut client_io) = io::duplex(16384);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 30));

    logon_handshake(&mut client_io, &mut events_rx).await;

    let hb_bytes = test_helpers::serialize_message(&test_helpers::heartbeat(2, None));
    client_io.write_all(&hb_bytes).await.unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    entered_rx.recv().await.unwrap();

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
/// must close immediately with `EndContext::Established` and
/// `Termination::SerializeError` rather than stalling until
/// `running_session_reset_timeout` (or indefinitely under `Duration::MAX`).
#[tokio::test(flavor = "local", start_paused = true)]
async fn reset_probe_serialize_error_closes_immediately_even_with_unbounded_timeout() {
    let mut settings = test_helpers::default_session_settings();
    settings.running_session_reset_timeout = Duration::MAX;
    let mut harness = build_harness_with_settings(settings);
    let log = harness.handler.log();
    let sender = harness.sender.clone();
    harness.handler.on_admin_msg_out(move |msg| {
        if SessionMessage::msg_type(&*msg) == MsgTypeBase::TestRequest {
            // Stage while the running-reset barrier is active.
            sender
                .send(test_helpers::new_order_single_with_empty_header())
                .unwrap();
            msg.header.sender_comp_id = Default::default();
        }
    });

    let (server_io, mut client_io) = io::duplex(16384);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 30));

    logon_handshake(&mut client_io, &mut events_rx).await;

    control_tx
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Established,
            termination: TerminationSnapshot::SerializeError(SerializeErrorSnapshot::EmptyValue),
            reset_unconfirmed: false,
        })
    );
    let mut storage = session_task.await.unwrap();
    assert_eq!(log.output_errors(), 1);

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

/// `finish_outbound` closes the outbound queue before running finalization
/// callbacks, so a callback that attempts to re-stage through `Sender` gets
/// `SendError::Closed` instead of extending the archive loop indefinitely.
#[tokio::test]
async fn finish_outbound_closes_queue_before_callbacks_can_restage() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    let tx = engine.test_sender();
    tx.send(test_helpers::new_order_single_with_empty_header())
        .unwrap();

    let restage_closed = Rc::new(Cell::new(0usize));
    let mut handler = TestHandler::standalone();
    let counter = Rc::clone(&restage_closed);
    handler.on_app_msg_out(move |_| {
        if matches!(
            tx.send(test_helpers::new_order_single_with_empty_header()),
            Err(sender::SendError::Closed(_))
        ) {
            counter.set(counter.get() + 1);
        }
    });
    engine.finish_outbound(&mut storage, &mut handler);

    assert_eq!(restage_closed.get(), 1);
    assert_eq!(engine.outbound_app_len(), 0);
    assert_eq!(storage.next_sender_msg_seq_num().get(), 2);
}

fn tagged_order(cl_ord_id: &str) -> Box<Message> {
    let mut msg = test_helpers::new_order_single_with_empty_header();
    if let Body::NewOrderSingle(ref mut nos) = *msg.body {
        nos.cl_ord_id = FixString::from_ascii_lossy(cl_ord_id.as_bytes().to_vec());
    }
    msg
}

fn order_cl_ord_id(msg: &Message) -> Option<&str> {
    match &*msg.body {
        Body::NewOrderSingle(nos) => Some(nos.cl_ord_id.as_utf8()),
        _ => None,
    }
}

/// When `on_input_error` stages an application message (`BusinessMessageReject`)
/// via `Sender::send` on an inbound message with a mismatched `SenderCompID(49)`,
/// the application message flushes first, followed by `Reject(35=3, 371=49,
/// 373=9)` and `Logout(35=5)` on the same connection - and does not reappear
/// after reconnect.
#[tokio::test(flavor = "local")]
async fn input_error_staged_app_flushes_before_reject_and_logout_without_replay_on_reconnect() {
    let mut harness = build_harness();
    harness.handler.on_input_error(|_, sender| {
        let sender = sender.expect("sender captured at on_session_ready");
        let bmr = Box::new(Message {
            header: Header::default(),
            body: Box::new(Body::BusinessMessageReject(BusinessMessageReject {
                ref_seq_num: Some(2),
                ref_msg_type: fix_str!("D").to_owned(),
                business_reject_reason: BusinessRejectReason::Other,
                text: Some(fix_str!("Rejected by application").to_owned()),
                ..Default::default()
            })),
            trailer: Default::default(),
        });
        sender.send(bmr).expect("stage from on_input_error");
    });

    let (server_io, mut client_io) = io::duplex(16384);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 30));

    logon_handshake(&mut client_io, &mut events_rx).await;

    let mut bad_order = test_helpers::new_order_single(2);
    bad_order.set_sender_comp_id(fix_str!("WRONG").to_owned());
    client_io
        .write_all(&test_helpers::serialize_message(&bad_order))
        .await
        .unwrap();

    let mut rbuf = Vec::new();
    let first = read_one_message(&mut client_io, &mut rbuf).await;
    assert_matches!(*first.body, Body::BusinessMessageReject(_));
    assert_eq!(first.msg_seq_num(), 2);

    let second = read_one_message(&mut client_io, &mut rbuf).await;
    assert_matches!(
        as_admin(&second),
        AdminBase::Reject(r)
            if r.ref_seq_num == 2
                && r.ref_tag_id == Some(49)
                && r.session_reject_reason == Some(SessionRejectReasonBase::CompIdProblem.into())
    );
    assert_eq!(second.msg_seq_num(), 3);

    let third = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(SessionMessage::msg_type(&*third), MsgTypeBase::Logout);
    assert_eq!(third.msg_seq_num(), 4);

    let mut trailing = Vec::new();
    client_io.read_to_end(&mut trailing).await.unwrap();
    assert!(rbuf.is_empty() && trailing.is_empty());

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::InvalidCompId),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let storage = session_task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 5);

    // Reconnect with the preserved storage: the peer logs in with the next
    // sequence number, receives only Logon ACK(5), and never receives a
    // second copy of BusinessMessageReject.
    let harness2 = build_harness_with_storage(test_helpers::default_session_settings(), storage);
    let (server2, mut client2) = io::duplex(16384);
    let (r2, w2) = io::split(server2);
    let (task2, mut events2, control2) = harness2.spawn_acceptor(r2, w2, build_peer_logon(3, 30));

    let mut rbuf2 = Vec::new();
    let logon_ack = read_one_message(&mut client2, &mut rbuf2).await;
    assert_eq!(SessionMessage::msg_type(&*logon_ack), MsgTypeBase::Logon);
    assert_eq!(logon_ack.msg_seq_num(), 5);
    assert_matches!(
        events2.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    assert_matches!(events2.recv().await.unwrap(), TestEvent::SessionReady);

    // Trigger a Heartbeat and verify it gets seq 6 directly after Logon ACK(5).
    client2
        .write_all(&test_helpers::serialize_message(
            &test_helpers::test_request(4, fix_str!("CHK")),
        ))
        .await
        .unwrap();
    let hb = read_one_message(&mut client2, &mut rbuf2).await;
    assert_eq!(SessionMessage::msg_type(&*hb), MsgTypeBase::Heartbeat);
    assert_eq!(hb.msg_seq_num(), 6);

    control2.send(ControlMsg::Disconnect).await.unwrap();
    task2.await.unwrap();
}

/// Under a flood of staged application messages, `app_budget = 1` keeps
/// inbound reads responsive (`TestRequest` is processed while orders remain
/// queued) while preserving strict causal FIFO: orders staged before the
/// `TestRequest` leave ahead of its `Heartbeat`, and orders staged after leave
/// behind it.
#[tokio::test(flavor = "local")]
async fn open_session_fifo_preserves_order_and_interleaves_input_under_send_flood() {
    const PRE_ORDERS: usize = 32;

    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let (mut peer, mut controller) = gated_reset_peer(settings).await;

    controller.armed.set(true);
    for i in 0..PRE_ORDERS {
        peer.sender
            .send(tagged_order(&format!("PRE-{i}")))
            .expect("stage pre order");
    }

    // Hold the first order in flush_output and inject TestRequest from peer.
    let _ = controller.entered.recv().await.unwrap();
    peer.send(&test_helpers::test_request(2, fix_str!("PING")))
        .await;

    // Release orders one by one until AdminMsgIn(TestRequest) is processed,
    // proving inbound traffic is not starved behind the staged backlog.
    let mut saw_test_request = false;
    let mut released = 0usize;
    while released < PRE_ORDERS {
        controller.release.send(Ok(())).unwrap();
        released += 1;
        task::yield_now().await;
        if let Ok(event) = peer.events.try_recv() {
            assert_matches!(event, TestEvent::AdminMsgIn(MsgTypeBase::TestRequest));
            saw_test_request = true;
            break;
        }
        if released < PRE_ORDERS {
            let _ = controller.entered.recv().await.unwrap();
        }
    }
    assert!(
        saw_test_request,
        "TestRequest must be processed before the entire send flood drains"
    );
    assert!(
        peer.sender.backlog_len() > 0,
        "backlog must still be non-empty when TestRequest is processed"
    );

    // Stage one more order *after* TestRequest has queued its Heartbeat.
    peer.sender
        .send(tagged_order("POST-0"))
        .expect("stage post order");
    controller.armed.set(false);
    let _ = controller.release.send(Ok(()));

    for i in 0..PRE_ORDERS {
        let msg = peer.read().await;
        assert_eq!(order_cl_ord_id(&msg), Some(format!("PRE-{i}").as_str()));
    }
    let hb = peer.read().await;
    assert_matches!(
        as_admin(&hb),
        AdminBase::Heartbeat(h) if h.test_req_id.as_deref() == Some(fix_str!("PING"))
    );
    let post = peer.read().await;
    assert_eq!(order_cl_ord_id(&post), Some("POST-0"));

    peer.control.send(ControlMsg::Disconnect).await.unwrap();
    peer.task.await.unwrap();
}

/// A mid-session peer reset `Logon(141=Y, 34=1)` clears stale old-epoch admin
/// replies queued behind staged application messages and transmits
/// `Logon(141=Y, 34=1)` at `MsgSeqNum = 1` ahead of the waiting application
/// messages (`MsgSeqNum = 2..`).
#[tokio::test(flavor = "local")]
async fn mid_session_peer_reset_drops_stale_admin_and_sends_logon_ack_first() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.accept_reset_in_session = true;
    let (mut peer, mut controller) = gated_reset_peer(settings).await;

    controller.armed.set(true);
    for i in 0..32 {
        peer.sender
            .send(tagged_order(&format!("ORD-{i}")))
            .expect("stage order");
    }

    // Wait for ORD-0 to enter write gate, then send TestRequest so its
    // Heartbeat lands behind the remaining staged orders.
    let _ = controller.entered.recv().await.unwrap();
    peer.send(&test_helpers::test_request(2, fix_str!("STALE")))
        .await;

    let mut released = 0usize;
    loop {
        controller.release.send(Ok(())).unwrap();
        released += 1;
        task::yield_now().await;
        if let Ok(event) = peer.events.try_recv() {
            assert_matches!(event, TestEvent::AdminMsgIn(MsgTypeBase::TestRequest));
            break;
        }
        assert!(
            released < 30,
            "TestRequest should arrive while orders remain"
        );
        let _ = controller.entered.recv().await.unwrap();
    }
    assert!(peer.sender.backlog_len() >= 2);

    // Now send mid-session peer reset Logon(141=Y, 34=1) while the next order
    // is gated and the stale Heartbeat still sits behind remaining orders.
    let _ = controller.entered.recv().await.unwrap();
    peer.send(&test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        0,
        Some(true),
        None,
    ))
    .await;

    loop {
        controller.release.send(Ok(())).unwrap();
        task::yield_now().await;
        if let Ok(event) = peer.events.try_recv() {
            assert_matches!(event, TestEvent::AdminMsgIn(MsgTypeBase::Logon));
            break;
        }
        let _ = controller.entered.recv().await.unwrap();
    }

    // Stage a sentinel order behind everything currently queued (including any
    // stale old-epoch Heartbeat if `clear_admin()` were omitted), then release.
    peer.sender
        .send(tagged_order("POST-RESET"))
        .expect("stage post-reset sentinel");

    controller.armed.set(false);
    let _ = controller.release.send(Ok(()));

    // Read frames until the reset Logon ACK(34=1) and all 32 pre-reset orders
    // appear, then verify the very next frame is POST-RESET (not the dropped
    // stale Heartbeat("STALE")).
    let mut saw_reset_ack = false;
    let mut post_reset_seq = 2;
    let mut total_orders = 0usize;
    while total_orders < 32 {
        let msg = peer.read().await;
        match SessionMessage::msg_type(&*msg) {
            t if t == MsgTypeBase::Logon => {
                assert_eq!(msg.msg_seq_num(), 1);
                assert_matches!(as_admin(&msg), AdminBase::Logon(l) if l.reset_seq_num_flag == Some(true));
                saw_reset_ack = true;
            }
            t if t == MsgTypeBase::Heartbeat => {
                panic!("stale old-epoch Heartbeat must be dropped across peer reset: {msg:?}");
            }
            _ => {
                assert_eq!(
                    order_cl_ord_id(&msg),
                    Some(format!("ORD-{total_orders}").as_str())
                );
                if saw_reset_ack {
                    assert_eq!(msg.msg_seq_num(), post_reset_seq);
                    post_reset_seq += 1;
                }
                total_orders += 1;
            }
        }
    }
    assert!(saw_reset_ack, "peer reset Logon ACK must reach the wire");
    assert!(
        post_reset_seq > 2,
        "at least one waiting order must be transmitted after Logon ACK at seq 2.."
    );

    let sentinel = peer.read().await;
    assert_eq!(
        order_cl_ord_id(&sentinel),
        Some("POST-RESET"),
        "expected POST-RESET right after ORD-31 with stale Heartbeat dropped, got {sentinel:?}"
    );
    assert_eq!(sentinel.msg_seq_num(), post_reset_seq);

    peer.control.send(ControlMsg::Disconnect).await.unwrap();
    peer.task.await.unwrap();
}

/// Upgrading a graceful `Logout { disconnect: false }` to immediate
/// `Logout { disconnect: true }` while preceding `App` messages are still
/// draining ahead of `Logout<5>` finishes the FIFO drain through `Logout<5>`.
#[tokio::test(flavor = "local")]
async fn upgrading_graceful_logout_to_disconnect_preserves_preceding_app_fifo() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let (mut peer, mut controller) = gated_reset_peer(settings).await;

    controller.armed.set(true);
    peer.sender.send(tagged_order("FIRST")).unwrap();
    peer.sender.send(tagged_order("SECOND")).unwrap();
    peer.sender.send(tagged_order("THIRD")).unwrap();

    // Pause FIRST, request graceful Logout -> enters LogoutSent { drain_app: true }
    // after FIRST finishes, then SECOND hits the write gate.
    let _ = controller.entered.recv().await.unwrap();
    peer.control
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: false,
        })
        .await
        .unwrap();
    controller.release.send(Ok(())).unwrap();

    // While SECOND is blocked, upgrade to disconnecting Logout.
    let _ = controller.entered.recv().await.unwrap();
    peer.control
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: true,
        })
        .await
        .unwrap();
    controller.armed.set(false);
    controller.release.send(Ok(())).unwrap();

    assert_eq!(order_cl_ord_id(&*peer.read().await), Some("FIRST"));
    assert_eq!(order_cl_ord_id(&*peer.read().await), Some("SECOND"));
    assert_eq!(order_cl_ord_id(&*peer.read().await), Some("THIRD"));
    let logout = peer.read().await;
    assert_eq!(SessionMessage::msg_type(&*logout), MsgTypeBase::Logout);
    assert_eq!(logout.msg_seq_num(), 5);

    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty() && peer.buffer.is_empty());

    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 6);
}

/// Simultaneous `Logout<5>`: when the peer's `Logout<5>` arrives while our own
/// `Logout<5>` is still queued behind staged application messages in
/// `LogoutSent`, our `Logout<5>` still flushes to the wire before closing TCP
/// (FIX Session Layer §4.6) and remaining application messages are archived.
#[tokio::test(flavor = "local")]
async fn simultaneous_logout_flushes_queued_logout_and_archives_remaining_app() {
    const ORDERS: usize = 32;

    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let (mut peer, mut controller) = gated_reset_peer(settings).await;

    controller.armed.set(true);
    for i in 0..ORDERS {
        peer.sender.send(tagged_order(&format!("SIM-{i}"))).unwrap();
    }

    // Hold SIM-0, enter LogoutSent { drain_app: true }, then hold SIM-1.
    let _ = controller.entered.recv().await.unwrap();
    peer.control
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: false,
        })
        .await
        .unwrap();
    controller.release.send(Ok(())).unwrap();
    let _ = controller.entered.recv().await.unwrap();

    // Peer sends its own Logout<5> while our Logout<5> sits behind SIM-2..31.
    // Step the write gate until peer Logout is processed while staged orders
    // still remain in the queue.
    peer.send(&test_helpers::logout(2)).await;
    let mut released = 1usize;
    let mut saw_peer_logout = false;
    while released < ORDERS - 1 {
        controller.release.send(Ok(())).unwrap();
        released += 1;
        task::yield_now().await;
        if let Ok(event) = peer.events.try_recv() {
            assert_matches!(event, TestEvent::AdminMsgIn(MsgTypeBase::Logout));
            saw_peer_logout = true;
            break;
        }
        if released < ORDERS - 1 {
            let _ = controller.entered.recv().await.unwrap();
        }
    }
    assert!(
        saw_peer_logout,
        "peer Logout must be processed while staged orders remain queued"
    );
    assert!(
        peer.sender.backlog_len() > 0,
        "unsent orders must still be queued when peer Logout arrives"
    );

    controller.armed.set(false);
    let _ = controller.release.send(Ok(()));

    let mut sent_orders = 0usize;
    let logout_seq = loop {
        let msg = peer.read().await;
        if SessionMessage::msg_type(&*msg) == MsgTypeBase::Logout {
            break msg.msg_seq_num();
        }
        assert_eq!(
            order_cl_ord_id(&msg),
            Some(format!("SIM-{sent_orders}").as_str())
        );
        sent_orders += 1;
    };
    assert!(
        sent_orders < ORDERS,
        "remaining staged orders must be archived rather than sent on the wire"
    );
    assert_eq!(logout_seq, SeqNum::try_from(sent_orders + 2).unwrap());

    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty() && peer.buffer.is_empty());

    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::LocalLogout,
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let mut storage = peer.task.await.unwrap();
    // Logon ACK (1) + ORDERS + Logout (1) => next_sender == ORDERS + 3.
    let last_archived_seq = SeqNum::try_from(ORDERS + 2).unwrap();
    assert_eq!(
        storage.next_sender_msg_seq_num().get(),
        last_archived_seq + 1
    );

    let first_archived = Message::from_bytes(
        storage
            .fetch(nz_seq(logout_seq + 1), nz_seq(logout_seq + 1))
            .await
            .expect("first skipped order archived after Logout"),
    )
    .unwrap();
    assert_eq!(
        order_cl_ord_id(&first_archived),
        Some(format!("SIM-{sent_orders}").as_str())
    );
    let last_archived = Message::from_bytes(
        storage
            .fetch(nz_seq(last_archived_seq), nz_seq(last_archived_seq))
            .await
            .expect("last skipped order archived"),
    )
    .unwrap();
    assert_eq!(
        order_cl_ord_id(&last_archived),
        Some(format!("SIM-{}", ORDERS - 1).as_str())
    );
}

/// Re-staging an unserializable application message from `on_output_error`
/// yields to sibling `LocalSet` tasks rather than starving `ControlMsg::Disconnect`.
#[tokio::test(flavor = "local")]
async fn retrying_unserializable_app_message_does_not_starve_disconnect() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut harness = build_harness_with_settings(settings);
    let sender = harness.sender.clone();
    harness.handler.on_app_msg_out(|msg| {
        msg.header.sender_comp_id = Default::default();
    });
    let retry_sender = sender.clone();
    harness.handler.on_output_error(move |_, _| {
        let _ = retry_sender.send(test_helpers::new_order_single_with_empty_header());
    });

    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 0));

    logon_handshake(&mut client_io, &mut events_rx).await;

    sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();

    // Sibling task on the same LocalSet requests Disconnect after letting the
    // retry loop spin at least once.
    let stopper = task::spawn_local(async move {
        task::yield_now().await;
        control_tx.send(ControlMsg::Disconnect).await.unwrap();
    });

    time::timeout(Duration::from_secs(2), session_task)
        .await
        .expect("retrying bad message must not starve Disconnect on LocalSet")
        .unwrap();
    stopper.await.unwrap();

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
}

/// When outbound application sends are held in `LogoutSent` (after our
/// `Logout<5>` has been written), exceeding `max_outbound_queued_messages`
/// still wakes the idle select loop and evicts the session as `SlowConsumer`.
#[tokio::test(flavor = "local")]
async fn slow_consumer_count_cap_wakes_while_sends_held_in_logout_sent() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.max_outbound_queued_messages = Some(NonZeroUsize::new(2).unwrap());
    let harness = build_harness_with_settings(settings);
    let sender = harness.sender.clone();

    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 0));

    logon_handshake(&mut client_io, &mut events_rx).await;

    // Enter LogoutSent and flush Logout<5> so policy is AdminOnly.
    control_tx
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: false,
        })
        .await
        .unwrap();
    let mut rbuf = Vec::new();
    let logout = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(SessionMessage::msg_type(&*logout), MsgTypeBase::Logout);
    task::yield_now().await;

    // Push 3 orders (> cap 2) while parked in select! under AdminOnly.
    for _ in 0..3 {
        sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
    }

    assert_matches!(
        time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .expect("count cap wakeup must fire under held sends")
            .unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SlowConsumer),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let storage = session_task.await.unwrap();
    // Logon ACK(1) + Logout(2) + 3 archived orders (3, 4, 5) => next_sender == 6.
    assert_eq!(storage.next_sender_msg_seq_num().get(), 6);
}

/// `ControlMsg::Disconnect` queued during the callback of the last parked
/// out-of-order message takes effect immediately without losing a race to
/// another inbound frame already buffered on the transport.
#[tokio::test(flavor = "local")]
async fn control_disconnect_after_last_queued_message_wins_over_buffered_input() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut harness = build_harness_with_settings(settings);
    let control_tx_cb = harness.control_tx.clone();
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    harness.handler.on_app_msg_in(move |msg, _| {
        seen_tx.send(msg.msg_seq_num()).unwrap();
        if msg.msg_seq_num() == 3 {
            control_tx_cb.try_send(ControlMsg::Disconnect).unwrap();
        }
        InputAction::Accept
    });

    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 0));

    logon_handshake(&mut client_io, &mut events_rx).await;

    // Park seq 3 out-of-order (gap at seq 2).
    client_io
        .write_all(&test_helpers::serialize_message(
            &test_helpers::new_order_single(3),
        ))
        .await
        .unwrap();
    let mut rbuf = Vec::new();
    let rr = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(SessionMessage::msg_type(&*rr), MsgTypeBase::ResendRequest);

    // Close gap with Heartbeat(2) AND buffer seq 4 right behind it in the same write.
    let mut burst = test_helpers::serialize_message(&test_helpers::heartbeat(2, None));
    burst.extend_from_slice(&test_helpers::serialize_message(
        &test_helpers::new_order_single(4),
    ));
    client_io.write_all(&burst).await.unwrap();

    assert_eq!(seen_rx.recv().await, Some(3));
    let _storage = session_task.await.unwrap();
    assert!(
        seen_rx.try_recv().is_err(),
        "seq 4 must not be delivered after Disconnect was queued on seq 3"
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::AppMsgIn);
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
}

/// `ControlMsg::Disconnect` arriving while a closing `drain_outbound` is
/// preparing staged pre-logout messages stops transmission before the next
/// frame (suppressing remaining `App` messages as well as `Reject<3>` and
/// `Logout<5>`), while preserving the original closing reason and archiving
/// unsent application messages when history is enabled.
#[tokio::test(flavor = "local")]
async fn disconnect_during_closing_drain_stops_remaining_app_reject_and_logout() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut harness = build_harness_with_settings(settings);

    harness.handler.on_input_error(|_, sender| {
        let sender = sender.expect("sender captured at on_session_ready");
        sender.send(tagged_order("ERR-1")).unwrap();
        sender.send(tagged_order("ERR-2")).unwrap();
        sender.send(tagged_order("ERR-3")).unwrap();
    });
    let control_tx_cb = harness.control_tx.clone();
    harness.handler.on_app_msg_out(move |msg| {
        if order_cl_ord_id(msg) == Some("ERR-2") {
            control_tx_cb.try_send(ControlMsg::Disconnect).unwrap();
        }
    });

    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 0));

    logon_handshake(&mut client_io, &mut events_rx).await;

    let mut bad = test_helpers::new_order_single(2);
    bad.set_sender_comp_id(fix_str!("WRONG").to_owned());
    client_io
        .write_all(&test_helpers::serialize_message(&bad))
        .await
        .unwrap();

    let mut rbuf = Vec::new();
    let first = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(order_cl_ord_id(&first), Some("ERR-1"));
    assert_eq!(first.msg_seq_num(), 2);

    let second = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(order_cl_ord_id(&second), Some("ERR-2"));
    assert_eq!(second.msg_seq_num(), 3);

    // Disconnect stopped the drain before ERR-3, Reject<3>, and Logout<5>.
    let mut rest = Vec::new();
    client_io.read_to_end(&mut rest).await.unwrap();
    assert!(
        rest.is_empty() && rbuf.is_empty(),
        "no frames may follow ERR-2 after Disconnect"
    );

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::InvalidCompId),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let mut storage = session_task.await.unwrap();
    // Logon ACK(1), ERR-1(2), ERR-2(3), archived ERR-3(4) => next_sender == 5.
    assert_eq!(storage.next_sender_msg_seq_num().get(), 5);
    let archived = Message::from_bytes(storage.fetch(nz_seq(4), nz_seq(4)).await.unwrap()).unwrap();
    assert_eq!(order_cl_ord_id(&archived), Some("ERR-3"));
}

/// Requesting a disconnecting local `Logout { disconnect: true }` while the
/// peer's `Logout<5>` callback stages an application message preserves FIFO
/// order through the already-queued `Logout<5>` acknowledgement (even with
/// `persist_messages: false`), then closes immediately without waiting for the
/// peer to close TCP.
#[tokio::test(flavor = "local")]
async fn local_disconnecting_logout_during_peer_logout_preserves_fifo_without_persistence() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.persist_messages = false;
    let mut harness = build_harness_with_settings(settings);

    let captured_sender: Rc<RefCell<Option<sender::Sender<Message>>>> = Rc::new(RefCell::new(None));
    {
        let captured = Rc::clone(&captured_sender);
        harness.handler.on_session_ready(move |s| {
            *captured.borrow_mut() = Some(s.clone());
        });
    }
    let (mut entered_rx, action_tx) = harness.handler.gate_admin_in(MsgTypeBase::Logout, 0);

    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 0));

    logon_handshake(&mut client_io, &mut events_rx).await;

    client_io
        .write_all(&test_helpers::logout_bytes(2))
        .await
        .unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logout)
    );
    entered_rx.recv().await.unwrap();

    // Stage an order during the inbound Logout callback, then request a local
    // disconnecting Logout before accepting the peer's Logout.
    captured_sender
        .borrow()
        .as_ref()
        .expect("sender captured at on_session_ready")
        .send(tagged_order("BEFORE-ACK"))
        .unwrap();
    control_tx
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: true,
        })
        .await
        .unwrap();
    action_tx.send(InputAction::Accept).unwrap();

    let mut rbuf = Vec::new();
    let order = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(order_cl_ord_id(&order), Some("BEFORE-ACK"));
    assert_eq!(order.msg_seq_num(), 2);

    let logout_ack = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(SessionMessage::msg_type(&*logout_ack), MsgTypeBase::Logout);
    assert_eq!(logout_ack.msg_seq_num(), 3);

    // Local disconnecting Logout closes immediately without waiting for peer EOF.
    let mut rest = Vec::new();
    client_io.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty() && rbuf.is_empty());

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let storage = session_task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 4);
}
