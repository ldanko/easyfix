use std::{assert_matches, num::NonZeroUsize, time::Duration};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::SeqNum,
    deserializer::raw_message,
    fix_str,
    message::{HeaderAccess, MsgCat, SessionMessage},
};
use easyfix_test_messages::{Body, Message};
use rstest::rstest;
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    time,
};

use super::{
    harness::{TestEvent, build_harness_with_settings, build_harness_with_storage},
    reset_peer::{gated_reset_peer, running_reset_peer},
    wire::{build_peer_logon, logon_handshake, wire_bytes},
};
use crate::{
    application::{EndContext, SessionEndReason, TimeoutKind},
    engine::OutboundStep,
    io::{ControlMsg, flush_output, process_one_resend},
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{
        self, EngineBuilder, SessionEndSnapshot, TerminationSnapshot, nz_seq, read_one_message,
    },
};

#[rstest]
#[tokio::test(flavor = "local", start_paused = true)]
async fn stalled_inbound_recovery_times_out_despite_garbled_replays_and_new_messages(
    #[values(false, true)] redundant_requests: bool,
    #[values(false, true)] heartbeats_enabled: bool,
) {
    let mut settings = test_helpers::default_session_settings();
    settings.send_redundant_resend_requests = redundant_requests;
    settings.heartbeat_interval = heartbeats_enabled.then(|| 60.try_into().unwrap());
    let mut peer = running_reset_peer(settings).await;
    let start = time::Instant::now();

    let mut replay = test_helpers::heartbeat(2, None);
    replay.header.poss_dup_flag = Some(true);
    replay.header.orig_sending_time = Some(replay.header.sending_time);
    let mut garbled = test_helpers::serialize_message(&replay);
    let checksum_digit = garbled.len() - 2;
    garbled[checksum_digit] = if garbled[checksum_digit] == b'0' {
        b'1'
    } else {
        b'0'
    };
    let mut batch = garbled.clone();
    batch.extend_from_slice(&test_helpers::heartbeat_bytes(3));
    peer.wire.write_all(&batch).await.unwrap();
    let request = peer.read().await;
    assert_matches!(request.try_as_admin(), Some(AdminBase::ResendRequest(r))
        if r.begin_seq_no == 2 && r.end_seq_no == 2);

    for (seconds, seq) in [(10, 4), (20, 5)] {
        time::sleep_until(start + Duration::from_secs(seconds)).await;
        let mut batch = garbled.clone();
        batch.extend_from_slice(&test_helpers::heartbeat_bytes(seq));
        peer.wire.write_all(&batch).await.unwrap();
        if redundant_requests {
            let request = peer.read().await;
            assert_matches!(request.try_as_admin(), Some(AdminBase::ResendRequest(r))
                if r.begin_seq_no == 2 && r.end_seq_no == 2);
        }
        // Let every ready input frame drain before the paused clock advances.
        time::sleep(Duration::from_millis(1)).await;
        peer.assert_silent();
        assert!(!peer.task.is_finished());
        assert!(peer.events.try_recv().is_err());
    }

    time::sleep_until(start + Duration::from_secs(30)).await;
    let logout = peer.read().await;
    assert_eq!(start.elapsed(), Duration::from_secs(30));
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(logout))
    if logout.text.as_deref() == Some(fix_str!(
        "Inbound recovery timeout, expecting MsgSeqNum 2"
    )));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::InboundRecovery)),
            termination: TerminationSnapshot::Timeout(TimeoutKind::InboundRecovery),
            reset_unconfirmed: false
        })
    );
    let storage = peer.task.await.unwrap();
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
    assert!(peer.buffer.is_empty());
    let mut trailing = Vec::new();
    peer.wire.read_to_end(&mut trailing).await.unwrap();
    assert!(trailing.is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn inbound_queue_overflow_sends_logout_without_consuming_the_gap() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.max_inbound_queued_messages = Some(2.try_into().unwrap());
    let mut peer = running_reset_peer(settings).await;
    let start = time::Instant::now();

    let mut batch = test_helpers::heartbeat_bytes(3);
    batch.extend_from_slice(&test_helpers::heartbeat_bytes(4));
    peer.wire.write_all(&batch).await.unwrap();
    let request = peer.read().await;
    assert_matches!(request.try_as_admin(), Some(AdminBase::ResendRequest(r))
        if r.begin_seq_no == 2 && r.end_seq_no == 2);
    peer.send(&test_helpers::heartbeat(5, None)).await;

    let logout = peer.read().await;
    assert_eq!(start.elapsed(), Duration::ZERO);
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(logout))
    if logout.text.as_deref() == Some(fix_str!(
        "Inbound queue limit 2 exceeded, expecting MsgSeqNum 2"
    )));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::InboundQueueLimitExceeded),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    let storage = peer.task.await.unwrap();
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
    assert!(peer.buffer.is_empty());
    let mut trailing = Vec::new();
    peer.wire.read_to_end(&mut trailing).await.unwrap();
    assert!(trailing.is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn inbound_recovery_timeout_stops_outgoing_replay_between_batches() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.write_timeout = Duration::from_secs(60);
    let (mut peer, mut gate) = gated_reset_peer(settings).await;
    for seq in 2..=3 {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
        assert_eq!(peer.read().await.msg_seq_num(), seq);
    }
    peer.send(&test_helpers::heartbeat(4, None)).await;
    let request = peer.read().await;
    assert_matches!(request.try_as_admin(), Some(AdminBase::ResendRequest(r))
        if r.begin_seq_no == 2 && r.end_seq_no == 3);

    // The peer's too-high ResendRequest starts outgoing replay without
    // advancing NextNumIn. Hold its first write past the recovery deadline.
    gate.armed.set(true);
    peer.send(&test_helpers::resend_request(5, 2, 3)).await;
    let pending = Message::from_bytes(&gate.entered.recv().await.unwrap()).unwrap();
    assert_eq!(pending.msg_seq_num(), 2);
    assert_eq!(pending.poss_dup_flag(), Some(true));
    assert_eq!(pending.msg_cat(), MsgCat::App);
    time::advance(Duration::from_secs(31)).await;
    assert!(!peer.task.is_finished(), "in-flight IO is not cancelled");
    gate.armed.set(false);
    gate.release.send(Ok(())).unwrap();

    let replay = peer.read().await;
    assert_eq!(replay.msg_seq_num(), 2);
    assert_eq!(replay.poss_dup_flag(), Some(true));
    // The next replay batch would send seq 3. Expiry must be checked
    // before that batch, even though active replay bypasses event select.
    let logout = peer.read().await;
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(logout))
    if logout.text.as_deref() == Some(fix_str!(
        "Inbound recovery timeout, expecting MsgSeqNum 2"
    )));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::ResendRequest)
    );
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::InboundRecovery)),
            termination: TerminationSnapshot::Timeout(TimeoutKind::InboundRecovery),
            reset_unconfirmed: false
        })
    );
    let storage = peer.task.await.unwrap();
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);
    assert!(peer.buffer.is_empty());
    let mut trailing = Vec::new();
    peer.wire.read_to_end(&mut trailing).await.unwrap();
    assert!(trailing.is_empty());
}

