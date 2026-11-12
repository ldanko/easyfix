use std::assert_matches;

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::Int,
    message::SessionMessage,
};
use easyfix_test_messages::Message;
use tokio::{
    io::{self, AsyncWriteExt, DuplexStream},
    sync::mpsc::{self, error::TryRecvError},
    task::JoinHandle,
};

use super::{
    harness::{TestEvent, build_harness_with_storage},
    wire::{build_order_missing_symbol_bytes, build_peer_logon},
};
use crate::{
    ValidationError,
    application::{EndContext, SessionEndReason},
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{
        self, FailingStorage, FailureTiming, SessionEndSnapshot, StorageOp, TerminationSnapshot,
    },
};

fn spawn_recording<S: MessagesStorage + 'static>(
    first: Box<Message>,
    storage: S,
) -> (
    DuplexStream,
    mpsc::UnboundedReceiver<TestEvent>,
    mpsc::Sender<ControlMsg>,
    JoinHandle<S>,
) {
    let mut harness = build_harness_with_storage(SessionSettings::default(), storage);
    harness.handler.enable_all_events();
    harness.handler.on_output_error(|_, error| {
        panic!("unexpected serialization error: {error}");
    });
    let (server, wire) = io::duplex(8192);
    let (reader, writer) = io::split(server);
    let (task, events, control) = harness.spawn_acceptor(reader, writer, first);
    (wire, events, control, task)
}

async fn handshake(
    wire: &mut DuplexStream,
    buffer: &mut Vec<u8>,
    events: &mut mpsc::UnboundedReceiver<TestEvent>,
) {
    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Logon)
    );
    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::AdminMsgOut(MsgTypeBase::Logon)
    );
    assert_eq!(
        SessionMessage::msg_type(&*test_helpers::read_one_message(wire, buffer).await),
        MsgTypeBase::Logon
    );
    assert_eq!(events.recv().await.unwrap(), TestEvent::SessionReady);
}

async fn finish_session<S>(
    mut events: mpsc::UnboundedReceiver<TestEvent>,
    task: JoinHandle<S>,
    reason: SessionEndSnapshot,
) {
    assert_eq!(events.recv().await.unwrap(), TestEvent::SessionEnd(reason));
    task.await.unwrap();
    assert_matches!(events.try_recv(), Err(TryRecvError::Disconnected));
}

async fn stop_session<S>(
    control: mpsc::Sender<ControlMsg>,
    events: mpsc::UnboundedReceiver<TestEvent>,
    task: JoinHandle<S>,
) {
    control.send(ControlMsg::Disconnect).await.unwrap();
    finish_session(
        events,
        task,
        SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        },
    )
    .await;
}

#[tokio::test(flavor = "local")]
async fn validation_reports_original_message_and_cause_before_reject() {
    let (mut wire, mut events, control, task) =
        spawn_recording(build_peer_logon(1, 30), test_helpers::default_storage());
    let mut buffer = Vec::new();
    handshake(&mut wire, &mut buffer, &mut events).await;

    let msg = test_helpers::resend_request(2, 0, 0);
    let error = ValidationError::InvalidResendRange;
    wire.write_all(&test_helpers::serialize_message(&msg))
        .await
        .unwrap();

    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::InputValidation(test_helpers::serialize_message(&msg), error.clone())
    );
    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::AdminMsgOut(MsgTypeBase::Reject)
    );
    let reply = test_helpers::read_one_message(&mut wire, &mut buffer).await;
    assert_matches!(
        reply.try_as_admin(),
        Some(AdminBase::Reject(reject))
            if reject.ref_tag_id == error.tag().map(Int::from)
                && reject.session_reject_reason == error.reject_reason()
    );
    stop_session(control, events, task).await;
}

#[tokio::test(flavor = "local")]
async fn invalid_first_logon_reports_error_before_logout_without_ready() {
    let logon = build_peer_logon(1, -1);
    let original = test_helpers::serialize_message(&logon);
    let (mut wire, mut events, _control, task) =
        spawn_recording(logon, test_helpers::default_storage());
    let mut buffer = Vec::new();

    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::InputValidation(original, ValidationError::InvalidHeartBtInt)
    );
    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::AdminMsgOut(MsgTypeBase::Reject)
    );
    assert_eq!(
        SessionMessage::msg_type(&*test_helpers::read_one_message(&mut wire, &mut buffer).await),
        MsgTypeBase::Reject
    );
    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::AdminMsgOut(MsgTypeBase::Logout)
    );
    assert_eq!(
        SessionMessage::msg_type(&*test_helpers::read_one_message(&mut wire, &mut buffer).await),
        MsgTypeBase::Logout
    );
    finish_session(
        events,
        task,
        SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::InvalidLogonState),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        },
    )
    .await;
}

#[tokio::test(flavor = "local")]
async fn duplicate_and_deserialization_error_do_not_report_validation_error() {
    let (mut wire, mut events, control, task) =
        spawn_recording(build_peer_logon(1, 30), test_helpers::default_storage());
    let mut buffer = Vec::new();
    handshake(&mut wire, &mut buffer, &mut events).await;

    let mut duplicate = test_helpers::heartbeat(1, None);
    duplicate.header.poss_dup_flag = Some(true);
    duplicate.header.orig_sending_time = Some(duplicate.header.sending_time);
    wire.write_all(&test_helpers::serialize_message(&duplicate))
        .await
        .unwrap();
    wire.write_all(&build_order_missing_symbol_bytes(2))
        .await
        .unwrap();

    assert_eq!(events.recv().await.unwrap(), TestEvent::InputDeserialize);
    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::AdminMsgOut(MsgTypeBase::Reject)
    );
    assert_eq!(
        SessionMessage::msg_type(&*test_helpers::read_one_message(&mut wire, &mut buffer).await),
        MsgTypeBase::Reject
    );

    wire.write_all(&test_helpers::heartbeat_bytes(3))
        .await
        .unwrap();
    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::AdminMsgIn(MsgTypeBase::Heartbeat)
    );
    stop_session(control, events, task).await;
}

#[tokio::test(flavor = "local")]
async fn validation_error_is_reported_even_when_reaction_fails_in_storage() {
    let mut storage = FailingStorage::new();
    storage.fail_on(StorageOp::SetTarget, 2, FailureTiming::Before);
    let trace = storage.trace.clone();
    let (mut wire, mut events, _control, task) = spawn_recording(build_peer_logon(1, 30), storage);
    let mut buffer = Vec::new();
    handshake(&mut wire, &mut buffer, &mut events).await;

    let mut invalid = test_helpers::heartbeat(2, None);
    invalid.header.poss_dup_flag = Some(true);
    wire.write_all(&test_helpers::serialize_message(&invalid))
        .await
        .unwrap();

    assert_eq!(
        events.recv().await.unwrap(),
        TestEvent::InputValidation(
            test_helpers::serialize_message(&invalid),
            ValidationError::MissingOrigSendingTime,
        )
    );
    finish_session(
        events,
        task,
        SessionEndSnapshot {
            context: EndContext::Closing(SessionEndReason::StorageError),
            termination: TerminationSnapshot::LocalClose,
            reset_unconfirmed: false,
        },
    )
    .await;
    assert!(trace.borrow().failed);
}
