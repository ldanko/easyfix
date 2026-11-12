use std::{assert_matches, str::from_utf8};

use easyfix_core::{base_messages::MsgTypeBase, basic_types::SeqNum};
use easyfix_test_messages::Message;
use rstest::rstest;
use tokio::io;

use super::{harness::TestHandler, wire::wire_bytes};
use crate::{
    application::{EndContext, SessionEndReason, Termination},
    engine::PendingOutput,
    io::{
        OutputError, drain_and_flush_admin_output, drain_and_flush_app_sends, finalize_session,
        finish_staged_sends, flush_output, sender, time::TimerBackend,
    },
    messages_storage::MessagesStorage,
    test_helpers::{self, EngineBuilder, SessionEndSnapshot, TerminationSnapshot, nz_seq},
};

/// Missing records fail even at the numbering ceiling, and queued output
/// stays blocked on repeated flush attempts.
#[tokio::test]
async fn missing_record_at_max_blocks_all_pending_output() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    let (mut writer, reader) = io::duplex(1024);
    engine.push_pending(PendingOutput::Stored(nz_seq(SeqNum::MAX)));
    engine.push_pending(PendingOutput::Stored(nz_seq(1)));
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

/// The teardown drain stores what the application staged but never sent. With
/// the outgoing numbering exhausted there are no numbers left to assign, so the
/// backlog is dropped rather than half-stored under a zero sequence number.
#[tokio::test]
async fn finalize_drain_drops_what_it_cannot_stamp() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();

    let (tx, mut app_rx) = sender::channel::<Message>(TimerBackend::Tokio);
    for _ in 0..3 {
        tx.send(test_helpers::new_order_single_with_empty_header())
            .expect("staging succeeds while the channel is open");
    }
    let mut handler = TestHandler::standalone();

    finish_staged_sends(&mut engine, &mut storage, &mut handler, &mut app_rx);
    finalize_session(&mut engine, &mut handler).await;

    let log = handler.log();
    assert!(
        log.app_out().is_empty(),
        "an unstampable message must not reach the outgoing callback"
    );
    assert_eq!(
        log.ended(),
        [SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SeqNumExhausted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        }]
    );
}

/// The reason that started the teardown is the one reported, whichever side
/// formed it: a `SeqNumExhausted` the engine forms while stamping the last
/// message neither displaces a logout the loop had already concluded nor
/// gives way to the loop's default once it stands.
#[rstest]
#[case::peer_close(Some(SessionEndSnapshot {
    context: EndContext::Established,
    termination: TerminationSnapshot::PeerClose,
    reset_unconfirmed: false,
}))]
#[case::engine_reason(None)]
#[tokio::test]
async fn finalize_reports_the_reason_that_started_the_teardown(
    #[case] loop_reason: Option<SessionEndSnapshot>,
) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    let (mut writer, _reader) = io::duplex(4096);
    let mut handler = TestHandler::standalone();

    if loop_reason.is_some() {
        engine.end_transport(Termination::PeerClose);
    }
    // The last outgoing message consumes the last sequence number, so the
    // engine forms `SeqNumExhausted` on its own.
    engine.send_heartbeat(None);
    drain_and_flush_admin_output(&mut writer, &mut storage, &mut engine, &mut handler)
        .await
        .expect("the last message still fits");
    assert_eq!(storage.next_sender_msg_seq_num().get(), SeqNum::MAX);

    let (_tx, mut app_rx) = sender::channel::<Message>(TimerBackend::Tokio);
    finish_staged_sends(&mut engine, &mut storage, &mut handler, &mut app_rx);
    finalize_session(&mut engine, &mut handler).await;

    assert_eq!(
        handler.log().ended(),
        [loop_reason.unwrap_or(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SeqNumExhausted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })],
        "loop_reason={loop_reason:?}"
    );
}

/// The admin drain stops at the message it cannot stamp: no callback, no
/// commit, and nothing queued behind it goes out either.
#[tokio::test]
async fn admin_drain_stops_at_the_message_it_cannot_stamp() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();
    let (mut writer, reader) = io::duplex(1024);
    let mut handler = TestHandler::standalone();

    engine.send_heartbeat(None);
    engine.send_heartbeat(None);

    let wrote = drain_and_flush_admin_output(&mut writer, &mut storage, &mut engine, &mut handler)
        .await
        .expect("drain should succeed");

    assert!(!wrote);
    assert!(
        handler.log().admin_out().is_empty(),
        "an unstampable message must not reach the outgoing callback"
    );
    let buf = wire_bytes(writer, reader).await;
    assert!(buf.is_empty(), "nothing may reach the wire: {buf:?}");
}

/// The message stamped `SeqNum::MAX - 1` is a normal message: it reaches the
/// callback, the storage and the wire. Only what would come after it does not.
#[tokio::test]
async fn admin_drain_sends_the_last_usable_message_then_stops() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    let (mut writer, reader) = io::duplex(4096);
    let mut handler = TestHandler::standalone();

    engine.send_heartbeat(None);
    engine.send_heartbeat(None);

    let wrote = drain_and_flush_admin_output(&mut writer, &mut storage, &mut engine, &mut handler)
        .await
        .expect("drain should succeed");

    assert!(wrote);
    assert_eq!(handler.log().admin_out(), [MsgTypeBase::Heartbeat]);
    assert!(engine.should_disconnect());
    assert_eq!(
        engine.session_end().map(SessionEndSnapshot::from),
        Some(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SeqNumExhausted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    let buf = wire_bytes(writer, reader).await;
    let wire = from_utf8(&buf).expect("ascii");
    assert_eq!(
        wire.matches("\x0135=0\x01").count(),
        1,
        "exactly the message stamped MAX - 1: {wire:?}"
    );
    assert!(
        wire.contains(&format!("\x0134={}\x01", SeqNum::MAX - 1)),
        "stamped with the last usable number: {wire:?}"
    );
}

/// The same for the application-send drain, which routes through
/// `prepare_user_send`.
#[tokio::test]
async fn app_send_drain_stops_at_the_message_it_cannot_stamp() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    let (mut writer, reader) = io::duplex(4096);
    let mut handler = TestHandler::standalone();

    let (tx, mut app_rx) = sender::channel::<Message>(TimerBackend::Tokio);
    for _ in 0..3 {
        tx.send(test_helpers::new_order_single_with_empty_header())
            .expect("staging succeeds while the channel is open");
    }

    drain_and_flush_app_sends(
        &mut writer,
        &mut storage,
        &mut engine,
        &mut handler,
        &mut app_rx,
    )
    .await
    .expect("drain should succeed");

    assert_eq!(
        handler.log().app_out().len(),
        1,
        "only the message that could be stamped MAX - 1"
    );
    assert!(engine.should_disconnect());
    assert_eq!(
        engine.session_end().map(SessionEndSnapshot::from),
        Some(SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::SeqNumExhausted),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false
        })
    );
    let buf = wire_bytes(writer, reader).await;
    let wire = from_utf8(&buf).expect("ascii");
    assert_eq!(
        wire.matches("\x0135=D\x01").count(),
        1,
        "exactly one application message on the wire: {wire:?}"
    );
}
