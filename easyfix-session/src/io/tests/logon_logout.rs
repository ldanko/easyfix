use std::{
    assert_matches,
    borrow::Cow,
    cell::Cell,
    io::{Error, ErrorKind},
    num::NonZeroU16,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
    time::Duration,
};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::{Body, Message};
use rstest::rstest;
use tokio::{
    io::{self, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::mpsc::error::TryRecvError,
    task, time,
};

use super::{
    harness::{FaultReader, TestEvent, build_harness, build_harness_with_settings},
    reset_peer::{gated_reset_peer, running_reset_transport},
    wire::{build_peer_logon, logon_handshake, read_lone_message},
};
use crate::{
    application::{
        EndContext, InputAction, IoOperation, SessionEndReason, Termination, TimeoutKind,
    },
    initiator::SessionStart,
    io::{ControlMsg, SessionOpening},
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{
        self, SessionEndSnapshot, TerminationSnapshot, as_admin, nz_seq, read_one_message,
    },
};

/// A first `Logon<A>` refused by the engine flushes its wire replies before
/// closing immediately without waiting on a Logout ACK, and emits
/// `on_session_end` without `on_admin_msg_in` or `on_session_ready`.
#[tokio::test(flavor = "local", start_paused = true)]
async fn refused_first_logon_flushes_output_and_ends_without_session_ready() {
    let harness = build_harness();
    let (server, mut peer) = io::duplex(8192);
    let (reader, writer) = io::split(server);
    let started = time::Instant::now();
    let (task, mut events, _control) =
        harness.spawn_acceptor(reader, writer, build_peer_logon(1, -1));
    task.await.unwrap();
    assert_eq!(
        time::Instant::now(),
        started,
        "no Logout acknowledgement wait"
    );
    let mut buffer = Vec::new();
    let reject = read_one_message(&mut peer, &mut buffer).await;
    assert_eq!(SessionMessage::msg_type(&*reject), MsgTypeBase::Reject);
    assert_eq!(reject.header.msg_seq_num, 1);
    let logout = read_one_message(&mut peer, &mut buffer).await;
    assert_matches!(as_admin(&logout), AdminBase::Logout(l) if l.text.is_some());
    assert_eq!(logout.header.msg_seq_num, 2);
    assert!(buffer.is_empty());
    assert_eq!(peer.read(&mut [0u8; 1]).await.unwrap(), 0);
    assert_matches!(
        events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::InvalidLogonState),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    assert_matches!(events.try_recv(), Err(TryRecvError::Disconnected));
}

enum PendingWriteFailure {
    Error,
    Stall(Pin<Box<time::Sleep>>),
}

/// Fail once after writing one byte, then allow subsequent writes to succeed.
struct FailAfterPrefix<W> {
    inner: W,
    armed: Rc<Cell<bool>>,
    stall_for: Option<Duration>,
    failure: Option<PendingWriteFailure>,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for FailAfterPrefix<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.armed.replace(false) {
            let result = Pin::new(&mut this.inner).poll_write(cx, &buf[..1]);
            match result {
                Poll::Pending => this.armed.set(true),
                Poll::Ready(Ok(1)) => {
                    this.failure = Some(match this.stall_for {
                        Some(delay) => PendingWriteFailure::Stall(Box::pin(time::sleep(delay))),
                        None => PendingWriteFailure::Error,
                    });
                }
                _ => panic!("failed to write the injected partial frame: {result:?}"),
            }
            return result;
        }
        if let Some(failure) = &mut this.failure {
            match failure {
                PendingWriteFailure::Error => {
                    this.failure = None;
                    return Poll::Ready(Err(Error::new(ErrorKind::BrokenPipe, "injected failure")));
                }
                PendingWriteFailure::Stall(deadline) => {
                    if deadline.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    this.failure = None;
                }
            }
        }
        Pin::new(&mut this.inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[rstest]
#[tokio::test(flavor = "local")]
async fn first_logon_write_failure_retains_logon_context_and_original_error(
    #[values(false, true)] initiator: bool,
) {
    let mut harness = build_harness();
    harness.handler.inspect_end(|end| {
        let Termination::IoError { operation, error } = &end.termination else {
            panic!("expected original write error: {end:?}");
        };
        assert_eq!(*operation, IoOperation::Write);
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        assert_eq!(error.to_string(), "injected failure");
    });
    let (server, mut peer) = io::duplex(8192);
    let (reader, writer) = io::split(server);
    let writer = FailAfterPrefix {
        inner: writer,
        armed: Rc::new(Cell::new(true)),
        stall_for: None,
        failure: None,
    };
    let opening = if initiator {
        SessionOpening::SendLogon(SessionStart::Resume)
    } else {
        SessionOpening::FirstMessage(Ok(build_peer_logon(1, 30)))
    };
    let (task, mut events, _control) = harness.spawn(opening, reader, writer);
    if !initiator {
        assert_matches!(
            events.recv().await.unwrap(),
            TestEvent::AdminMsgIn(MsgTypeBase::Logon)
        );
    }
    assert_matches!(
        events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Logon,
            termination: TerminationSnapshot::IoError {
                operation: IoOperation::Write,
                kind: ErrorKind::BrokenPipe
            },
            reset_unconfirmed: false,
        })
    );
    task.await.unwrap();
    let mut bytes = Vec::new();
    peer.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes.len(), 1);
    assert_matches!(events.try_recv(), Err(TryRecvError::Disconnected));
}

