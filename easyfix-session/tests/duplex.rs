//! End-to-end duplex integration tests for `easyfix-session`.
//!
//! Every test here drives a real [`Initiator`] <-> [`Acceptor`] pair through
//! the public API over paired [`tokio::io::duplex`] streams.

use std::{
    assert_matches, borrow::Cow, cell::RefCell, io::ErrorKind, num::NonZeroUsize, rc::Rc,
    time::Duration,
};

use common::{
    DuplexEvent, DuplexHandlerResult, HandlerControls, NamedInitiator, ObservedStorage,
    RecordingObserver, SessionEndSnapshot, StorageSnapshot, TEST_PEER_ADDR, TEST_TIMEOUT,
    TerminationSnapshot, acceptor_session_id, build_session_settings, connect_named_initiator,
    duplex_handler, duplex_pair, duplex_pair_with_storage, initiator_session_id,
    new_order_single_with_empty_header, recv_event, wait_for_session_end, wait_for_session_end_of,
    wait_for_session_ready, wait_until,
};
use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::{FixString, NonZeroSeqNum, SeqNum},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_session::{
    Acceptor, AcceptorError, EndContext, InMemoryStorage, Initiator, IoOperation, MessagesStorage,
    SendError, SessionContext, SessionEndReason, SessionId, ShutdownMode,
};
use easyfix_test_messages::{Body, Message};
use tokio::{
    io::{self, split},
    sync::mpsc,
    task::{spawn_local, yield_now},
    time::{self, timeout},
};

#[path = "common/fixtures.rs"]
mod common;

fn is_new_order_single(msg: &Message) -> bool {
    matches!(&*msg.body, Body::NewOrderSingle(_))
}

fn order_with_cl_ord_id(id: String) -> Box<Message> {
    let mut msg = new_order_single_with_empty_header();
    let Body::NewOrderSingle(order) = &mut *msg.body else {
        unreachable!("order fixture");
    };
    order.cl_ord_id = FixString::from_ascii_lossy(id.into_bytes());
    msg
}

fn assert_snapshot_counts(snapshot: &Rc<RefCell<StorageSnapshot>>, sender: SeqNum, target: SeqNum) {
    let state = snapshot.borrow();
    assert_eq!(state.sender.get(), sender);
    assert_eq!(state.target.get(), target);
}

async fn expect_admin(
    events: &mut mpsc::UnboundedReceiver<DuplexEvent>,
    kind: MsgTypeBase,
) -> Box<Message> {
    let DuplexEvent::AdminMsgIn(_, msg) = recv_event(events).await else {
        panic!("expected admin callback");
    };
    assert_eq!(SessionMessage::msg_type(&*msg), kind);
    msg
}

async fn collect_session_ends(
    rx: &mut mpsc::UnboundedReceiver<DuplexEvent>,
    count: usize,
) -> Vec<(SessionId, SessionEndSnapshot)> {
    let mut ends = Vec::new();
    while ends.len() < count {
        if let DuplexEvent::SessionEnd(sid, reason) = recv_event(rx).await {
            ends.push((sid, reason));
        }
    }
    ends
}

async fn connect_two_sessions() -> (
    Acceptor<Message, InMemoryStorage, impl AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult>,
    mpsc::UnboundedReceiver<DuplexEvent>,
    NamedInitiator<impl AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult>,
    NamedInitiator<impl AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult>,
) {
    let (acc_tx, mut acc_rx) = mpsc::unbounded_channel();
    let acceptor = Acceptor::<Message, InMemoryStorage, _>::new(duplex_handler(
        acc_tx,
        HandlerControls::default(),
    ));
    let a = connect_named_initiator(
        &acceptor,
        &mut acc_rx,
        fix_str!("TARGET_A"),
        build_session_settings(30),
        8192,
    )
    .await;
    let b = connect_named_initiator(
        &acceptor,
        &mut acc_rx,
        fix_str!("TARGET_B"),
        build_session_settings(30),
        8192,
    )
    .await;
    (acceptor, acc_rx, a, b)
}

