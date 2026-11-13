use std::{
    cell::Cell,
    io::ErrorKind,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
    time::Duration,
};

use easyfix_core::{
    base_messages::AdminBase,
    basic_types::{FixString, Int},
    message::SessionMessage,
};
use easyfix_test_messages::Message;
use futures_util::FutureExt;
use tokio::{
    io::{self, AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream},
    sync::mpsc,
    task::{self, JoinHandle},
    time,
};

use super::{
    harness::{TestEvent, TestHarness, build_harness_with_settings},
    wire::{build_peer_logon, logon_handshake},
};
use crate::{
    io::{ControlMsg, InputStream, SessionOpening, sender::Sender, session_loop},
    messages_storage::{InMemoryStorage, MessagesStorage},
    settings::SessionSettings,
    test_helpers::{self, DEFAULT_MAX_MESSAGE_SIZE, read_one_message},
};

pub(super) struct ResetPeer {
    pub(super) wire: DuplexStream,
    pub(super) buffer: Vec<u8>,
    pub(super) events: mpsc::UnboundedReceiver<TestEvent>,
    pub(super) control: mpsc::Sender<ControlMsg>,
    pub(super) sender: Sender<Message>,
    pub(super) task: JoinHandle<InMemoryStorage>,
}

impl ResetPeer {
    pub(super) fn assert_silent(&mut self) {
        assert!(
            read_one_message(&mut self.wire, &mut self.buffer)
                .now_or_never()
                .is_none()
        );
    }

    pub(super) async fn read(&mut self) -> Box<Message> {
        time::timeout(
            Duration::from_secs(1),
            read_one_message(&mut self.wire, &mut self.buffer),
        )
        .await
        .expect("expected wire message without advancing the reset deadline")
    }

    pub(super) async fn send(&mut self, message: &Message) {
        self.wire
            .write_all(&test_helpers::serialize_message(message))
            .await
            .unwrap();
    }

    pub(super) async fn probe(&mut self) -> FixString {
        let msg = self.read().await;
        let Some(AdminBase::TestRequest(probe)) = msg.try_as_admin() else {
            panic!("expected reset probe, got {msg:?}");
        };
        probe.test_req_id.into_owned()
    }
}

pub(super) async fn running_reset_peer(settings: SessionSettings) -> ResetPeer {
    running_reset_harness(build_harness_with_settings(settings)).await
}

pub(super) async fn running_reset_harness(harness: TestHarness) -> ResetPeer {
    let (server, wire) = io::duplex(65536);
    let (reader, writer) = io::split(server);
    running_reset_transport(harness, wire, reader, writer).await
}

pub(super) async fn running_reset_transport<R, W>(
    harness: TestHarness,
    mut wire: DuplexStream,
    reader: R,
    writer: W,
) -> ResetPeer
where
    R: AsyncRead + Unpin + 'static,
    W: AsyncWrite + Unpin + 'static,
{
    let heartbeat = harness
        .engine
        .session_settings()
        .heartbeat_interval
        .map_or(0, |value| Int::from(value.get()));
    let opening_seq = harness.storage.next_target_msg_seq_num().get();
    let mut events = harness.events_rx;
    let control = harness.control_tx;
    let sender = harness.sender.clone();
    let task = task::spawn_local(async move {
        let mut storage = harness.storage;
        session_loop(
            SessionOpening::FirstMessage(Ok(build_peer_logon(opening_seq, heartbeat))),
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
    logon_handshake(&mut wire, &mut events).await;
    ResetPeer {
        wire,
        buffer: Vec::new(),
        events,
        control,
        sender,
        task,
    }
}

pub(super) struct GateWriter<W> {
    inner: W,
    armed: Rc<Cell<bool>>,
    entered: mpsc::UnboundedSender<Vec<u8>>,
    release: mpsc::UnboundedReceiver<Result<(), ErrorKind>>,
    waiting: bool,
    approved: bool,
}

pub(super) struct WriteController {
    pub(super) armed: Rc<Cell<bool>>,
    pub(super) entered: mpsc::UnboundedReceiver<Vec<u8>>,
    pub(super) release: mpsc::UnboundedSender<Result<(), ErrorKind>>,
}

impl<W> GateWriter<W> {
    pub(super) fn new(inner: W, initially_armed: bool) -> (Self, WriteController) {
        let armed = Rc::new(Cell::new(initially_armed));
        let (entered, observed) = mpsc::unbounded_channel();
        let (release, actions) = mpsc::unbounded_channel();
        (
            Self {
                inner,
                armed: Rc::clone(&armed),
                entered,
                release: actions,
                waiting: false,
                approved: false,
            },
            WriteController {
                armed,
                entered: observed,
                release,
            },
        )
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for GateWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.approved && (self.armed.get() || self.waiting) {
            if !self.waiting {
                self.entered.send(buf.to_vec()).unwrap();
                self.waiting = true;
            }
            match self.release.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Ok(()))) => {
                    self.waiting = false;
                    self.approved = true;
                }
                Poll::Ready(Some(Err(kind))) => {
                    return Poll::Ready(Err(io::Error::new(kind, "injected write failure")));
                }
                Poll::Ready(None) => panic!("write gate closed"),
            }
        }
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        if result.is_ready() {
            self.approved = false;
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub(super) async fn gated_reset_peer(settings: SessionSettings) -> (ResetPeer, WriteController) {
    let harness = build_harness_with_settings(settings);
    let (server, wire) = io::duplex(65536);
    let (reader, writer) = io::split(server);
    let (writer, controller) = GateWriter::new(writer, false);
    let peer = running_reset_transport(harness, wire, reader, writer).await;
    (peer, controller)
}