#[rstest]
#[tokio::test(flavor = "local")]
async fn local_logout_retains_context_when_peer_closes_or_read_fails(
    #[values(false, true)] fail_read: bool,
) {
    let harness = build_harness();
    let (server, wire) = io::duplex(8192);
    let (reader, writer) = io::split(server);
    let (fault_reader, fault) = FaultReader::new(reader);
    let mut peer = running_reset_transport(harness, wire, fault_reader, writer).await;
    peer.control
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: false,
        })
        .await
        .unwrap();
    assert_matches!(peer.read().await.try_as_admin(), Some(AdminBase::Logout(_)));
    if fail_read {
        fault.send(ErrorKind::ConnectionReset).unwrap();
    } else {
        peer.wire.shutdown().await.unwrap();
    }
    let expected = SessionEndSnapshot::ended(
        EndContext::LocalLogout,
        if fail_read {
            TerminationSnapshot::IoError {
                operation: IoOperation::Read,
                kind: ErrorKind::ConnectionReset,
            }
        } else {
            TerminationSnapshot::PeerClose
        },
    );
    assert_matches!(peer.events.recv().await.unwrap(), TestEvent::SessionEnd(end) if end == expected);
    peer.task.await.unwrap();
}

#[tokio::test(flavor = "local")]
async fn local_logout_write_failure_retains_context() {
    let (mut peer, mut gate) = gated_reset_peer(test_helpers::default_session_settings()).await;
    gate.armed.set(true);
    peer.control
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: false,
        })
        .await
        .unwrap();
    let pending = gate.entered.recv().await.unwrap();
    assert_matches!(
        Message::from_bytes(&pending).unwrap().try_as_admin(),
        Some(AdminBase::Logout(_))
    );
    gate.release.send(Err(ErrorKind::BrokenPipe)).unwrap();
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::LocalLogout,
            termination: TerminationSnapshot::IoError {
                operation: IoOperation::Write,
                kind: ErrorKind::BrokenPipe
            },
            reset_unconfirmed: false,
        })
    );
    peer.task.await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "local", start_paused = true)]