// ---------------------------------------------------------------------------
// Basic lifecycle: Logon -> message exchange -> Logout
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn logon_message_exchange_logout() {
    let mut pair = duplex_pair(build_session_settings(30), build_session_settings(30));
    let conn = pair.connect(8192).await;

    conn.ini_sender
        .send(new_order_single_with_empty_header())
        .expect("sender.send");

    let event = wait_until(&mut pair.acc_events, |e| {
        matches!(e, DuplexEvent::AppMsgIn(..))
    })
    .await;
    assert_matches!(event, DuplexEvent::AppMsgIn(_, msg) if is_new_order_single(&msg));

    pair.initiator
        .logout(None, None, false)
        .await
        .expect("logout");

    assert_eq!(
        wait_for_session_end(&mut pair.ini_events).await,
        SessionEndSnapshot::ended(EndContext::LocalLogout, TerminationSnapshot::LocalClose)
    );
    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::ended(EndContext::RemoteLogout, TerminationSnapshot::PeerClose)
    );

    conn.join().await;
}

// ---------------------------------------------------------------------------
// Running-session sequence number reset (both directions)
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "local", start_paused = true)]
async fn in_session_reset_converges_both_engines() {
    let mut settings = build_session_settings(1);
    settings.heartbeat_interval = None;
    let (acc_storage, acc_snapshot) = ObservedStorage::new(4096);
    let (ini_storage, ini_snapshot) = ObservedStorage::new(4096);
    let mut pair = duplex_pair_with_storage(settings.clone(), settings, acc_storage, ini_storage);

    let (acc_task, ini_task) = pair.spawn(65536);
    expect_admin(&mut pair.acc_events, MsgTypeBase::Logon).await;
    let DuplexEvent::SessionReady(_, acc_sender) = recv_event(&mut pair.acc_events).await else {
        panic!("expected acceptor sender");
    };
    expect_admin(&mut pair.ini_events, MsgTypeBase::Logon).await;
    let DuplexEvent::SessionReady(_, ini_sender) = recv_event(&mut pair.ini_events).await else {
        panic!("expected initiator sender");
    };

    // The same senders remain valid across both acceptor- and initiator-started resets.
    for from_acceptor in [true, false] {
        if from_acceptor {
            pair.acceptor
                .request_running_session_reset(&acceptor_session_id())
                .await
                .unwrap();
        } else {
            pair.initiator
                .request_running_session_reset()
                .await
                .unwrap();
        }
        let (requester_events, peer_events) = if from_acceptor {
            (&mut pair.acc_events, &mut pair.ini_events)
        } else {
            (&mut pair.ini_events, &mut pair.acc_events)
        };
        let probe = expect_admin(peer_events, MsgTypeBase::TestRequest).await;
        let answer = expect_admin(requester_events, MsgTypeBase::Heartbeat).await;
        assert_matches!(
            (probe.try_as_admin(), answer.try_as_admin()),
            (Some(AdminBase::TestRequest(t)), Some(AdminBase::Heartbeat(h)))
                if h.test_req_id.as_deref() == Some(t.test_req_id.as_ref())
        );
        let request = expect_admin(peer_events, MsgTypeBase::Logon).await;
        let ack = expect_admin(requester_events, MsgTypeBase::Logon).await;
        for msg in [&request, &ack] {
            assert_eq!(msg.msg_seq_num(), 1);
            assert_matches!(
                msg.try_as_admin(),
                Some(AdminBase::Logon(l)) if l.reset_seq_num_flag == Some(true) && l.heart_bt_int == 0
            );
        }
        assert_eq!(request.sender_comp_id(), ack.target_comp_id());
        assert_eq!(request.target_comp_id(), ack.sender_comp_id());
        yield_now().await;
        assert_snapshot_counts(&acc_snapshot, 2, 2);
        assert_snapshot_counts(&ini_snapshot, 2, 2);

        acc_sender
            .send(new_order_single_with_empty_header())
            .unwrap();
        ini_sender
            .send(new_order_single_with_empty_header())
            .unwrap();
        for (events, sid) in [
            (&mut pair.acc_events, initiator_session_id()),
            (&mut pair.ini_events, acceptor_session_id()),
        ] {
            let DuplexEvent::AppMsgIn(_, msg) = recv_event(events).await else {
                panic!("expected order after reset");
            };
            assert_eq!(msg.msg_seq_num(), 2);
            assert!(is_new_order_single(&msg));
            assert_eq!(msg.sender_comp_id(), sid.sender_comp_id());
            assert_eq!(msg.target_comp_id(), sid.target_comp_id());
        }
        assert_snapshot_counts(&acc_snapshot, 3, 3);
        assert_snapshot_counts(&ini_snapshot, 3, 3);
    }

    pair.initiator.disconnect().await.unwrap();
    assert_eq!(
        wait_for_session_end(&mut pair.ini_events).await,
        SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::ended(EndContext::Established, TerminationSnapshot::PeerClose)
    );
    ini_task.await.unwrap().unwrap();
    acc_task.await.unwrap();
    for snapshot in [&acc_snapshot, &ini_snapshot] {
        let state = snapshot.borrow();
        assert_eq!(state.messages.len(), 2);
        let order = Message::from_bytes(&state.messages[&NonZeroSeqNum::new(2).unwrap()]).unwrap();
        assert!(is_new_order_single(&order));
    }
    assert!(pair.acc_events.try_recv().is_err());
    assert!(pair.ini_events.try_recv().is_err());
}

