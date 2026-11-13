use std::str::from_utf8;

use easyfix_core::{base_messages::MsgTypeBase, basic_types::SeqNum};
use easyfix_test_messages::Message;
use tokio::io;

use super::{harness::TestHandler, wire::wire_bytes};
use crate::{
    application::{EndContext, SessionEndReason},
    io::{
        drain_and_flush_admin_output, drain_and_flush_app_sends, finalize_session,
        finish_staged_sends, sender, time::TimerBackend,
    },
    messages_storage::MessagesStorage,
    test_helpers::{self, EngineBuilder, SessionEndSnapshot, TerminationSnapshot, nz_seq},
};

/// The teardown drain drops staged messages when outgoing numbering is
/// exhausted rather than half-storing them under a zero sequence number.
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

/// The admin drain sends the last usable message (`SeqNum::MAX - 1`) and stops
/// before any unstampable follow-up without invoking its outbound callback.
#[tokio::test]
async fn admin_drain_sends_the_last_usable_message_then_stops() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    let (mut writer, reader) = io::duplex(4096);
    let mut handler = TestHandler::standalone();

    engine.stage_heartbeat();
    engine.stage_heartbeat();

    let wrote = drain_and_flush_admin_output(&mut writer, &mut storage, &mut engine, &mut handler)
        .await
        .expect("drain should succeed");

    assert!(wrote);
    assert_eq!(handler.log().admin_out(), [MsgTypeBase::Heartbeat]);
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

/// The application-send drain stops after the last stampable message
/// (`SeqNum::MAX - 1`) and drops the remaining staged backlog.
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