async fn terminating_write_failure_stops_output_and_skips_peer_close_wait(
    #[values(true, false)] app_logout: bool,
    #[values(false, true)] write_timeout: bool,
) {
    let budget = Duration::from_secs(1);
    let mut settings = test_helpers::default_session_settings();
    settings.write_timeout = budget;
    settings.auto_disconnect_after_no_logout = Duration::from_secs(10);
    let mut harness = build_harness_with_settings(settings);
    if app_logout {
        harness.handler.stage_then_logout();
    }
    let (server, mut peer) = io::duplex(8192);
    let (reader, writer) = io::split(server);
    let armed = Rc::new(Cell::new(false));
    let writer = FailAfterPrefix {
        inner: writer,
        armed: armed.clone(),
        // Recover just after the first write times out. A
        // second write would succeed within its own budget.
        stall_for: write_timeout.then_some(budget + Duration::from_millis(1)),
        failure: None,
    };
    let (session_task, mut events, _control) =
        harness.spawn_acceptor(reader, writer, build_peer_logon(1, 30));
    logon_handshake(&mut peer, &mut events).await;

    armed.set(true);
    let started_at = time::Instant::now();
    let request = if app_logout {
        test_helpers::serialize_message(&test_helpers::new_order_single(2))
    } else {
        test_helpers::logout_bytes(2)
    };
    peer.write_all(&request).await.unwrap();
    if app_logout {
        assert_matches!(events.recv().await.unwrap(), TestEvent::AppMsgIn);
    } else {
        assert_matches!(
            events.recv().await.unwrap(),
            TestEvent::AdminMsgIn(MsgTypeBase::Logout)
        );
    }
    let expected_reason = SessionEndSnapshot::ended(
        if app_logout {
            EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect)
        } else {
            EndContext::RemoteLogout
        },
        TerminationSnapshot::IoError {
            operation: IoOperation::Write,
            kind: if write_timeout {
                ErrorKind::TimedOut
            } else {
                ErrorKind::BrokenPipe
            },
        },
    );
    assert_matches!(
        events.recv().await.unwrap(),
        TestEvent::SessionEnd(reason) if reason == expected_reason
    );
    assert_eq!(
        started_at.elapsed(),
        if write_timeout {
            budget
        } else {
            Duration::ZERO
        },
        "no second write budget or peer-close wait is allowed"
    );
    session_task.await.unwrap();

    // Keep the peer open until the session ends. The only
    // output is the prefix written before the failure.
    let mut received = Vec::new();
    peer.read_to_end(&mut received).await.unwrap();
    assert_eq!(received, b"8");
    assert_matches!(events.try_recv(), Err(TryRecvError::Disconnected));
}

#[tokio::test(flavor = "local")]
async fn acceptor_logon_handshake() {
    let harness = build_harness();
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let first_msg = build_peer_logon(1, 30);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, first_msg);

    // Admin callback fires while the first Logon is processed,
    // before the Logon response is flushed and SessionReady runs.
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );

    // Client reads Logon response
    let response = read_lone_message(&mut client_io).await;
    assert_eq!(SessionMessage::msg_type(&*response), MsgTypeBase::Logon);
    assert_eq!(response.sender_comp_id().as_utf8(), "SENDER");
    assert_eq!(response.target_comp_id().as_utf8(), "TARGET");

    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::SessionReady);

    // Trigger disconnect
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

    // No further events should have been emitted.
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}

#[tokio::test(flavor = "local")]
async fn initiator_logon_handshake() {
    let harness = build_harness();
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_initiator(server_reader, server_writer);

    // Client reads the Logon request sent by the initiator
    let logon_request = read_lone_message(&mut client_io).await;
    assert_eq!(
        SessionMessage::msg_type(&*logon_request),
        MsgTypeBase::Logon
    );

    // SessionReady fires after Logon request is flushed, before
    // any peer response arrives.
    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::SessionReady);

    // Client writes a Logon response back to the session
    client_io
        .write_all(&test_helpers::logon_bytes(1, 30))
        .await
        .unwrap();

    // Session processes Logon response and fires the admin callback.
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );

    // Trigger disconnect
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

    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}