// ---------------------------------------------------------------------------
// Multi-session isolation on one Acceptor
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn multiple_sessions_isolated() {
    let (_acceptor, mut acc_rx, mut a, mut b) = connect_two_sessions().await;

    a.ini_sender
        .send(new_order_single_with_empty_header())
        .expect("sender A send");
    b.ini_sender
        .send(new_order_single_with_empty_header())
        .expect("sender B send");

    let mut seen_a = false;
    let mut seen_b = false;
    while !(seen_a && seen_b) {
        if let DuplexEvent::AppMsgIn(sid, msg) = recv_event(&mut acc_rx).await {
            assert!(is_new_order_single(&msg));
            if sid == a.acc_sid {
                assert!(!seen_a, "session A received a duplicate message");
                seen_a = true;
            } else if sid == b.acc_sid {
                assert!(!seen_b, "session B received a duplicate message");
                seen_b = true;
            } else {
                panic!("AppMsgIn on unknown session: {sid}");
            }
        }
    }

    // Disconnect session A only; session B must remain unaffected.
    a.initiator.disconnect().await.expect("disconnect A");
    assert_eq!(
        wait_for_session_end(&mut a.ini_events).await,
        SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert_eq!(
        wait_for_session_end_of(&mut acc_rx, &a.acc_sid).await,
        SessionEndSnapshot::ended(EndContext::Established, TerminationSnapshot::PeerClose)
    );
    a.join().await;

    b.ini_sender
        .send(new_order_single_with_empty_header())
        .expect("sender B second send");
    let event = wait_until(
        &mut acc_rx,
        |e| matches!(e, DuplexEvent::AppMsgIn(sid, _) if *sid == b.acc_sid),
    )
    .await;
    assert_matches!(
        event,
        DuplexEvent::AppMsgIn(sid, msg) if sid == b.acc_sid && is_new_order_single(&msg)
    );

    b.initiator.disconnect().await.expect("disconnect B");
    assert_eq!(
        wait_for_session_end(&mut b.ini_events).await,
        SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert_eq!(
        wait_for_session_end_of(&mut acc_rx, &b.acc_sid).await,
        SessionEndSnapshot::ended(EndContext::Established, TerminationSnapshot::PeerClose)
    );
    b.join().await;
}

// ---------------------------------------------------------------------------
// Durability: slow-consumer eviction and write-timeout reconnect recovery
// ---------------------------------------------------------------------------

/// When a slow consumer is evicted by the count cap, the still-staged messages
/// are drained to storage with their sequence numbers. Reconnecting the same
/// `Initiator` automatically detects the gap, sends `ResendRequest`, and
/// recovers the entire evicted backlog with `PossDupFlag=Y` and no loss.
#[tokio::test(flavor = "local")]
async fn slow_consumer_eviction_recovers_backlog_on_reconnect() {
    const CAP: usize = 3;
    const K: SeqNum = 20;

    let mut acc_settings = build_session_settings(30);
    acc_settings.max_outbound_queued_messages = Some(NonZeroUsize::new(CAP).unwrap());
    let mut pair = duplex_pair(acc_settings, build_session_settings(30));

    // --- Connection #1: acceptor stages K orders in one burst; count cap evicts. ---
    let conn1 = pair.connect(8192).await;
    for index in 0..K {
        conn1
            .acc_sender
            .send(order_with_cl_ord_id(format!("EVICT{index}")))
            .expect("acceptor app send");
    }

    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::closing(SessionEndReason::SlowConsumer)
    );

    // Drain initiator events until PeerClose; at most the first message could
    // have reached the wire before the post-send cap check tripped.
    let mut delivered_before_eviction: SeqNum = 0;
    loop {
        match recv_event(&mut pair.ini_events).await {
            DuplexEvent::AppMsgIn(_, msg) => {
                assert_eq!(msg.msg_seq_num(), delivered_before_eviction + 2);
                assert_ne!(msg.poss_dup_flag(), Some(true));
                let Body::NewOrderSingle(order) = &*msg.body else {
                    panic!("expected order");
                };
                assert_eq!(
                    order.cl_ord_id.as_bytes(),
                    format!("EVICT{delivered_before_eviction}").as_bytes()
                );
                delivered_before_eviction += 1;
            }
            DuplexEvent::SessionEnd(_, end) => {
                assert_eq!(
                    end,
                    SessionEndSnapshot::ended(
                        EndContext::Established,
                        TerminationSnapshot::PeerClose,
                    )
                );
                break;
            }
            _ => {}
        }
    }
    assert!(
        delivered_before_eviction <= 1,
        "count cap must evict the bulk of the burst before transmission"
    );
    conn1.join().await;

    // --- Connection #2: reconnect; initiator recovers the archived backlog. ---
    let conn2 = pair.connect(65536).await;
    for index in delivered_before_eviction..K {
        let event = wait_until(&mut pair.ini_events, |e| {
            matches!(e, DuplexEvent::AppMsgIn(..))
        })
        .await;
        let DuplexEvent::AppMsgIn(_, msg) = event else {
            unreachable!();
        };
        assert_eq!(msg.msg_seq_num(), index + 2);
        assert_eq!(
            msg.poss_dup_flag(),
            Some(true),
            "recovered order {index} must carry PossDupFlag=Y"
        );
        let Body::NewOrderSingle(order) = &*msg.body else {
            panic!("expected recovered order");
        };
        assert_eq!(
            order.cl_ord_id.as_bytes(),
            format!("EVICT{index}").as_bytes()
        );
    }

    pair.acceptor
        .disconnect(&acceptor_session_id())
        .await
        .expect("acceptor disconnect");
    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert_eq!(
        wait_for_session_end(&mut pair.ini_events).await,
        SessionEndSnapshot::ended(EndContext::Established, TerminationSnapshot::PeerClose)
    );
    conn2.join().await;
}

/// A peer that stops reading must not keep its session occupied indefinitely.
/// Keep the first transport open and parked through a second `Initiator`'s
/// Logon and recovery of the full backlog (both the stalled write and the
/// archived staged orders).
#[tokio::test(flavor = "local", start_paused = true)]
async fn write_timeout_releases_session_for_reconnect_and_resend() {
    const COUNT: SeqNum = 20;
    const PIPE_SIZE: usize = 512;
    let write_timeout = Duration::from_secs(3);

    let mut acc_settings = build_session_settings(1);
    acc_settings.write_timeout = write_timeout;
    // Only the write timeout may release the blocked connection.
    acc_settings.max_outbound_queued_messages = None;
    acc_settings.max_outbound_lag = None;
    let ini_settings = build_session_settings(1);

    let mut pair = duplex_pair(acc_settings, ini_settings.clone());
    let conn1 = pair.connect(PIPE_SIZE).await;

    // Park initiator #1 on the first inbound order so its pipe stays open and
    // unread, stalling the acceptor's write side until `write_timeout`.
    let release_stuck_peer = pair.ini_controls.gate_app_in();

    let started = time::Instant::now();
    for index in 0..COUNT {
        conn1
            .acc_sender
            .send(order_with_cl_ord_id(format!("BLOCKED{index}")))
            .expect("stage order before the timeout");
    }

    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::ended(
            EndContext::Established,
            TerminationSnapshot::IoError {
                operation: IoOperation::Write,
                kind: ErrorKind::TimedOut,
            },
        )
    );
    let sid = acceptor_session_id();
    timeout(TEST_TIMEOUT, pair.acceptor.await_session_closed(&sid))
        .await
        .expect("write timeout must release the session")
        .unwrap();
    timeout(TEST_TIMEOUT, conn1.acc_handle)
        .await
        .expect("blocked acceptor task must finish")
        .unwrap();
    assert_eq!(started.elapsed(), write_timeout);
    assert_eq!(conn1.acc_sender.backlog_len(), 0);
    assert_matches!(
        conn1.acc_sender.send(new_order_single_with_empty_header()),
        Err(SendError::Closed(_))
    );

    // Initiator #1 is still parked with its pipe open and unread. A second
    // Initiator resuming at seq 2 proves neither registry nor storage is held.
    let (ini2_tx, mut ini2_events) = mpsc::unbounded_channel();
    let initiator2 = Initiator::new(
        initiator_session_id(),
        ini_settings,
        duplex_handler(ini2_tx, HandlerControls::default()),
        |_id, max_message_size| {
            let mut storage = InMemoryStorage::new(max_message_size);
            storage
                .set_next_sender_msg_seq_num(NonZeroSeqNum::new(2).unwrap())
                .unwrap();
            storage
                .set_next_target_msg_seq_num(NonZeroSeqNum::new(2).unwrap())
                .unwrap();
            Ok(storage)
        },
    )
    .expect("initiator2 settings valid");
    let (acc_stream, ini_stream) = io::duplex(65536);
    let (acc_r, acc_w) = split(acc_stream);
    let (ini_r, ini_w) = split(ini_stream);
    let acc2_handle = pair.acceptor.run_session(acc_r, acc_w, TEST_PEER_ADDR);
    let ini2_handle = initiator2.run_session(ini_r, ini_w, None);
    let _ = wait_for_session_ready(&mut ini2_events).await;
    let _ = wait_for_session_ready(&mut pair.acc_events).await;

    // Session Test Cases Scenario 8 / Session Layer Section 4.8.3:
    // recover both the interrupted write and the still-staged orders.
    for index in 0..COUNT {
        let event = wait_until(&mut ini2_events, |e| matches!(e, DuplexEvent::AppMsgIn(..))).await;
        let DuplexEvent::AppMsgIn(_, msg) = event else {
            unreachable!();
        };
        assert_eq!(msg.msg_seq_num(), index + 2);
        assert_eq!(msg.poss_dup_flag(), Some(true));
        let Body::NewOrderSingle(order) = &*msg.body else {
            panic!("expected recovered order, got {msg:?}");
        };
        assert_eq!(
            order.cl_ord_id.as_bytes(),
            format!("BLOCKED{index}").as_bytes()
        );
    }

    pair.acceptor.disconnect(&sid).await.unwrap();
    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert_eq!(
        wait_for_session_end(&mut ini2_events).await,
        SessionEndSnapshot::ended(EndContext::Established, TerminationSnapshot::PeerClose)
    );
    timeout(TEST_TIMEOUT, acc2_handle)
        .await
        .expect("reconnected acceptor task must finish")
        .unwrap();
    timeout(TEST_TIMEOUT, ini2_handle)
        .await
        .expect("reconnected initiator task must finish")
        .unwrap()
        .unwrap();

    // Release the stuck first initiator only after reconnect + resend succeeded.
    // Three seconds elapsed while it was parked, so its keep-alive write hits
    // the closed pipe (`BrokenPipe`), confirming server-side closure.
    let _ = release_stuck_peer.send(());
    assert_eq!(
        wait_for_session_end(&mut pair.ini_events).await,
        SessionEndSnapshot::ended(
            EndContext::Established,
            TerminationSnapshot::IoError {
                operation: IoOperation::Write,
                kind: ErrorKind::BrokenPipe,
            },
        )
    );
    timeout(TEST_TIMEOUT, conn1.ini_handle)
        .await
        .expect("stuck initiator task must finish once released")
        .unwrap()
        .unwrap();
}