/// Once our `Logout<5>` has been written, its response deadline must still
/// expire promptly even if an in-flight `ResendRequest<2>` starts an active
/// multi-batch replay (`EFX-15` item 1).
#[tokio::test(flavor = "local", start_paused = true)]
async fn logout_timeout_stops_outgoing_replay_between_batches() {
    let budget = Duration::from_secs(5);
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    settings.auto_disconnect_after_no_logout = budget;
    settings.write_timeout = Duration::from_secs(60);
    let (mut peer, mut gate) = gated_reset_peer(settings).await;
    for seq in 2..=4 {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .unwrap();
        assert_eq!(peer.read().await.msg_seq_num(), seq);
    }

    // Write our Logout first so `logout_deadline` is armed before replay begins.
    peer.control
        .send(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect: false,
        })
        .await
        .unwrap();
    let logout = peer.read().await;
    assert_eq!(logout.msg_seq_num(), 5);
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(_)));
    let sent_at = time::Instant::now();

    // Peer requests replay of 2..=4 while LogoutSent is awaiting its reply.
    // Hold the first replay write past `auto_disconnect_after_no_logout`.
    gate.armed.set(true);
    peer.send(&test_helpers::resend_request(2, 2, 4)).await;
    let pending = Message::from_bytes(&gate.entered.recv().await.unwrap()).unwrap();
    assert_eq!(pending.msg_seq_num(), 2);
    assert_eq!(pending.poss_dup_flag(), Some(true));
    assert_eq!(pending.msg_cat(), MsgCat::App);
    time::advance(Duration::from_secs(6)).await;
    assert!(!peer.task.is_finished(), "in-flight IO is not cancelled");
    gate.armed.set(false);
    gate.release.send(Ok(())).unwrap();

    let replay = peer.read().await;
    assert_eq!(replay.msg_seq_num(), 2);
    assert_eq!(replay.poss_dup_flag(), Some(true));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::ResendRequest)
    );
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::LogoutResponse)),
            termination: TerminationSnapshot::Timeout(TimeoutKind::LogoutResponse),
            reset_unconfirmed: false,
        })
    );
    assert_eq!(sent_at.elapsed(), Duration::from_secs(6));

    // Replay must stop before seq 3..=4 are sent.
    let storage = peer.task.await.unwrap();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 6);
    assert!(peer.buffer.is_empty());
    let mut trailing = Vec::new();
    peer.wire.read_to_end(&mut trailing).await.unwrap();
    assert!(trailing.is_empty());
}