/// A peer's Logout is acknowledged, and then the connection is the
/// peer's to close: the session stays up until the peer's EOF and ends
/// with `RemoteLogout` and `PeerClose` only then (FIX Session Layer Section 4.6,
/// Figure 9; Test Cases Scenario 13(b)). Whatever the peer sends in the
/// meantime is not read as FIX - the exchange is complete.
#[tokio::test(flavor = "local")]
async fn peer_logout_closes_session_gracefully() {
    let harness = build_harness();
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let first_msg = build_peer_logon(1, 30);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, first_msg);

    logon_handshake(&mut client_io, &mut events_rx).await;

    // Client sends Logout (seq 2)
    client_io
        .write_all(&test_helpers::logout_bytes(2))
        .await
        .unwrap();

    // Server should send Logout response
    let logout_response = read_lone_message(&mut client_io).await;
    assert_eq!(
        SessionMessage::msg_type(&*logout_response),
        MsgTypeBase::Logout
    );

    // Inbound Logout fires AdminMsgIn before the engine reacts
    // (sends Logout response). The application could decline at
    // this point - `TestHandler` always Accepts.
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logout)
    );

    // The session has not ended: the close is the peer's move.
    // A stray Heartbeat after the exchange is discarded unread.
    client_io
        .write_all(&test_helpers::heartbeat_bytes(3))
        .await
        .unwrap();
    task::yield_now().await;
    assert!(!session_task.is_finished());
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Empty));

    // The peer closes; that is what ends the session.
    client_io.shutdown().await.unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::RemoteLogout,
            termination: TerminationSnapshot::PeerClose,
            reset_unconfirmed: false
        })
    );

    session_task.await.unwrap();

    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}

/// A peer that never closes after its Logout was acknowledged is cut off
/// once `auto_disconnect_after_no_logout` expires, with the reason naming
/// the peer's failure (Test Cases Scenario 13(b): "If max exceeded,
/// disconnect and generate an error condition").
#[tokio::test(flavor = "local", start_paused = true)]
async fn peer_logout_without_close_ends_with_the_remote_logout_timeout() {
    let harness = build_harness();
    let budget = test_helpers::default_session_settings().auto_disconnect_after_no_logout;
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let first_msg = build_peer_logon(1, 30);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, first_msg);

    logon_handshake(&mut client_io, &mut events_rx).await;

    client_io
        .write_all(&test_helpers::logout_bytes(2))
        .await
        .unwrap();
    let logout_response = read_lone_message(&mut client_io).await;
    assert_eq!(
        SessionMessage::msg_type(&*logout_response),
        MsgTypeBase::Logout
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logout)
    );
    let acknowledged_at = time::Instant::now();

    // The peer holds the connection open; the paused clock jumps
    // to the only armed timer, the close deadline.
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::RemoteLogout,
            termination: TerminationSnapshot::Timeout(TimeoutKind::PeerClose),
            reset_unconfirmed: false
        })
    );
    assert_eq!(acknowledged_at.elapsed(), budget);
    session_task.await.unwrap();

    // Nothing but the acknowledgement went out.
    let mut rest = Vec::new();
    client_io.read_to_end(&mut rest).await.unwrap();
    assert!(
        rest.is_empty(),
        "unexpected bytes after the Logout: {rest:?}"
    );
}

/// When `auto_disconnect_after_no_logout` overflows the clock (`Duration::MAX`),
/// acknowledging the peer's `Logout<5>` must still enter `await_peer_close` and
/// wait indefinitely for the Logout initiator to close TCP (FIX Session Layer
/// §4.6, Figure 9; `EFX-11`) rather than closing immediately.
#[tokio::test(flavor = "local", start_paused = true)]
async fn peer_logout_with_unbounded_close_budget_waits_for_peer_eof() {
    let harness = build_harness_with_settings(SessionSettings {
        auto_disconnect_after_no_logout: Duration::MAX,
        ..Default::default()
    });
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let first_msg = build_peer_logon(1, 30);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, first_msg);

    logon_handshake(&mut client_io, &mut events_rx).await;

    client_io
        .write_all(&test_helpers::logout_bytes(2))
        .await
        .unwrap();
    let logout_response = read_lone_message(&mut client_io).await;
    assert_eq!(
        SessionMessage::msg_type(&*logout_response),
        MsgTypeBase::Logout
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logout)
    );

    // Neither arbitrary elapsed time nor stray post-Logout bytes end the wait
    // or advance `NextNumIn` before the peer closes TCP.
    client_io
        .write_all(&test_helpers::heartbeat_bytes(3))
        .await
        .unwrap();
    time::advance(Duration::from_secs(3600)).await;
    task::yield_now().await;
    assert!(!session_task.is_finished());
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Empty));

    client_io.shutdown().await.unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::RemoteLogout,
            termination: TerminationSnapshot::PeerClose,
            reset_unconfirmed: false,
        })
    );

    let storage = session_task.await.unwrap();
    assert_eq!(storage.next_target_msg_seq_num().get(), 3);
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}