// ---------------------------------------------------------------------------
// Session-close / reconfiguration / panic recovery API
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn remove_session_refused_while_active_then_recoverable_after_close() {
    let mut pair = duplex_pair(build_session_settings(30), build_session_settings(30));
    let conn = pair.connect(8192).await;
    let sid = acceptor_session_id();

    assert_matches!(
        pair.acceptor.remove_session(&sid).map(|_| ()),
        Err(AcceptorError::SessionActive)
    );

    pair.acceptor.close(&sid).await.expect("close");
    assert_matches!(
        pair.acceptor.is_session_active(&sid),
        Ok(false),
        "close must not resolve before the registry shows the session inactive"
    );

    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert_eq!(
        wait_for_session_end(&mut pair.ini_events).await,
        SessionEndSnapshot::ended(EndContext::Established, TerminationSnapshot::PeerClose)
    );
    conn.join().await;

    let storage = pair
        .acceptor
        .remove_session(&sid)
        .expect("remove after close");
    assert_eq!(
        storage.next_target_msg_seq_num().get(),
        2,
        "recovered storage must preserve the live sequence counters"
    );
}

#[tokio::test(flavor = "local")]
async fn panicked_session_task_releases_the_session_for_reconnect() {
    let mut pair = duplex_pair(build_session_settings(30), build_session_settings(30));
    let sid = acceptor_session_id();

    // --- Connection 1: acceptor callback panics on the first order ---
    let conn1 = pair.connect(8192).await;
    assert_matches!(pair.acceptor.is_session_active(&sid), Ok(true));

    pair.acc_controls.arm_panic_once();
    conn1
        .ini_sender
        .send(new_order_single_with_empty_header())
        .expect("sender.send");

    let join = timeout(TEST_TIMEOUT, conn1.acc_handle)
        .await
        .expect("acceptor task must end");
    assert_matches!(join, Err(e) if e.is_panic(), "the callback unwinds the task");
    assert!(
        !pair.acc_controls.is_panic_armed(),
        "the panic fired in on_app_msg_in"
    );

    timeout(TEST_TIMEOUT, pair.acceptor.await_session_closed(&sid))
        .await
        .expect("session must close after the panic")
        .expect("registered session");
    assert_matches!(pair.acceptor.is_session_active(&sid), Ok(false));

    assert_eq!(
        wait_for_session_end(&mut pair.ini_events).await,
        SessionEndSnapshot::ended(EndContext::Established, TerminationSnapshot::PeerClose)
    );
    conn1
        .ini_handle
        .await
        .expect("initiator task")
        .expect("handler initialization");

    // --- Connection 2: reconnect, recover the order, log out ---
    let conn2 = pair.connect(8192).await;
    let event = wait_until(&mut pair.acc_events, |e| {
        matches!(e, DuplexEvent::AppMsgIn(..))
    })
    .await;
    assert_matches!(
        event,
        DuplexEvent::AppMsgIn(_, msg) if is_new_order_single(&msg) && msg.poss_dup_flag() == Some(true)
    );

    pair.acceptor
        .logout(&sid, None, None, false)
        .await
        .expect("logout");
    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::ended(EndContext::LocalLogout, TerminationSnapshot::LocalClose)
    );
    assert_eq!(
        wait_for_session_end(&mut pair.ini_events).await,
        SessionEndSnapshot::ended(EndContext::RemoteLogout, TerminationSnapshot::PeerClose)
    );
    conn2.join().await;
}

