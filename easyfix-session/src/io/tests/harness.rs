use std::{
    cell::RefCell,
    io::ErrorKind,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::MsgTypeField,
    message::SessionMessage,
    serializer::SerializeError,
};
use easyfix_test_messages::Message;
use tokio::{
    io::{self, AsyncRead, AsyncWrite, ReadBuf},
    sync::{mpsc, oneshot},
    task::{self, JoinHandle},
};

use crate::{
    application::{InputAction, InputError, SessionEnd, SessionHandler, ValidationError},
    engine::SessionEngine,
    initiator::SessionStart,
    io::{
        ControlMsg, InputStream, SessionOpening, sender::Sender, session_loop, time::TimerBackend,
    },
    messages_storage::{InMemoryStorage, MessagesStorage},
    session_id::SessionId,
    settings::SessionSettings,
    test_helpers::{
        self, DEFAULT_MAX_MESSAGE_SIZE, DEFAULT_MAX_MESSAGE_SIZE_BYTES, SessionEndSnapshot,
    },
};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TestEvent {
    SessionReady,
    SessionEnd(SessionEndSnapshot),
    AppMsgIn,
    AdminMsgIn(MsgTypeBase),
    AdminMsgOut(MsgTypeBase),
    InputValidation(Vec<u8>, ValidationError),
    InputDeserialize,
}

#[derive(Default)]
struct CallbackRecord {
    ended: Vec<SessionEndSnapshot>,
    app_in: usize,
    app_out: Vec<MsgTypeField>,
    admin_out: Vec<MsgTypeField>,
    output_errors: usize,
    gap_fill_calls: usize,
}

/// Read-only view of the callbacks observed by [`TestHandler`].
#[derive(Clone)]
pub(super) struct CallbackLog(Rc<RefCell<CallbackRecord>>);

impl CallbackLog {
    pub(super) fn ended(&self) -> Vec<SessionEndSnapshot> {
        self.0.borrow().ended.clone()
    }

    pub(super) fn app_in(&self) -> usize {
        self.0.borrow().app_in
    }

    pub(super) fn app_out(&self) -> Vec<MsgTypeField> {
        self.0.borrow().app_out.clone()
    }

    pub(super) fn admin_out(&self) -> Vec<MsgTypeField> {
        self.0.borrow().admin_out.clone()
    }

    pub(super) fn output_errors(&self) -> usize {
        self.0.borrow().output_errors
    }

    pub(super) fn gap_fill_calls(&self) -> usize {
        self.0.borrow().gap_fill_calls
    }
}

struct AdminGate {
    kind: MsgTypeBase,
    skip: usize,
    entered: mpsc::UnboundedSender<()>,
    action: mpsc::UnboundedReceiver<InputAction>,
}

