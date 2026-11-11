use std::{assert_matches, cell::Cell, io::ErrorKind, rc::Rc, time::Duration};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::SeqNum,
    fix_str,
    message::{HeaderAccess, SessionMessage},
    serializer::SerializeError,
};
use easyfix_test_messages::{Body, Message};
use rstest::rstest;
use tokio::{
    io,
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    task, time,
};

use super::{
    harness::{FaultReader, TestEvent, build_harness_with_settings},
    reset_peer::{running_reset_peer, running_reset_transport},
    reset_transport::{GateWriter, WriteController, gated_reset_peer},
    wire::build_peer_logon,
};
use crate::{
    application::{EndContext, InputAction, IoOperation, SessionEnd, SessionEndReason, SessionHandler},
    initiator::SessionStart,
    io::{ControlMsg, InputStream, SessionOpening, sender::Sender, session_loop},
    messages_storage::MessagesStorage,
    session_id::SessionId,
    test_helpers,
    test_helpers::{
        DEFAULT_MAX_MESSAGE_SIZE, SerializeErrorSnapshot, SessionEndSnapshot, TerminationSnapshot,
        nz_seq,
    },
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
        let armed = Rc::new(Cell::new(true));
        let (entered, observed) = mpsc::unbounded_channel();
        let (release, actions) = mpsc::unbounded_channel();
        let writer = GateWriter {
            inner: writer,
            armed: armed.clone(),
            entered,
            release: actions,
            waiting: false,
            approved: false,
        };
        let events = harness.events_rx;
        let task = task::spawn_local(async move {
            let mut storage = harness.storage;
            session_loop(
                SessionOpening::SendLogon(SessionStart::Reset),
                InputStream::new(reader, DEFAULT_MAX_MESSAGE_SIZE),
                writer,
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
        (
            events,
            task,
            wire,
            Vec::new(),
            WriteController {
                armed,
                entered: observed,
                release,
            },
        )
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

#[tokio::test(flavor = "local", start_paused = true)]
async fn local_logout_during_unconfirmed_reset_sends_logout_and_closes_immediately() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.auto_disconnect_after_no_logout = Duration::MAX;
    let mut peer = running_reset_peer(settings).await;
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
    peer.sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    peer.control
        .send(ControlMsg::Logout {
            disconnect: false,
            session_status: None,
            text: None,
        })
        .await
        .unwrap();
    let logout = peer.read().await;
    assert_eq!(logout.msg_seq_num(), 2);
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(_)));
    let ended = time::timeout(Duration::from_secs(1), peer.events.recv())
        .await
        .expect("local logout during unconfirmed reset must close immediately")
        .unwrap();
    assert_matches!(
        ended,
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: true
        })
    );
    let mut storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 4);
    assert_eq!(storage.next_target_msg_seq_num().get(), 1);
    assert_eq!(
        storage.fetch(nz_seq(1), nz_seq(1)).await,
        Ok(test_helpers::serialize_message(&logon).as_slice())
    );
    assert_eq!(
        storage.fetch(nz_seq(2), nz_seq(2)).await,
        Ok(test_helpers::serialize_message(&logout).as_slice())
    );
    let order = Message::from_bytes(storage.fetch(nz_seq(3), nz_seq(3)).await.unwrap()).unwrap();
    assert_eq!(order.msg_seq_num(), 3);
    assert_matches!(&*order.body, Body::NewOrderSingle(_));
    assert!(peer.buffer.is_empty());
    let mut rest = Vec::new();
    peer.wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
    assert!(peer.events.try_recv().is_err());
}

struct CorruptLogonHandler {
    corrupt_logon: bool,
    corrupt_next_logon: bool,
    stage_on_corrupt: bool,
    sender: Option<Sender<Message>>,
    output_errors: Rc<Cell<usize>>,
    end_tx: mpsc::UnboundedSender<SessionEndSnapshot>,
    ready_tx: mpsc::UnboundedSender<Sender<Message>>,
}

impl SessionHandler<Message> for CorruptLogonHandler {
    async fn on_session_ready(&mut self, _: &SessionId, sender: Sender<Message>) {
        self.sender = Some(sender.clone());
        let _ = self.ready_tx.send(sender);
    }

    async fn on_session_end(&mut self, _: &SessionId, end: SessionEnd) {
        let _ = self.end_tx.send(SessionEndSnapshot::from(&end));
    }

    async fn on_app_msg_in(&mut self, _: Box<Message>) -> InputAction {
        InputAction::Accept
    }

    fn on_admin_msg_out(&mut self, msg: &mut Message) {
        if self.corrupt_logon && SessionMessage::msg_type(&*msg) == MsgTypeBase::Logon {
            if self.stage_on_corrupt
                && let Some(sender) = &self.sender
            {
                sender
                    .send(test_helpers::new_order_single_with_empty_header())
                    .unwrap();
            }
            msg.header.sender_comp_id = Default::default();
        }
        // Enable corruption for the subsequent reset Logon after opening ACK.
        if self.corrupt_next_logon && SessionMessage::msg_type(&*msg) == MsgTypeBase::Logon {
            self.corrupt_logon = true;
            self.corrupt_next_logon = false;
        }
    }