// ---------------------------------------------------------------------------
// Duplicate connections (Test Cases Scenario 1S(b))
// ---------------------------------------------------------------------------

/// A second `Initiator` presenting the identity of a running session is dropped
/// without a reply (reported as `active:<sid>` to the observer), while the live
/// session continues undisturbed without sequence recovery.
#[tokio::test(flavor = "local")]
async fn duplicate_connection_for_a_live_session_is_dropped_without_disturbing_it() {
    let mut pair = duplex_pair(build_session_settings(30), build_session_settings(30));
    let observer = Rc::new(RecordingObserver::default());
    pair.acceptor.set_connection_observer(observer.clone());
    let sid = acceptor_session_id();

    let conn = pair.connect(8192).await;

    // Second Initiator with the same SessionId connects to the same Acceptor.
    let (dup_tx, mut dup_events) = mpsc::unbounded_channel();
    let dup_initiator = Initiator::new(
        initiator_session_id(),
        build_session_settings(30),
        duplex_handler(dup_tx, HandlerControls::default()),
        |_id, max_message_size| Ok(InMemoryStorage::new(max_message_size)),
    )
    .expect("duplicate initiator settings valid");
    let (dup_acc, dup_ini) = io::duplex(8192);
    let (dup_acc_r, dup_acc_w) = split(dup_acc);
    let (dup_ini_r, dup_ini_w) = split(dup_ini);
    let dup_acc_handle = pair
        .acceptor
        .run_session(dup_acc_r, dup_acc_w, TEST_PEER_ADDR);
    let dup_ini_handle = dup_initiator.run_session(dup_ini_r, dup_ini_w, None);

    timeout(TEST_TIMEOUT, dup_acc_handle)
        .await
        .expect("the duplicate connection must be dropped")
        .expect("duplicate connection task");
    // The duplicate connection ends before reaching Established, so its first
    // and only event is SessionEnd(Logon, PeerClose) - no SessionReady and no
    // Logon/Reject/Logout from the acceptor (1S(b)).
    assert_matches!(
        recv_event(&mut dup_events).await,
        DuplexEvent::SessionEnd(
            _,
            SessionEndSnapshot {
                context: EndContext::Logon,
                termination: TerminationSnapshot::PeerClose,
                reset_unconfirmed: false,
            }
        )
    );
    timeout(TEST_TIMEOUT, dup_ini_handle)
        .await
        .expect("duplicate initiator task")
        .unwrap()
        .unwrap();
    assert_eq!(observer.summaries(), vec![format!("active:{sid}")]);

    // Live session stays active and carries an order in sequence with no resend.
    assert_matches!(pair.acceptor.is_session_active(&sid), Ok(true));
    conn.ini_sender
        .send(new_order_single_with_empty_header())
        .expect("sender.send");
    assert_matches!(
        recv_event(&mut pair.acc_events).await,
        DuplexEvent::AppMsgIn(_, msg)
            if is_new_order_single(&msg) && msg.poss_dup_flag() != Some(true)
    );

    pair.acceptor
        .logout(&sid, None, None, false)
        .await
        .expect("logout");
    assert_eq!(
        wait_for_session_end(&mut pair.acc_events).await,
        SessionEndSnapshot::ended(EndContext::LocalLogout, TerminationSnapshot::LocalClose)
    );
    assert_eq!(
        wait_for_session_end(&mut pair.ini_events).await,
        SessionEndSnapshot::ended(EndContext::RemoteLogout, TerminationSnapshot::PeerClose)
    );
    conn.join().await;
}