type ReadyHook = Box<dyn FnMut(&Sender<Message>)>;
type AdminInHook = Box<dyn FnMut(&Message) -> InputAction>;
type AppInHook = Box<dyn FnMut(&Message, Option<&Sender<Message>>) -> InputAction>;
type MsgOutHook = Box<dyn FnMut(&mut Message)>;
type InputErrorHook = Box<dyn FnMut(&InputError<'_, Message>, Option<&Sender<Message>>)>;
type OutputErrorHook = Box<dyn FnMut(&Message, &SerializeError)>;
type GapFillHook = Box<dyn FnMut(&Message) -> bool>;
type InspectEndHook = Box<dyn FnMut(&SessionEnd)>;

pub(super) struct TestHandler {
    events_tx: mpsc::UnboundedSender<TestEvent>,
    record: Rc<RefCell<CallbackRecord>>,
    /// When false (default), `events_tx` carries only the four baseline
    /// lifecycle/inbound variants (`SessionReady`, `SessionEnd`, `AppMsgIn`,
    /// `AdminMsgIn`). When true, outbound admin and input-error callbacks also
    /// emit events in call order.
    emit_all_events: bool,
    /// Captured in `on_session_ready`, so `on_app_msg_in` hooks can stage
    /// through it.
    sender: Option<Sender<Message>>,
    admin_gate: Option<AdminGate>,
    end_gate: Option<oneshot::Receiver<()>>,
    on_session_ready: Option<ReadyHook>,
    on_admin_msg_in: Option<AdminInHook>,
    on_app_msg_in: Option<AppInHook>,
    on_admin_msg_out: Option<MsgOutHook>,
    on_app_msg_out: Option<MsgOutHook>,
    on_input_error: Option<InputErrorHook>,
    on_output_error: Option<OutputErrorHook>,
    should_gap_fill: Option<GapFillHook>,
    inspect_end: Option<InspectEndHook>,
}

impl TestHandler {
    pub(super) fn new() -> (Self, mpsc::UnboundedReceiver<TestEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let handler = Self {
            events_tx,
            record: Rc::new(RefCell::new(CallbackRecord::default())),
            emit_all_events: false,
            sender: None,
            admin_gate: None,
            end_gate: None,
            on_session_ready: None,
            on_admin_msg_in: None,
            on_app_msg_in: None,
            on_admin_msg_out: None,
            on_app_msg_out: None,
            on_input_error: None,
            on_output_error: None,
            should_gap_fill: None,
            inspect_end: None,
        };
        (handler, events_rx)
    }

    pub(super) fn standalone() -> Self {
        Self::new().0
    }

    pub(super) fn log(&self) -> CallbackLog {
        CallbackLog(Rc::clone(&self.record))
    }

    pub(super) fn enable_all_events(&mut self) {
        self.emit_all_events = true;
    }

    /// Pause `on_admin_msg_in` on the `(skip + 1)`-th message of `kind`,
    /// signalling entry on the returned receiver and awaiting the returned
    /// sender's [`InputAction`].
    pub(super) fn gate_admin_in(
        &mut self,
        kind: MsgTypeBase,
        skip: usize,
    ) -> (
        mpsc::UnboundedReceiver<()>,
        mpsc::UnboundedSender<InputAction>,
    ) {
        let (entered, entered_rx) = mpsc::unbounded_channel();
        let (action_tx, action) = mpsc::unbounded_channel();
        self.admin_gate = Some(AdminGate {
            kind,
            skip,
            entered,
            action,
        });
        (entered_rx, action_tx)
    }

    /// Block `on_session_end` after recording the snapshot until the returned
    /// sender releases it.
    pub(super) fn gate_end(&mut self) -> oneshot::Sender<()> {
        let (release, gate) = oneshot::channel();
        self.end_gate = Some(gate);
        release
    }

    pub(super) fn on_session_ready(&mut self, hook: impl FnMut(&Sender<Message>) + 'static) {
        self.on_session_ready = Some(Box::new(hook));
    }

    pub(super) fn on_admin_msg_in(&mut self, hook: impl FnMut(&Message) -> InputAction + 'static) {
        self.on_admin_msg_in = Some(Box::new(hook));
    }

    pub(super) fn on_app_msg_in(
        &mut self,
        hook: impl FnMut(&Message, Option<&Sender<Message>>) -> InputAction + 'static,
    ) {
        self.on_app_msg_in = Some(Box::new(hook));
    }

    pub(super) fn on_admin_msg_out(&mut self, hook: impl FnMut(&mut Message) + 'static) {
        self.on_admin_msg_out = Some(Box::new(hook));
    }

    pub(super) fn on_app_msg_out(&mut self, hook: impl FnMut(&mut Message) + 'static) {
        self.on_app_msg_out = Some(Box::new(hook));
    }

    pub(super) fn on_input_error(
        &mut self,
        hook: impl FnMut(&InputError<'_, Message>, Option<&Sender<Message>>) + 'static,
    ) {
        self.on_input_error = Some(Box::new(hook));
    }

    pub(super) fn on_output_error(
        &mut self,
        hook: impl FnMut(&Message, &SerializeError) + 'static,
    ) {
        self.on_output_error = Some(Box::new(hook));
    }

    pub(super) fn should_gap_fill(&mut self, hook: impl FnMut(&Message) -> bool + 'static) {
        self.should_gap_fill = Some(Box::new(hook));
    }

    pub(super) fn inspect_end(&mut self, hook: impl FnMut(&SessionEnd) + 'static) {
        self.inspect_end = Some(Box::new(hook));
    }

    /// Configure `on_app_msg_in` to stage one order through the session's
    /// `Sender` and then ask for a disconnecting `Logout`.
    pub(super) fn stage_then_logout(&mut self) {
        self.on_app_msg_in(|_, sender| {
            let sender = sender.expect("sender captured at session ready");
            assert!(
                sender
                    .send(test_helpers::new_order_single_with_empty_header())
                    .is_ok(),
                "staging must succeed while the session is still live"
            );
            InputAction::Logout {
                session_status: None,
                text: None,
                disconnect: true,
            }
        });
    }
}

#[track_caller]
fn admin_msg_type(msg: &Message) -> MsgTypeBase {
    match SessionMessage::try_as_admin(msg) {
        Some(AdminBase::Logon(_)) => MsgTypeBase::Logon,
        Some(AdminBase::Heartbeat(_)) => MsgTypeBase::Heartbeat,
        Some(AdminBase::TestRequest(_)) => MsgTypeBase::TestRequest,
        Some(AdminBase::Logout(_)) => MsgTypeBase::Logout,
        Some(AdminBase::ResendRequest(_)) => MsgTypeBase::ResendRequest,
        Some(AdminBase::SequenceReset(_)) => MsgTypeBase::SequenceReset,
        Some(AdminBase::Reject(_)) => MsgTypeBase::Reject,
        None => unreachable!("admin callback called with non-admin message"),
    }
}

impl SessionHandler<Message> for TestHandler {
    fn on_output_error(&mut self, msg: Box<Message>, error: &SerializeError) {
        self.record.borrow_mut().output_errors += 1;
        if let Some(hook) = &mut self.on_output_error {
            hook(&msg, error);
        }
    }

    async fn on_session_ready(&mut self, _id: &SessionId, sender: Sender<Message>) {
        if let Some(hook) = &mut self.on_session_ready {
            hook(&sender);
        }
        self.sender = Some(sender);
        let _ = self.events_tx.send(TestEvent::SessionReady);
    }

    async fn on_session_end(&mut self, _id: &SessionId, reason: SessionEnd) {
        if let Some(inspect) = &mut self.inspect_end {
            inspect(&reason);
        }
        let snapshot = SessionEndSnapshot::from(&reason);
        self.record.borrow_mut().ended.push(snapshot);
        let _ = self.events_tx.send(TestEvent::SessionEnd(snapshot));
        if let Some(gate) = self.end_gate.take() {
            gate.await.unwrap();
        }
    }

    async fn on_app_msg_in(&mut self, msg: Box<Message>) -> InputAction {
        self.record.borrow_mut().app_in += 1;
        let _ = self.events_tx.send(TestEvent::AppMsgIn);
        if let Some(hook) = &mut self.on_app_msg_in {
            hook(&msg, self.sender.as_ref())
        } else {
            InputAction::Accept
        }
    }

    async fn on_admin_msg_in(&mut self, msg: &Message) -> InputAction {
        let base = admin_msg_type(msg);
        let _ = self.events_tx.send(TestEvent::AdminMsgIn(base));
        if self
            .admin_gate
            .as_ref()
            .is_some_and(|gate| gate.kind == base)
        {
            let mut gate = self.admin_gate.take().unwrap();
            if gate.skip > 0 {
                gate.skip -= 1;
                self.admin_gate = Some(gate);
                return InputAction::Accept;
            }
            gate.entered.send(()).unwrap();
            return gate.action.recv().await.unwrap();
        }
        if let Some(hook) = &mut self.on_admin_msg_in {
            hook(msg)
        } else {
            InputAction::Accept
        }
    }

    fn on_app_msg_out(&mut self, msg: &mut Message) {
        self.record
            .borrow_mut()
            .app_out
            .push(SessionMessage::msg_type(&*msg));
        if let Some(hook) = &mut self.on_app_msg_out {
            hook(msg);
        }
    }

    fn on_admin_msg_out(&mut self, msg: &mut Message) {
        self.record
            .borrow_mut()
            .admin_out
            .push(SessionMessage::msg_type(&*msg));
        if self.emit_all_events {
            let _ = self
                .events_tx
                .send(TestEvent::AdminMsgOut(admin_msg_type(msg)));
        }
        if let Some(hook) = &mut self.on_admin_msg_out {
            hook(msg);
        }
    }

    fn on_input_error(&mut self, error: InputError<'_, Message>) {
        if let Some(hook) = &mut self.on_input_error {
            hook(&error, self.sender.as_ref());
        }
        if self.emit_all_events {
            let event = match &error {
                InputError::Deserialize(_) => TestEvent::InputDeserialize,
                InputError::Validation { msg, error } => TestEvent::InputValidation(
                    test_helpers::serialize_message(msg),
                    (*error).clone(),
                ),
            };
            let _ = self.events_tx.send(event);
        }
    }

    fn should_gap_fill(&mut self, msg: &Message) -> bool {
        self.record.borrow_mut().gap_fill_calls += 1;
        if let Some(hook) = &mut self.should_gap_fill {
            hook(msg)
        } else {
            false
        }
    }
}

pub(super) struct TestHarness<S = InMemoryStorage> {
    pub(super) engine: SessionEngine<Message>,
    pub(super) storage: S,
    pub(super) handler: TestHandler,
    pub(super) sender: Sender<Message>,
    pub(super) control_tx: mpsc::Sender<ControlMsg>,
    pub(super) control_rx: mpsc::Receiver<ControlMsg>,
    pub(super) events_rx: mpsc::UnboundedReceiver<TestEvent>,
}

pub(super) fn build_harness() -> TestHarness {
    build_harness_with_settings(test_helpers::default_session_settings())
}

pub(super) fn build_harness_with_settings(settings: SessionSettings) -> TestHarness {
    build_harness_with_storage(
        settings,
        InMemoryStorage::new(DEFAULT_MAX_MESSAGE_SIZE_BYTES),
    )
}

pub(super) fn build_harness_with_storage<S: MessagesStorage>(
    settings: SessionSettings,
    storage: S,
) -> TestHarness<S> {
    let engine = SessionEngine::<Message>::new(
        test_helpers::default_session_id(),
        settings,
        TimerBackend::Tokio,
    );
    let (handler, events_rx) = TestHandler::new();
    let sender = engine.test_sender();
    let (control_tx, control_rx) = mpsc::channel(4);
    TestHarness {
        engine,
        storage,
        handler,
        sender,
        control_tx,
        control_rx,
        events_rx,
    }
}

pub(super) struct FaultReader<R> {
    inner: R,
    error: mpsc::UnboundedReceiver<ErrorKind>,
}

impl<R> FaultReader<R> {
    pub(super) fn new(inner: R) -> (Self, mpsc::UnboundedSender<ErrorKind>) {
        let (fault, error) = mpsc::unbounded_channel();
        (Self { inner, error }, fault)
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for FaultReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if let Poll::Ready(Some(error)) = self.error.poll_recv(cx) {
            return Poll::Ready(Err(error.into()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: MessagesStorage + 'static> TestHarness<S> {
    /// Spawn the session loop with an arbitrary opening, returning the task
    /// handle (yielding the storage when finished) plus the test-side channels.
    pub(super) fn spawn<R, W>(
        self,
        opening: SessionOpening<Message>,
        reader: R,
        writer: W,
    ) -> (
        JoinHandle<S>,
        mpsc::UnboundedReceiver<TestEvent>,
        mpsc::Sender<ControlMsg>,
    )
    where
        R: AsyncRead + Unpin + 'static,
        W: AsyncWrite + Unpin + 'static,
    {
        let events_rx = self.events_rx;
        let control_tx = self.control_tx;
        let task = task::spawn_local(async move {
            let input = InputStream::new(reader, DEFAULT_MAX_MESSAGE_SIZE);
            let mut storage = self.storage;
            session_loop(
                opening,
                input,
                writer,
                self.engine,
                &mut storage,
                self.handler,
                self.control_rx,
            )
            .await;
            storage
        });
        (task, events_rx, control_tx)
    }

    /// Spawn the acceptor session loop, consuming the loop-side fields and
    /// returning the task handle plus the test-side channels (`events_rx`,
    /// `control_tx`). Setup/wiring only - assertions stay in the test.
    pub(super) fn spawn_acceptor<R, W>(
        self,
        reader: R,
        writer: W,
        first_msg: Box<Message>,
    ) -> (
        JoinHandle<S>,
        mpsc::UnboundedReceiver<TestEvent>,
        mpsc::Sender<ControlMsg>,
    )
    where
        R: AsyncRead + Unpin + 'static,
        W: AsyncWrite + Unpin + 'static,
    {
        self.spawn(SessionOpening::FirstMessage(Ok(first_msg)), reader, writer)
    }

    /// Spawn the initiator session loop (no first message). Setup/wiring
    /// only.
    pub(super) fn spawn_initiator<R, W>(
        self,
        reader: R,
        writer: W,
    ) -> (
        JoinHandle<S>,
        mpsc::UnboundedReceiver<TestEvent>,
        mpsc::Sender<ControlMsg>,
    )
    where
        R: AsyncRead + Unpin + 'static,
        W: AsyncWrite + Unpin + 'static,
    {
        self.spawn(
            SessionOpening::SendLogon(SessionStart::Resume),
            reader,
            writer,
        )
    }
}