/// Scenario 13(b) starts the peer-close wait *after* our `Logout<5>`
/// acknowledgement is written to TCP, so a slow acknowledgement write does not
/// consume the peer's close budget before it can receive the ACK.
#[tokio::test(flavor = "local", start_paused = true)]
async fn peer_close_budget_starts_after_logout_ack_write() {
    let budget = Duration::from_secs(5);
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.auto_disconnect_after_no_logout = budget;
    settings.write_timeout = Duration::from_secs(20);
    let (mut peer, mut gate) = gated_reset_peer(settings).await;
    gate.armed.set(true);

    peer.send(&test_helpers::logout(2)).await;
    gate.entered.recv().await.expect("Logout ACK write entered");
    time::advance(budget * 2).await;
    gate.release.send(Ok(())).expect("finish Logout ACK write");
    let ack = peer.read().await;
    assert_eq!(SessionMessage::msg_type(&*ack), MsgTypeBase::Logout);
    assert_matches!(
        peer.events.recv().await.expect("Logout callback"),
        TestEvent::AdminMsgIn(MsgTypeBase::Logout)
    );
    let ack_written_at = time::Instant::now();

    time::advance(Duration::from_secs(4)).await;
    task::yield_now().await;
    assert!(
        !peer.task.is_finished(),
        "full post-ACK peer-close budget must remain available"
    );
    assert_matches!(peer.events.try_recv(), Err(TryRecvError::Empty));

    time::advance(Duration::from_secs(1)).await;
    assert_matches!(
        peer.events.recv().await.expect("session end"),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::RemoteLogout,
            termination: TerminationSnapshot::Timeout(TimeoutKind::PeerClose),
            reset_unconfirmed: false,
        })
    );
    peer.task.await.expect("session task completes");
    assert_eq!(ack_written_at.elapsed(), budget);
}

/// Even with `auto_disconnect_after_no_logout = Duration::ZERO`, acknowledging
/// the peer's `Logout<5>` flushes our `Logout<5>` ACK before polling timeouts
/// and honors an already-closed peer socket (`Termination::PeerClose`) ahead of
/// `Timeout(PeerClose)`.
#[tokio::test(flavor = "local", start_paused = true)]
async fn peer_logout_with_zero_close_budget_flushes_ack_and_honors_ready_eof() {
    let harness = build_harness_with_settings(SessionSettings {
        heartbeat_interval: None,
        auto_disconnect_after_no_logout: Duration::ZERO,
        ..Default::default()
    });
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 0));

    logon_handshake(&mut client_io, &mut events_rx).await;

    client_io
        .write_all(&test_helpers::logout_bytes(2))
        .await
        .unwrap();
    client_io.shutdown().await.unwrap();

    let ack = read_lone_message(&mut client_io).await;
    assert_eq!(SessionMessage::msg_type(&*ack), MsgTypeBase::Logout);
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logout)
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::RemoteLogout,
            termination: TerminationSnapshot::PeerClose,
            reset_unconfirmed: false,
        })
    );
    session_task.await.unwrap();
}