// ---------------------------------------------------------------------------
// Acceptor shutdown modes with live Initiator <-> Acceptor pairs
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "local")]
async fn shutdown_disconnect_drops_every_live_session_without_a_farewell() {
    let (acceptor, mut acc_rx, mut a, mut b) = connect_two_sessions().await;

    timeout(TEST_TIMEOUT, acceptor.shutdown(ShutdownMode::Disconnect))
        .await
        .expect("shutdown must not wait on peers it never addressed");

    for sid in [&a.acc_sid, &b.acc_sid] {
        acceptor
            .remove_session(sid)
            .expect("every session is back in the registry when shutdown returns");
    }

    let mut ends = collect_session_ends(&mut acc_rx, 2).await;
    ends.sort_by_key(|(sid, _)| sid.to_string());
    assert_eq!(
        ends,
        vec![
            (
                a.acc_sid.clone(),
                SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect),
            ),
            (
                b.acc_sid.clone(),
                SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect),
            ),
        ]
    );

    // Neither initiator receives a Logout - their very next event is PeerClose.
    for events in [&mut a.ini_events, &mut b.ini_events] {
        assert_matches!(
            recv_event(events).await,
            DuplexEvent::SessionEnd(
                _,
                SessionEndSnapshot {
                    context: EndContext::Established,
                    termination: TerminationSnapshot::PeerClose,
                    reset_unconfirmed: false,
                }
            )
        );
    }
    a.join().await;
    b.join().await;
}