#[tokio::test(flavor = "local", start_paused = true)]
async fn recovering_one_gap_requests_the_next_queued_gap_without_new_input() {
    let mut settings = test_helpers::default_session_settings();
    settings.heartbeat_interval = None;
    let mut peer = running_reset_peer(settings).await;
    let mut batch = test_helpers::heartbeat_bytes(4);
    batch.extend_from_slice(&test_helpers::heartbeat_bytes(6));
    peer.wire.write_all(&batch).await.unwrap();
    let request = peer.read().await;
    assert_matches!(request.try_as_admin(), Some(AdminBase::ResendRequest(r))
        if r.begin_seq_no == 2 && r.end_seq_no == 3);

    let mut recovered = test_helpers::heartbeat_bytes(2);
    recovered.extend_from_slice(&test_helpers::heartbeat_bytes(3));
    peer.wire.write_all(&recovered).await.unwrap();
    // Once 2 and 3 close the first gap, the queued 4 is processed. The
    // queued 6 must expose the next gap without another read from the peer.
    let request = peer.read().await;
    assert_matches!(request.try_as_admin(), Some(AdminBase::ResendRequest(r))
        if r.begin_seq_no == 5 && r.end_seq_no == 5);
    for _ in 2..=4 {
        assert_matches!(
            peer.events.recv().await.unwrap(),
            TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
        );
    }

    time::advance(Duration::from_secs(30)).await;
    let logout = peer.read().await;
    assert_matches!(logout.try_as_admin(), Some(AdminBase::Logout(logout))
    if logout.text.as_deref() == Some(fix_str!(
        "Inbound recovery timeout, expecting MsgSeqNum 5"
    )));
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::Timeout(TimeoutKind::InboundRecovery)),
            termination: TerminationSnapshot::Timeout(TimeoutKind::InboundRecovery),
            reset_unconfirmed: false
        })
    );
    let storage = peer.task.await.unwrap();
    assert_eq!(storage.next_target_msg_seq_num().get(), 5);
    assert!(peer.buffer.is_empty());
    let mut trailing = Vec::new();
    peer.wire.read_to_end(&mut trailing).await.unwrap();
    assert!(trailing.is_empty());
}