/// An application that stages a message and *then* returns
/// `InputAction::Logout { disconnect: true }` staged that message first,
/// so it must reach the peer first. `fix_service` answers an
/// anti-flooding penalty exactly this way: a BusinessMessageReject
/// explaining the breach, then the Logout that enacts it.
///
/// The two travel different queues - the app send lands in `app_rx`,
/// drained by the event select, while the engine's Logout lands in
/// `admin_output`, flushed at the top of the loop - and the disconnect
/// check sits between them. Without the terminating-iteration drain the
/// Logout overtakes the staged message, which then goes to
/// `archive_user_send` and waits for a `ResendRequest` that a disconnected
/// peer will never send.
#[tokio::test(flavor = "local")]
async fn app_message_staged_before_logout_reaches_peer_first() {
    let mut harness = build_harness();
    harness.handler.stage_then_logout();
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let first_msg = build_peer_logon(1, 30);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, first_msg);

    logon_handshake(&mut client_io, &mut events_rx).await;

    // Drives `on_app_msg_in`, which stages a message and asks for
    // a disconnecting Logout in the same dispatch.
    client_io
        .write_all(&test_helpers::serialize_message(
            &test_helpers::new_order_single(2),
        ))
        .await
        .unwrap();

    let mut buf = Vec::new();
    let staged = read_one_message(&mut client_io, &mut buf).await;
    assert_matches!(
        *staged.body,
        Body::NewOrderSingle(_),
        "the staged app message must precede the Logout it was staged before"
    );

    let logout = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(SessionMessage::msg_type(&*logout), MsgTypeBase::Logout);

    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::AppMsgIn);
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );

    session_task.await.unwrap();

    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}

/// Scenario 12 starts the reply budget after Logout is sent, even when its
/// write takes longer than that budget. No reply ends the session at the
/// deadline with a `LogoutResponse` timeout (Session Layer Section 4.6.2).
#[tokio::test(flavor = "local", start_paused = true)]
async fn logout_without_response_ends_with_logout_timeout() {
    let budget = Duration::from_secs(5);
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.auto_disconnect_after_no_logout = budget;
    settings.write_timeout = Duration::from_secs(20);
    let (mut peer, mut gate) = gated_reset_peer(settings).await;
    gate.armed.set(true);

    // Local logout request; the peer never acknowledges.
    peer.control
        .send(ControlMsg::Logout {
            disconnect: false,
            session_status: None,
            text: None,
        })
        .await
        .expect("request Logout");
    gate.entered.recv().await.expect("Logout write entered");
    time::advance(budget * 2).await;
    gate.release.send(Ok(())).expect("finish Logout write");
    let logout = peer.read().await;
    assert_eq!(SessionMessage::msg_type(&*logout), MsgTypeBase::Logout);
    let sent_at = time::Instant::now();

    time::advance(Duration::from_secs(4)).await;
    task::yield_now().await;
    assert!(
        !peer.task.is_finished(),
        "the full ACK budget must be available"
    );
    assert_matches!(peer.events.try_recv(), Err(TryRecvError::Empty));
    time::advance(Duration::from_secs(1)).await;

    assert_matches!(
        peer.events.recv().await.expect("session end"),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::LogoutResponse)),
            termination: TerminationSnapshot::Timeout(TimeoutKind::LogoutResponse),
            reset_unconfirmed: false
        })
    );

    peer.task.await.expect("session task completes");
    assert_eq!(sent_at.elapsed(), budget);
    assert_matches!(peer.events.try_recv(), Err(TryRecvError::Disconnected));
    let mut rest = Vec::new();
    peer.wire
        .read_to_end(&mut rest)
        .await
        .expect("read closed connection");
    assert!(peer.buffer.is_empty() && rest.is_empty());
}