#[tokio::test(flavor = "local")]
async fn shutdown_logout_and_disconnect_sends_logout_then_closes_without_waiting() {
    let (acceptor, mut acc_rx, mut a, mut b) = connect_two_sessions().await;

    // Hold both initiators before replying to Logout to prove shutdown returns
    // without waiting for Logout acknowledgements.
    let release_a = a.ini_controls.gate_logout_in();
    let release_b = b.ini_controls.gate_logout_in();

    timeout(
        TEST_TIMEOUT,
        acceptor.shutdown(ShutdownMode::LogoutAndDisconnect {
            session_status: None,
            text: Some(Cow::Borrowed(fix_str!("maintenance"))),
        }),
    )
    .await
    .expect("shutdown must not wait for a Logout response");

    for sid in [&a.acc_sid, &b.acc_sid] {
        acceptor
            .remove_session(sid)
            .expect("every session is back in the registry when shutdown returns");
    }

    let mut ends = collect_session_ends(&mut acc_rx, 2).await;
    ends.sort_by_key(|(sid, _)| sid.to_string());
    assert_eq!(
        ends,
        vec![
            (
                a.acc_sid.clone(),
                SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect),
            ),
            (
                b.acc_sid.clone(),
                SessionEndSnapshot::closing(SessionEndReason::ApplicationForcedDisconnect),
            ),
        ]
    );

    for events in [&mut a.ini_events, &mut b.ini_events] {
        let logout = expect_admin(events, MsgTypeBase::Logout).await;
        assert_matches!(
            SessionMessage::try_as_admin(&*logout),
            Some(AdminBase::Logout(l)) if l.text.as_deref() == Some(fix_str!("maintenance"))
        );
    }

    let _ = release_a.send(());
    let _ = release_b.send(());
    // Nothing follows the Logout: the very next event on each initiator is SessionEnd.
    for events in [&mut a.ini_events, &mut b.ini_events] {
        assert_matches!(
            recv_event(events).await,
            DuplexEvent::SessionEnd(_, end) if end.context == EndContext::RemoteLogout
        );
    }
    a.join().await;
    b.join().await;
}