/// When a real resend slot follows an accumulated gap-fill, a single
/// `process_one_resend` step emits BOTH the preceding `SequenceReset`-GapFill
/// and the `PossDupFlag=Y` retransmission into the transient arena in order.
///
/// This test drives `process_one_resend` across a 3..=4 range where seq 3 is
/// admin (gap-filled) and seq 4 is app (resent), and asserts the wire output is
/// the gap-fill SequenceReset (34=3, 36=4, 123=Y) followed by the resent
/// NewOrderSingle (34=4, 43=Y).
#[tokio::test]
async fn process_one_resend_emits_pending_gap_and_resend_in_one_step() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    let mut handler = test_helpers::StubHandler;

    // Skip seq 1 and 2 - irrelevant to this test. Commits land at 3 and 4.
    storage.set_next_sender_msg_seq_num(nz_seq(3)).unwrap();

    // seq 3 - admin Heartbeat (gap-filled during resend), seq 4 - app
    // NewOrderSingle (default should_gap_fill returns false).
    engine.stage_heartbeat();
    engine
        .test_sender()
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    let mut app_budget = 1;
    assert_eq!(
        engine
            .prepare_next_outbound(&mut storage, &mut handler, &mut app_budget)
            .expect("admin prepare succeeds"),
        OutboundStep::Prepared
    );
    assert_eq!(
        engine
            .prepare_next_outbound(&mut storage, &mut handler, &mut app_budget)
            .expect("user send succeeds"),
        OutboundStep::Prepared
    );

    // Drop the Stored entries the commits pushed - they're outside the
    // scope of this test. The resend path operates on storage bytes,
    // not the live output queue.
    while engine.take_pending().unwrap().is_some() {}

    engine.queue_resend(3..=4);
    let (mut writer, reader) = io::duplex(16384);

    // Step 1: seq 3 (admin) - accumulate gap, advance cursor to 4..=4.
    let cont = process_one_resend(&mut storage, &mut engine, &mut handler)
        .await
        .unwrap();
    assert!(cont, "step 1 should continue");
    assert!(engine.has_resend_work());
    assert!(
        !flush_output(&mut writer, &mut storage, &mut engine)
            .await
            .expect("flush ok"),
        "gap-fill is still accumulating after step 1"
    );

    // Step 2: seq 4 (app) - flush pending gap-fill AND serialize PossDup resend
    // in the same step, exhausting the 3..=4 range.
    let cont = process_one_resend(&mut storage, &mut engine, &mut handler)
        .await
        .unwrap();
    assert!(cont, "step 2 should continue");
    assert!(!engine.has_resend_work(), "range exhausted after step 2");
    assert!(
        flush_output(&mut writer, &mut storage, &mut engine)
            .await
            .expect("flush ok"),
        "step 2 must emit both the gap-fill and the resent app message"
    );

    // Step 3: no resend work left - returns false.
    let cont = process_one_resend(&mut storage, &mut engine, &mut handler)
        .await
        .unwrap();
    assert!(!cont, "step 3 - range exhausted, should return false");

    let wire = wire_bytes(writer, reader).await;

    // First wire message: gap-fill SequenceReset for seq 3 -> NewSeqNo=4.
    let (rest, raw1) = raw_message(&wire).expect("first wire message must parse");
    let parsed1 = Message::from_raw_message(raw1).expect("first message must deserialize");
    assert_eq!(
        HeaderAccess::msg_seq_num(&*parsed1),
        3,
        "gap-fill should reference seq 3"
    );
    assert_eq!(HeaderAccess::poss_dup_flag(&*parsed1), Some(true));
    assert_matches!(
        parsed1.try_as_admin(),
        Some(AdminBase::SequenceReset(sr))
            if sr.gap_fill_flag == Some(true) && sr.new_seq_no == 4
    );

    // Second wire message: resent NewOrderSingle at seq 4 with PossDupFlag=Y.
    let (rest, raw2) = raw_message(rest).expect("second wire message must parse");
    let parsed2 = Message::from_raw_message(raw2).expect("second message must deserialize");
    assert_eq!(parsed2.msg_cat(), MsgCat::App);
    assert_eq!(HeaderAccess::msg_seq_num(&*parsed2), 4);
    assert_eq!(HeaderAccess::poss_dup_flag(&*parsed2), Some(true));

    assert!(rest.is_empty(), "no leftover bytes on wire");
}