/// Application refusal of the acceptor's opening `Logon<A>` flushes its wire
/// replies, closes immediately without waiting on a timeout, and never emits
/// `SessionReady` (engine tests cover the full `InputAction` / preserve matrix).
#[tokio::test(flavor = "local", start_paused = true)]
async fn acceptor_application_refused_first_logon_closes_without_session_ready() {
    let mut harness = build_harness();
    harness.handler.on_admin_msg_in(|_| InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: Some(Cow::Borrowed(fix_str!("Bad credentials"))),
        tag: Some(554),
    });

    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let started = time::Instant::now();
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 30));

    let storage = session_task.await.unwrap();
    assert_eq!(started.elapsed(), Duration::ZERO);

    let mut rbuf = Vec::new();
    let reject = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(reject.msg_seq_num(), 1);
    assert_eq!(SessionMessage::msg_type(&*reject), MsgTypeBase::Reject);
    let logout = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(logout.msg_seq_num(), 2);
    assert_matches!(
        as_admin(&logout),
        AdminBase::Logout(l) if l.text.as_deref() == Some(fix_str!("Bad credentials"))
    );
    let mut rest = Vec::new();
    client_io.read_to_end(&mut rest).await.unwrap();
    assert!(rbuf.is_empty() && rest.is_empty());
    assert_eq!(storage.next_sender_msg_seq_num().get(), 3);
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}

/// Refusing the peer's opening `Logon<A>` response on the initiator closes
/// immediately, keeps pre-Logon staged application messages off the wire, and
/// archives them in `finish_staged_sends` (engine tests cover the `InputAction`
/// matrix).
#[tokio::test(flavor = "local", start_paused = true)]
async fn initiator_application_refused_logon_response_closes_immediately_and_archives_staged_app() {
    let mut harness = build_harness();
    let sender = harness.sender.clone();
    harness.handler.on_admin_msg_in(|_| InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: Some(Cow::Borrowed(fix_str!("Peer rejected"))),
        tag: None,
    });

    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_initiator(server_reader, server_writer);

    let mut rbuf = Vec::new();
    let logon = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(SessionMessage::msg_type(&*logon), MsgTypeBase::Logon);
    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::SessionReady);

    sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    let decided_at = time::Instant::now();
    client_io
        .write_all(&test_helpers::logon_bytes(1, 30))
        .await
        .unwrap();

    let mut storage = session_task.await.unwrap();
    assert_eq!(decided_at.elapsed(), Duration::ZERO);

    let reject = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(reject.msg_seq_num(), 2);
    assert_eq!(SessionMessage::msg_type(&*reject), MsgTypeBase::Reject);
    let logout = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(logout.msg_seq_num(), 3);
    assert_matches!(
        as_admin(&logout),
        AdminBase::Logout(l) if l.text.as_deref() == Some(fix_str!("Peer rejected"))
    );
    let mut rest = Vec::new();
    client_io.read_to_end(&mut rest).await.unwrap();
    assert!(
        rbuf.is_empty() && rest.is_empty(),
        "pre-Logon staged app message must not reach the wire"
    );

    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
    assert_eq!(storage.next_sender_msg_seq_num().get(), 5);
    let archived = Message::from_bytes(storage.fetch(nz_seq(4), nz_seq(4)).await.unwrap()).unwrap();
    assert_matches!(*archived.body, Body::NewOrderSingle(_));

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}

/// An initiator awaiting its `Logon<A>` response times out at
/// `auto_disconnect_after_no_logon_response` without sending any keep-alive
/// traffic (`Heartbeat<0>` / `TestRequest<1>`) before EOF - both when
/// heartbeats are disabled and when `heartbeat_interval` is shorter than the
/// logon budget.
#[rstest]
#[case::no_heartbeat(None)]
#[case::heartbeat_shorter_than_logon_budget(Some(1))]
#[tokio::test(flavor = "local", start_paused = true)]
async fn initiator_unanswered_logon_times_out_without_keep_alive_traffic(
    #[case] heartbeat_secs: Option<u16>,
) {
    let budget = Duration::from_secs(3);
    let harness = build_harness_with_settings(SessionSettings {
        heartbeat_interval: heartbeat_secs.map(|secs| NonZeroU16::new(secs).unwrap()),
        auto_disconnect_after_no_logon_response: budget,
        ..Default::default()
    });
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, _control_tx) =
        harness.spawn_initiator(server_reader, server_writer);

    let mut rbuf = Vec::new();
    let logon = read_one_message(&mut client_io, &mut rbuf).await;
    assert_eq!(SessionMessage::msg_type(&*logon), MsgTypeBase::Logon);
    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::SessionReady);
    let started = time::Instant::now();

    let mut rest = Vec::new();
    time::timeout(Duration::from_secs(5), client_io.read_to_end(&mut rest))
        .await
        .expect("initiator must close at the logon deadline")
        .unwrap();
    assert!(
        rbuf.is_empty() && rest.is_empty(),
        "no keep-alive traffic may leak before the Logon response"
    );
    assert_eq!(started.elapsed(), budget);
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::Logon)),
            termination: TerminationSnapshot::Timeout(TimeoutKind::Logon),
            reset_unconfirmed: false,
        })
    );
    session_task.await.unwrap();
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}