#[tokio::test(flavor = "local")]
async fn shutdown_graceful_logout_waits_for_every_peers_logout_response() {
    let (acceptor, mut acc_rx, mut a, mut b) = connect_two_sessions().await;

    let release_a = a.ini_controls.gate_logout_in();
    let release_b = b.ini_controls.gate_logout_in();

    let shutdown = spawn_local({
        let acceptor = acceptor.clone();
        async move {
            acceptor
                .shutdown(ShutdownMode::GracefulLogout {
                    session_status: None,
                    text: Some(Cow::Borrowed(fix_str!("end of day"))),
                })
                .await;
        }
    });

    for events in [&mut a.ini_events, &mut b.ini_events] {
        let logout = expect_admin(events, MsgTypeBase::Logout).await;
        assert_matches!(
            SessionMessage::try_as_admin(&*logout),
            Some(AdminBase::Logout(l)) if l.text.as_deref() == Some(fix_str!("end of day"))
        );
    }

    // Both Logouts arrived, neither initiator has replied yet: shutdown waits.
    for _ in 0..4 {
        yield_now().await;
    }
    assert!(
        !shutdown.is_finished(),
        "graceful shutdown must wait for the Logout responses"
    );

    // Release initiator A; B is still outstanding so shutdown keeps waiting.
    release_a.send(()).unwrap();
    assert_eq!(
        wait_for_session_end_of(&mut acc_rx, &a.acc_sid).await,
        SessionEndSnapshot::ended(EndContext::LocalLogout, TerminationSnapshot::LocalClose)
    );
    assert_eq!(
        wait_for_session_end(&mut a.ini_events).await,
        SessionEndSnapshot::ended(EndContext::RemoteLogout, TerminationSnapshot::PeerClose)
    );
    for _ in 0..4 {
        yield_now().await;
    }
    assert!(
        !shutdown.is_finished(),
        "graceful shutdown must wait for every session, not just the first"
    );

    // Release initiator B; now shutdown completes.
    release_b.send(()).unwrap();
    assert_eq!(
        wait_for_session_end_of(&mut acc_rx, &b.acc_sid).await,
        SessionEndSnapshot::ended(EndContext::LocalLogout, TerminationSnapshot::LocalClose)
    );
    assert_eq!(
        wait_for_session_end(&mut b.ini_events).await,
        SessionEndSnapshot::ended(EndContext::RemoteLogout, TerminationSnapshot::PeerClose)
    );
    timeout(TEST_TIMEOUT, shutdown)
        .await
        .expect("shutdown must return once every peer has answered")
        .expect("shutdown task");

    for sid in [&a.acc_sid, &b.acc_sid] {
        acceptor
            .remove_session(sid)
            .expect("every session is back in the registry when shutdown returns");
    }
    a.join().await;
    b.join().await;
}