/// A resend range ending on an admin (gap-fill) slot must flush its trailing
/// `SequenceReset`-GapFill regardless of whether the batch loop exits via the
/// batch-size limit (`resend_batch_size == 1`) or via range exhaustion
/// (`resend_batch_size > range`).
#[rstest]
#[case::batch_exhausted(1)]
#[case::range_exhausted(3)]
#[tokio::test(flavor = "local")]
async fn resend_range_ending_on_gap_fill_flushes_trailing_gap(#[case] resend_batch_size: usize) {
    let harness = build_harness_with_settings(SessionSettings {
        resend_batch_size: NonZeroUsize::new(resend_batch_size).unwrap(),
        ..Default::default()
    });
    let sender = harness.sender.clone();
    let (server_io, mut client_io) = io::duplex(16384);
    let (server_reader, server_writer) = io::split(server_io);
    let (session_task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1, 30));

    logon_handshake(&mut client_io, &mut events_rx).await;

    // Seq 2: app message (real resend).
    sender
        .send(test_helpers::new_order_single_with_empty_header())
        .unwrap();
    let mut buf = Vec::new();
    let order = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(order.msg_cat(), MsgCat::App);
    assert_eq!(order.msg_seq_num(), 2);

    // Seq 3: admin Heartbeat replying to peer TestRequest (trailing gap-fill slot).
    client_io
        .write_all(&test_helpers::serialize_message(
            &test_helpers::test_request(2, fix_str!("TR1")),
        ))
        .await
        .unwrap();
    let hb = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(SessionMessage::msg_type(&*hb), MsgTypeBase::Heartbeat);
    assert_eq!(hb.msg_seq_num(), 3);

    // Request 2..=3: app resend followed by trailing admin gap-fill.
    client_io
        .write_all(&test_helpers::serialize_message(
            &test_helpers::resend_request(3, 2, 3),
        ))
        .await
        .unwrap();

    let resent = time::timeout(
        Duration::from_secs(5),
        read_one_message(&mut client_io, &mut buf),
    )
    .await
    .expect("resent app message must arrive");
    assert_eq!(resent.msg_cat(), MsgCat::App);
    assert_eq!(resent.msg_seq_num(), 2);
    assert_eq!(resent.poss_dup_flag(), Some(true));

    let gap = time::timeout(
        Duration::from_secs(5),
        read_one_message(&mut client_io, &mut buf),
    )
    .await
    .unwrap_or_else(|_| {
        panic!("trailing SequenceReset-GapFill must be flushed (batch {resend_batch_size})")
    });
    assert_eq!(gap.msg_seq_num(), 3);
    assert_eq!(gap.poss_dup_flag(), Some(true));
    assert_matches!(
        gap.try_as_admin(),
        Some(AdminBase::SequenceReset(sr))
            if sr.gap_fill_flag == Some(true) && sr.new_seq_no == 4
    );

    control_tx.send(ControlMsg::Disconnect).await.unwrap();
    session_task.await.unwrap();
}

/// Inbound `ResendRequest` covering a large stored range replays every
/// message across multiple batches with `PossDupFlag=Y` and original seq nums.
#[tokio::test(flavor = "local")]
async fn resend_request_large_gap() {
    const N: SeqNum = 25;

    let mut peer = running_reset_peer(test_helpers::default_session_settings()).await;

    for _ in 0..N {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .expect("sender.send");
    }

    for expected in 2..=(N + 1) {
        let msg = peer.read().await;
        assert_matches!(&*msg.body, Body::NewOrderSingle(_));
        assert_eq!(msg.msg_seq_num(), expected);
        assert_ne!(
            msg.poss_dup_flag(),
            Some(true),
            "first-send message at seq {expected} must not have PossDupFlag=Y"
        );
    }

    peer.send(&test_helpers::resend_request(2, 2, N + 1)).await;

    for expected in 2..=(N + 1) {
        let msg = peer.read().await;
        assert_matches!(&*msg.body, Body::NewOrderSingle(_));
        assert_eq!(msg.msg_seq_num(), expected);
        assert_eq!(
            msg.poss_dup_flag(),
            Some(true),
            "resend message at seq {expected} must have PossDupFlag=Y"
        );
    }

    peer.control.send(ControlMsg::Disconnect).await.unwrap();
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::ResendRequest)
    );
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        })
    );
    peer.task.await.unwrap();
}