/// Non-draining disconnect wiring: staging an application message and returning
/// `InputAction::Disconnect` keeps it off the wire and archives it in
/// `finish_staged_sends` (engine tests cover the full `accepts_app_sends` /
/// `DrainAppThenAdmin` matrix).
#[tokio::test(flavor = "local", start_paused = true)]
async fn input_action_disconnect_does_not_drain_staged_app_sends() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut harness = build_harness_with_settings(settings);
    harness.handler.on_app_msg_in(|_, sender| {
        if let Some(sender) = sender {
            sender
                .send(test_helpers::new_order_single_with_empty_header())
                .unwrap();
        }
        InputAction::Disconnect
    });
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (task, mut events_rx, _control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 0));

    logon_handshake(&mut client_io, &mut events_rx).await;

    client_io
        .write_all(&test_helpers::serialize_message(
            &test_helpers::new_order_single(2),
        ))
        .await
        .unwrap();

    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::AppMsgIn);
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    let mut storage = task.await.unwrap();

    let mut trailing = Vec::new();
    client_io.read_to_end(&mut trailing).await.unwrap();
    assert!(
        trailing.is_empty(),
        "InputAction::Disconnect must not drain staged app sends"
    );
    let archived = Message::from_bytes(storage.fetch(nz_seq(2), nz_seq(2)).await.unwrap()).unwrap();
    assert_matches!(*archived.body, Body::NewOrderSingle(_));
}

/// Non-disconnecting control messages (`ResetRunningSession`, `Logout` with
/// `disconnect: false`) arriving during `await_peer_close` are harmless
/// no-ops: the wait continues discarding stray peer bytes until EOF and ends
/// with `RemoteLogout` / `PeerClose`.
#[tokio::test(flavor = "local", start_paused = true)]
async fn await_peer_close_ignores_non_disconnecting_controls_and_waits_for_eof() {
    let harness = build_harness();
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 30));

    logon_handshake(&mut client_io, &mut events_rx).await;

    client_io
        .write_all(&test_helpers::logout_bytes(2))
        .await
        .unwrap();
    let logout_ack = read_lone_message(&mut client_io).await;
    assert_eq!(SessionMessage::msg_type(&*logout_ack), MsgTypeBase::Logout);
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logout)
    );

    // Send stray bytes, then interrupt `discard_until_closed` with both
    // non-disconnecting controls.
    client_io
        .write_all(&test_helpers::heartbeat_bytes(3))
        .await
        .unwrap();
    task::yield_now().await;

    control_tx
        .send(ControlMsg::ResetRunningSession)
        .await
        .unwrap();
    control_tx
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: false,
        })
        .await
        .unwrap();
    task::yield_now().await;

    assert!(
        !session_task.is_finished(),
        "non-disconnecting controls must not terminate await_peer_close"
    );
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Empty));

    // Send more stray bytes, then close transport.
    client_io
        .write_all(&test_helpers::heartbeat_bytes(4))
        .await
        .unwrap();
    client_io.shutdown().await.unwrap();

    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::RemoteLogout,
            termination: TerminationSnapshot::PeerClose,
            reset_unconfirmed: false,
        })
    );
    let storage = session_task.await.unwrap();
    assert_eq!(storage.next_target_msg_seq_num().get(), 3);
    assert_matches!(events_rx.try_recv(), Err(TryRecvError::Disconnected));
}