    fn on_output_error(&mut self, _msg: Box<Message>, _error: &SerializeError) {
        self.output_errors.set(self.output_errors.get() + 1);
    }
}

#[rstest]
#[case::opening_reset_logon(0)]
#[case::running_reset_logon(1)]
#[case::peer_reset_ack_in_established(2)]
#[tokio::test(flavor = "local", start_paused = true)]
async fn logon_serialize_error_disconnects_and_skips_final_archive(#[case] mode: u8) {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.accept_reset_in_session = true;
    let harness = build_harness_with_settings(settings);
    let output_errors = Rc::new(Cell::new(0));
    let (end_tx, mut end_rx) = mpsc::unbounded_channel();
    let (ready_tx, mut ready_rx) = mpsc::unbounded_channel();
    let handler = CorruptLogonHandler {
        corrupt_logon: mode == 0,
        corrupt_next_logon: mode != 0,
        stage_on_corrupt: mode == 2,
        sender: None,
        output_errors: Rc::clone(&output_errors),
        end_tx,
        ready_tx,
    };
    let (server, mut wire) = io::duplex(16384);
    let (reader, writer) = io::split(server);
    let control = harness.control_tx;
    let task = task::spawn_local(async move {
        let mut storage = harness.storage;
        let opening_move = if mode == 0 {
            SessionOpening::SendLogon(SessionStart::Reset)
        } else {
            SessionOpening::FirstMessage(Ok(build_peer_logon(1, 0)))
        };
        session_loop(
            opening_move,
            InputStream::new(reader, DEFAULT_MAX_MESSAGE_SIZE),
            writer,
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

    let mut buf = Vec::new();
    if mode == 1 {
        let _ack = test_helpers::read_one_message(&mut wire, &mut buf).await;
        let sender = ready_rx.recv().await.unwrap();
        control.send(ControlMsg::ResetRunningSession).await.unwrap();
        let probe = test_helpers::read_one_message(&mut wire, &mut buf).await;
        let Some(AdminBase::TestRequest(tr)) = probe.try_as_admin() else {
            panic!("expected reset probe");
        };
        // Stage an app message while held; it must not be sent or archived at seq 1.
        sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
        wire.write_all(&test_helpers::serialize_message(&test_helpers::heartbeat(
            2,
            Some(tr.test_req_id.into_owned()),
        )))
        .await
        .unwrap();
    } else if mode == 2 {
        let _ack = test_helpers::read_one_message(&mut wire, &mut buf).await;
        let _sender = ready_rx.recv().await.unwrap();
        // Peer sends an in-session reset; CorruptLogonHandler stages an app
        // message as the ACK is being serialized so the failed ACK in
        // Established must block both wire drain and final archiving at seq 1.
        wire.write_all(&test_helpers::serialize_message(
            &test_helpers::logon_with_options(
                1,
                fix_str!("TARGET"),
                fix_str!("SENDER"),
                0,
                Some(true),
                None,
            ),
        ))
        .await
        .unwrap();
    }

    let end = end_rx.recv().await.unwrap();
    assert_eq!(
        end,
        SessionEndSnapshot {
            context: match mode {
                0 => EndContext::Logon,
                1 => EndContext::Reset,
                _ => EndContext::Established,
            },
            termination: TerminationSnapshot::SerializeError(SerializeErrorSnapshot::EmptyValue),
            reset_unconfirmed: mode != 2,
        }
    );
    assert_eq!(output_errors.get(), 1);
    let mut storage = task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 1);
    assert!(storage.fetch(nz_seq(1), nz_seq(1)).await.is_err());
    let mut rest = Vec::new();
    wire.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty());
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
    let (fault, error) = mpsc::unbounded_channel();
    let mut peer = running_reset_transport(
        harness,
        wire,
        FaultReader {
            inner: reader,
            error,
        },
        writer,
    )
    .await;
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

#[rstest]
#[tokio::test(flavor = "local", start_paused = true)]
async fn running_session_reset_holds_app_sends_and_gap_fills_the_ack_range(
    #[values(None, Some(1))] next_expected: Option<SeqNum>,
) {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.enable_next_expected_msg_seq_num = true;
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
    assert_matches!(logon.try_as_admin(), Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true) && l.next_expected_msg_seq_num == Some(1));
    time::advance(Duration::from_secs(2)).await;
    task::yield_now().await;
    peer.assert_silent();
    peer.send(&test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        0,
        Some(true),
        next_expected,
    ))
    .await;
    if next_expected.is_some() {
        let gap = peer.read().await;
        assert_eq!(gap.msg_seq_num(), 1);
        assert_eq!(gap.poss_dup_flag(), Some(true));
        assert_matches!(gap.try_as_admin(), Some(AdminBase::SequenceReset(s)) if s.gap_fill_flag == Some(true) && s.new_seq_no == 2);
    }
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