/// Test Cases Scenario 9 (peer disaster recovery): after losing its session
/// state the peer reconnects with a far-ahead seq num, advances `NextNumIn`
/// via `SequenceReset-Reset` (`GapFillFlag=N`), and recovers old traffic via
/// `ResendRequest` (Logon gap-filled, orders replayed as `PossDupFlag=Y`).
#[tokio::test(flavor = "local")]
async fn peer_resynchronizes_after_losing_its_session_state() {
    let settings = test_helpers::default_session_settings();

    // --- Session 1: three orders go out (our seq 2..=4), then the peer drops. ---
    let mut peer = running_reset_peer(settings.clone()).await;
    for _ in 0..3 {
        peer.sender
            .send(test_helpers::new_order_single_with_empty_header())
            .expect("send");
    }
    for expected in 2..=4 {
        let msg = peer.read().await;
        assert_eq!(msg.msg_seq_num(), expected);
    }

    peer.wire.shutdown().await.expect("peer close");
    assert_matches!(
        peer.events.recv().await.unwrap(),
        TestEvent::SessionEnd(SessionEndSnapshot {
            context: EndContext::Established,
            termination: TerminationSnapshot::PeerClose,
            reset_unconfirmed: false,
        })
    );
    let storage = peer.task.await.unwrap();

    // --- Session 2: reconnect reusing storage; peer numbers from 1000. ---
    let harness = build_harness_with_storage(settings, storage);
    let (server_io, mut client_io) = io::duplex(8192);
    let (server_reader, server_writer) = io::split(server_io);
    let (task, mut events_rx, control_tx) =
        harness.spawn_acceptor(server_reader, server_writer, build_peer_logon(1000, 30));

    let mut buf = Vec::new();
    let logon_resp = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(SessionMessage::msg_type(&*logon_resp), MsgTypeBase::Logon);
    assert_eq!(logon_resp.msg_seq_num(), 5);
    let request = read_one_message(&mut client_io, &mut buf).await;
    assert_matches!(
        SessionMessage::try_as_admin(&*request),
        Some(AdminBase::ResendRequest(rr)) if rr.begin_seq_no == 2 && rr.end_seq_no == 999
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    assert_matches!(events_rx.recv().await.unwrap(), TestEvent::SessionReady);

    // Peer resets our NextNumIn past the parked gap and asks for 1..=4.
    client_io
        .write_all(&test_helpers::serialize_message(
            &test_helpers::sequence_reset(1001, 1002, false),
        ))
        .await
        .unwrap();
    client_io
        .write_all(&test_helpers::serialize_message(
            &test_helpers::resend_request(1002, 1, 4),
        ))
        .await
        .unwrap();

    let gap = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(gap.msg_seq_num(), 1);
    assert_eq!(gap.poss_dup_flag(), Some(true));
    assert_matches!(
        SessionMessage::try_as_admin(&*gap),
        Some(AdminBase::SequenceReset(sr)) if sr.gap_fill_flag == Some(true) && sr.new_seq_no == 2
    );
    for expected in 2..=4 {
        let msg = read_one_message(&mut client_io, &mut buf).await;
        assert_eq!(msg.msg_seq_num(), expected);
        assert_eq!(msg.poss_dup_flag(), Some(true));
        assert_matches!(&*msg.body, Body::NewOrderSingle(_));
    }

    // In step: next peer message is answered with seq 7.
    client_io
        .write_all(&test_helpers::serialize_message(
            &test_helpers::test_request(1003, fix_str!("sync")),
        ))
        .await
        .unwrap();
    let hb = read_one_message(&mut client_io, &mut buf).await;
    assert_eq!(hb.msg_seq_num(), 7);
    assert_matches!(
        SessionMessage::try_as_admin(&*hb),
        Some(AdminBase::Heartbeat(hb)) if hb.test_req_id.as_deref() == Some(fix_str!("sync"))
    );

    control_tx.send(ControlMsg::Disconnect).await.unwrap();
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::SequenceReset)
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::ResendRequest)
    );
    assert_matches!(
        events_rx.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::TestRequest)
    );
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
