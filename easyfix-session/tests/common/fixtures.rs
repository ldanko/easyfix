//! Fixtures shared by every test of `easyfix-session`, unit and integration
//! alike.
//!
//! One file, compiled into each consumer: every `tests/*.rs` binary includes
//! it via `#[path = "common/fixtures.rs"] mod common;`, and the crate's own
//! unit tests via `#[path = "../tests/common/fixtures.rs"]` in
//! `src/test_helpers.rs`. That is why everything here names the crate as an
//! external user would (`easyfix_session::...`, resolved inside the crate by
//! its `extern crate self` alias) and touches only the public API. A helper
//! that needs crate internals belongs in `src/test_helpers.rs` instead. Each
//! consumer uses a different subset, so unused-item warnings are suppressed
//! module-wide.
//!
//! This module holds *preparation* only - session settings, message/wire
//! fixtures, frame I/O, and the shared `Initiator <-> Acceptor` duplex pair
//! harness. Assertions and per-test verdicts (e.g. `is_new_order_single`)
//! stay in each test file so each test keeps owning what it verifies.
#![allow(
    dead_code,
    reason = "every consumer compiles its own copy and uses a different subset"
)]

use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    error::Error as StdError,
    fmt,
    io::ErrorKind,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::{NonZeroU8, NonZeroU16, NonZeroUsize},
    rc::Rc,
    time::Duration,
};

use easyfix_core::{
    base_messages::AdminBase,
    basic_types::{ApplVerId, FixStr, NonZeroLength, NonZeroSeqNum, TimePrecision, UtcTimestamp},
    deserializer::{RawMessageError, raw_message},
    fix_str,
    message::SessionMessage,
    version::Version,
};
use easyfix_session::{
    Acceptor, ConnectionDropReason, ConnectionEnd, ConnectionEndContext, ConnectionObserver,
    EndContext, InMemoryStorage, InMemoryStorageError, Initiator, InitiatorError, InputAction,
    IoOperation, MessagesStorage, Sender, SerializeError, SessionContext, SessionEnd,
    SessionEndReason, SessionHandler, SessionId, SessionSettings, StoreError, Termination,
    TimeoutKind,
};
use easyfix_test_messages::{Body, Header, Message, NewOrderSingle, Trailer};
use tokio::{
    io::{self, AsyncRead, AsyncReadExt, split},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::timeout,
};

/// Comparable copy of the session-end report for event assertions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionEndSnapshot {
    pub context: EndContext,
    pub termination: TerminationSnapshot,
    pub reset_unconfirmed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminationSnapshot {
    LocalClose,
    PeerClose,
    IoError {
        operation: IoOperation,
        kind: ErrorKind,
    },
    Timeout(TimeoutKind),
    SerializeError(SerializeErrorSnapshot),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerializeErrorSnapshot {
    MaxMessageSizeExceeded,
    EmptyValue,
    InvalidValue,
}

impl SessionEndSnapshot {
    pub const fn ended(context: EndContext, termination: TerminationSnapshot) -> Self {
        Self {
            context,
            termination,
            reset_unconfirmed: false,
        }
    }

    pub const fn closing(reason: SessionEndReason) -> Self {
        Self::ended(EndContext::Closing(reason), TerminationSnapshot::LocalClose)
    }
}

impl From<&SessionEnd> for SessionEndSnapshot {
    fn from(end: &SessionEnd) -> Self {
        let termination = match &end.termination {
            Termination::LocalClose => TerminationSnapshot::LocalClose,
            Termination::PeerClose => TerminationSnapshot::PeerClose,
            Termination::IoError { operation, error } => TerminationSnapshot::IoError {
                operation: *operation,
                kind: error.kind(),
            },
            Termination::Timeout(kind) => TerminationSnapshot::Timeout(*kind),
            Termination::SerializeError(error) => {
                TerminationSnapshot::SerializeError(match error {
                    SerializeError::MaxMessageSizeExceeded => {
                        SerializeErrorSnapshot::MaxMessageSizeExceeded
                    }
                    SerializeError::EmptyValue => SerializeErrorSnapshot::EmptyValue,
                    SerializeError::InvalidValue => SerializeErrorSnapshot::InvalidValue,
                })
            }
        };
        Self {
            context: end.context,
            termination,
            reset_unconfirmed: end.reset_unconfirmed,
        }
    }
}

/// Max message size shared by the test harnesses.
pub const DEFAULT_MAX_MESSAGE_SIZE: NonZeroLength = const { NonZeroLength::new(4096).unwrap() };

/// [`DEFAULT_MAX_MESSAGE_SIZE`] as a buffer length, for allocation and
/// storage constructors that take a plain `usize`.
pub const DEFAULT_MAX_MESSAGE_SIZE_BYTES: usize = DEFAULT_MAX_MESSAGE_SIZE.get() as usize;

/// Generous bound for awaiting an expected event/message.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Stand-in peer address for tests that drive a session task over an
/// in-memory duplex, which has no address of its own.
pub const TEST_PEER_ADDR: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 9876);

/// Baseline session settings for the test harnesses.
// Deliberately a full struct literal (no `..Default::default()`): adding a
// settings field forces the compiler to demand a decision here - and this
// is the only such literal in the test code, so it demands it once.
pub fn build_session_settings(heartbeat_secs: u16) -> SessionSettings {
    SessionSettings {
        heartbeat_interval: Some(
            NonZeroU16::new(heartbeat_secs).expect("heartbeat_secs must be non-zero"),
        ),
        auto_disconnect_after_no_heartbeat: const { NonZeroU8::new(1).unwrap() },
        auto_disconnect_after_no_logout: Duration::from_secs(10),
        auto_disconnect_after_no_logon_response: Duration::from_secs(10),
        write_timeout: Duration::from_secs(30),
        max_message_size: DEFAULT_MAX_MESSAGE_SIZE,
        send_redundant_resend_requests: false,
        inbound_recovery_timeout: Duration::from_secs(30),
        max_inbound_queued_messages: None,
        check_comp_id: true,
        max_latency: Some(Duration::from_secs(120)),
        time_precision: TimePrecision::Millis,
        sender_default_appl_ver_id: ApplVerId::Fix50Sp2,
        enable_next_expected_msg_seq_num: false,
        preserve_seq_num_on_logon_refusal: false,
        verify_logout: true,
        verify_test_request_id: true,
        persist_messages: true,
        max_outbound_queued_messages: None,
        max_outbound_lag: None,
        // Baseline reset tests explicitly permit both methods; production
        // defaults require opting in to each bilateral agreement.
        accept_reset_on_connect: true,
        accept_reset_in_session: true,
        running_session_reset_timeout: Duration::from_secs(30),
        resend_batch_size: const { NonZeroUsize::new(1).unwrap() },
        queued_batch_size: const { NonZeroUsize::new(1).unwrap() },
    }
}

/// Build a `NewOrderSingle` with an empty header, as an application stages
/// it: the engine fills the header at transmit time, so tests must not
/// pre-populate it.
pub fn new_order_single_with_empty_header() -> Box<Message> {
    Box::new(Message {
        header: Header::default(),
        body: Box::new(Body::NewOrderSingle(NewOrderSingle {
            cl_ord_id: fix_str!("ORD001").to_owned(),
            symbol: fix_str!("SYMBOL1").to_owned(),
            transact_time: UtcTimestamp::now(TimePrecision::Nanos),
            ..NewOrderSingle::default()
        })),
        trailer: Trailer::default(),
    })
}

/// Serialize a message into a freshly-allocated `Vec<u8>` sized for the test
/// buffer. Pure fixture - no assertions on the message's content.
pub fn serialize_message(msg: &Message) -> Vec<u8> {
    let mut buf = vec![0u8; DEFAULT_MAX_MESSAGE_SIZE_BYTES];
    let len = msg.serialize(&mut buf).expect("serialize failed");
    buf.truncate(len);
    buf
}

/// [`ConnectionObserver`] that records every drop it is told about.
/// `ConnectionEnd` borrows from the session task, so each event is
/// flattened into an owned summary, with the identity-carrying reasons
/// rendered as `<kind>:<session id>`.
#[derive(Default)]
pub struct RecordingObserver {
    seen: RefCell<Vec<(SocketAddr, String)>>,
}

impl RecordingObserver {
    /// The summaries of every drop so far, in order.
    pub fn summaries(&self) -> Vec<String> {
        self.seen
            .borrow()
            .iter()
            .map(|(_, summary)| summary.clone())
            .collect()
    }

    /// The peer address of every drop so far, in order.
    pub fn peer_addrs(&self) -> Vec<SocketAddr> {
        self.seen.borrow().iter().map(|(addr, _)| *addr).collect()
    }
}

pub fn summarize(end: ConnectionEnd<'_>) -> String {
    let reason = match (end.context, end.termination) {
        (ConnectionEndContext::AwaitingFirstMessage, Termination::PeerClose) => {
            return "closed".to_owned();
        }
        (ConnectionEndContext::AwaitingFirstMessage, Termination::Timeout(TimeoutKind::Logon)) => {
            return "timeout".to_owned();
        }
        (
            ConnectionEndContext::AwaitingFirstMessage,
            Termination::IoError {
                operation: IoOperation::Read,
                error,
            },
        ) => return format!("io_error:{:?}:{error}", error.kind()),
        (ConnectionEndContext::AdmissionRejected(reason), Termination::LocalClose) => reason,
        unexpected => panic!("unexpected connection end: {unexpected:?}"),
    };
    match reason {
        ConnectionDropReason::AcceptorSuspended => "acceptor_suspended".to_owned(),
        ConnectionDropReason::FirstMessageUndecodable(_) => "undecodable".to_owned(),
        ConnectionDropReason::FirstMessageTooLarge => "too_large".to_owned(),
        ConnectionDropReason::FirstMessageNotLogon => "not_logon".to_owned(),
        ConnectionDropReason::UnknownSession(id) => format!("unknown:{id}"),
        ConnectionDropReason::SessionAlreadyActive(id) => format!("active:{id}"),
        ConnectionDropReason::SessionSuspended(id) => format!("suspended:{id}"),
        ConnectionDropReason::HandlerInitFailed { session_id, error } => {
            format!("handler_init:{session_id}:{error}")
        }
    }
}

impl ConnectionObserver for RecordingObserver {
    fn on_connection_dropped(&self, peer_addr: SocketAddr, end: ConnectionEnd<'_>) {
        self.seen.borrow_mut().push((peer_addr, summarize(end)));
    }
}

/// Read one complete FIX message from `reader`, using `buf` as a persistent
/// scratch buffer across calls. Any bytes past the first parsed message are
/// retained in `buf` so the next call can consume them without losing data.
pub async fn read_one_message<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Box<Message> {
    try_read_one_message(reader, buf)
        .await
        .expect("unexpected EOF while reading FIX message")
}

/// Like [`read_one_message`] but returns `None` on a clean EOF instead of
/// panicking - lets a test distinguish "peer sent a message" from "peer
/// closed the connection".
pub async fn try_read_one_message<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> Option<Box<Message>> {
    loop {
        // Try parsing whatever is already buffered before reading more.
        if !buf.is_empty() {
            match raw_message(buf) {
                Ok((leftover, raw)) => {
                    let leftover_len = leftover.len();
                    let msg = Message::from_raw_message(raw).expect("parse failed");
                    let consumed = buf.len() - leftover_len;
                    buf.drain(..consumed);
                    return Some(msg);
                }
                Err(RawMessageError::Incomplete) => {}
                Err(e) => panic!("raw_message error: {e}"),
            }
        }
        let mut tmp = [0u8; 1024];
        let n = reader.read(&mut tmp).await.expect("read failed");
        if n == 0 {
            return None; // clean EOF
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StorageSnapshot {
    pub sender: NonZeroSeqNum,
    pub target: NonZeroSeqNum,
    pub messages: BTreeMap<NonZeroSeqNum, Vec<u8>>,
}

/// An in-memory backend whose actual stores and counters are observable
/// without borrowing storage out of a running session.
pub(crate) struct ObservedStorage {
    inner: InMemoryStorage,
    snapshot: Rc<RefCell<StorageSnapshot>>,
}

impl ObservedStorage {
    pub(crate) fn new(max: usize) -> (Self, Rc<RefCell<StorageSnapshot>>) {
        let inner = InMemoryStorage::new(max);
        let snapshot = Rc::new(RefCell::new(StorageSnapshot {
            sender: inner.next_sender_msg_seq_num(),
            target: inner.next_target_msg_seq_num(),
            messages: BTreeMap::new(),
        }));
        (
            Self {
                inner,
                snapshot: snapshot.clone(),
            },
            snapshot,
        )
    }
}

impl MessagesStorage for ObservedStorage {
    type Error = InMemoryStorageError;

    fn store(
        &mut self,
        seq: NonZeroSeqNum,
        serialize: impl FnOnce(&mut [u8]) -> Result<usize, SerializeError>,
    ) -> Result<(), StoreError<Self::Error>> {
        self.inner.store(seq, |buf| {
            let len = serialize(buf)?;
            self.snapshot
                .borrow_mut()
                .messages
                .insert(seq, buf[..len].to_vec());
            Ok(len)
        })
    }

    async fn fetch(
        &mut self,
        seq: NonZeroSeqNum,
        end: NonZeroSeqNum,
    ) -> Result<&[u8], Self::Error> {
        self.inner.fetch(seq, end).await
    }

    fn next_sender_msg_seq_num(&self) -> NonZeroSeqNum {
        self.inner.next_sender_msg_seq_num()
    }

    fn next_target_msg_seq_num(&self) -> NonZeroSeqNum {
        self.inner.next_target_msg_seq_num()
    }

    fn set_next_sender_msg_seq_num(&mut self, seq: NonZeroSeqNum) -> Result<(), Self::Error> {
        self.inner.set_next_sender_msg_seq_num(seq)?;
        self.snapshot.borrow_mut().sender = seq;
        Ok(())
    }

    fn set_next_target_msg_seq_num(&mut self, seq: NonZeroSeqNum) -> Result<(), Self::Error> {
        self.inner.set_next_target_msg_seq_num(seq)?;
        self.snapshot.borrow_mut().target = seq;
        Ok(())
    }

    fn reset(&mut self) -> Result<(), Self::Error> {
        self.inner.reset()?;
        let mut snapshot = self.snapshot.borrow_mut();
        snapshot.sender = NonZeroSeqNum::new(1).unwrap();
        snapshot.target = NonZeroSeqNum::new(1).unwrap();
        snapshot.messages.clear();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Shared Initiator <-> Acceptor duplex pair fixtures
// ---------------------------------------------------------------------------

/// Acceptor-side session id with configurable TargetCompID (`SENDER -> target`).
pub fn acceptor_session_id_for(target: &'static FixStr) -> SessionId {
    SessionId::new(
        Version::FIXT11,
        fix_str!("SENDER").to_owned(),
        target.to_owned(),
    )
}

/// Initiator-side session id mirrored to [`acceptor_session_id_for`].
pub fn initiator_session_id_for(own_sender: &'static FixStr) -> SessionId {
    SessionId::new(
        Version::FIXT11,
        own_sender.to_owned(),
        fix_str!("SENDER").to_owned(),
    )
}

pub fn acceptor_session_id() -> SessionId {
    acceptor_session_id_for(fix_str!("TARGET"))
}

pub fn initiator_session_id() -> SessionId {
    initiator_session_id_for(fix_str!("TARGET"))
}

pub enum DuplexEvent {
    SessionReady(SessionId, Sender<Message>),
    SessionEnd(SessionId, SessionEndSnapshot),
    AppMsgIn(SessionId, Box<Message>),
    AdminMsgIn(SessionId, Box<Message>),
}

impl fmt::Debug for DuplexEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DuplexEvent::SessionReady(id, _) => f.debug_tuple("SessionReady").field(id).finish(),
            DuplexEvent::SessionEnd(id, reason) => {
                f.debug_tuple("SessionEnd").field(id).field(reason).finish()
            }
            DuplexEvent::AppMsgIn(id, msg) => f
                .debug_tuple("AppMsgIn")
                .field(id)
                .field(&SessionMessage::name(msg.as_ref()))
                .finish(),
            DuplexEvent::AdminMsgIn(id, msg) => f
                .debug_tuple("AdminMsgIn")
                .field(id)
                .field(&SessionMessage::name(msg.as_ref()))
                .finish(),
        }
    }
}

/// Optional test-side hooks for pausing inbound callbacks or injecting a panic.
#[derive(Clone, Default)]
pub struct HandlerControls {
    panic_next_app_in: Rc<Cell<bool>>,
    app_in_gate: Rc<RefCell<Option<oneshot::Receiver<()>>>>,
    logout_in_gate: Rc<RefCell<Option<oneshot::Receiver<()>>>>,
}

impl HandlerControls {
    pub fn arm_panic_once(&self) {
        self.panic_next_app_in.set(true);
    }

    pub fn is_panic_armed(&self) -> bool {
        self.panic_next_app_in.get()
    }

    /// Block the next `on_app_msg_in` until the returned sender fires.
    pub fn gate_app_in(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.app_in_gate.borrow_mut() = Some(rx);
        tx
    }

    /// Block the next inbound `Logout` in `on_admin_msg_in` (after recording
    /// `DuplexEvent::AdminMsgIn`) until the returned sender fires.
    pub fn gate_logout_in(&self) -> oneshot::Sender<()> {
        let (tx, rx) = oneshot::channel();
        *self.logout_in_gate.borrow_mut() = Some(rx);
        tx
    }
}

pub struct DuplexHandler {
    session_id: SessionId,
    events_tx: mpsc::UnboundedSender<DuplexEvent>,
    controls: HandlerControls,
}

impl SessionHandler<Message> for DuplexHandler {
    fn on_output_error(&mut self, _msg: Box<Message>, _error: &SerializeError) {}

    async fn on_session_ready(&mut self, session_id: &SessionId, sender: Sender<Message>) {
        let _ = self
            .events_tx
            .send(DuplexEvent::SessionReady(session_id.clone(), sender));
    }

    async fn on_session_end(&mut self, session_id: &SessionId, reason: SessionEnd) {
        let _ = self.events_tx.send(DuplexEvent::SessionEnd(
            session_id.clone(),
            SessionEndSnapshot::from(&reason),
        ));
    }

    async fn on_app_msg_in(&mut self, msg: Box<Message>) -> InputAction {
        if self.controls.panic_next_app_in.replace(false) {
            panic!("injected application panic");
        }
        let gate = self.controls.app_in_gate.borrow_mut().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        let _ = self
            .events_tx
            .send(DuplexEvent::AppMsgIn(self.session_id.clone(), msg));
        InputAction::Accept
    }

    async fn on_admin_msg_in(&mut self, msg: &Message) -> InputAction {
        let _ = self.events_tx.send(DuplexEvent::AdminMsgIn(
            self.session_id.clone(),
            Box::new(msg.clone()),
        ));
        if matches!(msg.try_as_admin(), Some(AdminBase::Logout(_))) {
            let gate = self.controls.logout_in_gate.borrow_mut().take();
            if let Some(gate) = gate {
                let _ = gate.await;
            }
        }
        InputAction::Accept
    }
}

pub type DuplexHandlerResult = Result<DuplexHandler, Box<dyn StdError>>;

pub fn duplex_handler(
    events_tx: mpsc::UnboundedSender<DuplexEvent>,
    controls: HandlerControls,
) -> impl AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult {
    async move |ctx: &SessionContext<'_>| {
        Ok(DuplexHandler {
            session_id: ctx.session_id().clone(),
            events_tx: events_tx.clone(),
            controls: controls.clone(),
        })
    }
}

pub fn register_in_memory_session<A, H>(
    acceptor: &Acceptor<Message, InMemoryStorage, A>,
    sid: SessionId,
    settings: SessionSettings,
) where
    A: AsyncFn(&SessionContext<'_>) -> Result<H, Box<dyn StdError>> + 'static,
    H: SessionHandler<Message> + 'static,
{
    acceptor
        .register_session(sid, settings, |_id, max_message_size| {
            Ok(InMemoryStorage::new(max_message_size))
        })
        .expect("register session");
}

pub struct DuplexConnection {
    pub acc_handle: JoinHandle<()>,
    pub ini_handle: JoinHandle<Result<(), InitiatorError>>,
    pub acc_sender: Sender<Message>,
    pub ini_sender: Sender<Message>,
}

impl DuplexConnection {
    pub async fn join(self) {
        self.acc_handle.await.expect("acceptor task");
        self.ini_handle
            .await
            .expect("initiator task")
            .expect("handler initialization");
    }
}

pub struct DuplexPair<F, S: MessagesStorage = InMemoryStorage> {
    pub acceptor: Acceptor<Message, S, F>,
    pub initiator: Initiator<Message, S, F>,
    pub acc_events: mpsc::UnboundedReceiver<DuplexEvent>,
    pub ini_events: mpsc::UnboundedReceiver<DuplexEvent>,
    pub acc_controls: HandlerControls,
    pub ini_controls: HandlerControls,
}

pub fn duplex_pair(
    acc_settings: SessionSettings,
    ini_settings: SessionSettings,
) -> DuplexPair<impl AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult> {
    let (acc_tx, acc_events) = mpsc::unbounded_channel();
    let (ini_tx, ini_events) = mpsc::unbounded_channel();
    let acc_controls = HandlerControls::default();
    let ini_controls = HandlerControls::default();
    let acceptor = Acceptor::new(duplex_handler(acc_tx, acc_controls.clone()));
    register_in_memory_session(&acceptor, acceptor_session_id(), acc_settings);
    let initiator = Initiator::new(
        initiator_session_id(),
        ini_settings,
        duplex_handler(ini_tx, ini_controls.clone()),
        |_id, max_message_size| Ok(InMemoryStorage::new(max_message_size)),
    )
    .expect("initiator settings valid");
    DuplexPair {
        acceptor,
        initiator,
        acc_events,
        ini_events,
        acc_controls,
        ini_controls,
    }
}

pub fn duplex_pair_with_storage<S: MessagesStorage + 'static>(
    acc_settings: SessionSettings,
    ini_settings: SessionSettings,
    acc_storage: S,
    ini_storage: S,
) -> DuplexPair<impl AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult, S> {
    let (acc_tx, acc_events) = mpsc::unbounded_channel();
    let (ini_tx, ini_events) = mpsc::unbounded_channel();
    let acc_controls = HandlerControls::default();
    let ini_controls = HandlerControls::default();
    let acceptor = Acceptor::new(duplex_handler(acc_tx, acc_controls.clone()));
    acceptor
        .register_session(acceptor_session_id(), acc_settings, |_, _| Ok(acc_storage))
        .expect("register session");
    let initiator = Initiator::new(
        initiator_session_id(),
        ini_settings,
        duplex_handler(ini_tx, ini_controls.clone()),
        |_, _| Ok(ini_storage),
    )
    .expect("initiator settings valid");
    DuplexPair {
        acceptor,
        initiator,
        acc_events,
        ini_events,
        acc_controls,
        ini_controls,
    }
}

impl<F, S> DuplexPair<F, S>
where
    S: MessagesStorage + 'static,
    F: AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult + 'static,
{
    pub fn spawn(
        &self,
        pipe_size: usize,
    ) -> (JoinHandle<()>, JoinHandle<Result<(), InitiatorError>>) {
        let (acc_stream, ini_stream) = io::duplex(pipe_size);
        let (acc_r, acc_w) = split(acc_stream);
        let (ini_r, ini_w) = split(ini_stream);
        let acc_handle = self.acceptor.run_session(acc_r, acc_w, TEST_PEER_ADDR);
        let ini_handle = self.initiator.run_session(ini_r, ini_w, None);
        (acc_handle, ini_handle)
    }

    pub async fn connect(&mut self, pipe_size: usize) -> DuplexConnection {
        let (acc_handle, ini_handle) = self.spawn(pipe_size);
        let ini_sender = wait_for_session_ready(&mut self.ini_events).await;
        let acc_sender = wait_for_session_ready(&mut self.acc_events).await;
        // Wait for the initiator to process the Logon ACK so both sides are
        // fully Established and both event queues are empty on return.
        wait_until(
            &mut self.ini_events,
            |e| matches!(e, DuplexEvent::AdminMsgIn(_, m) if matches!(m.try_as_admin(), Some(AdminBase::Logon(_)))),
        )
        .await;
        DuplexConnection {
            acc_handle,
            ini_handle,
            acc_sender,
            ini_sender,
        }
    }
}

/// One named `Initiator <-> Acceptor` session registered on a shared acceptor.
pub struct NamedInitiator<FI> {
    pub acc_sid: SessionId,
    pub initiator: Initiator<Message, InMemoryStorage, FI>,
    pub ini_events: mpsc::UnboundedReceiver<DuplexEvent>,
    pub ini_controls: HandlerControls,
    pub acc_handle: JoinHandle<()>,
    pub ini_handle: JoinHandle<Result<(), InitiatorError>>,
    pub ini_sender: Sender<Message>,
}

impl<FI> NamedInitiator<FI> {
    pub async fn join(self) {
        self.acc_handle.await.expect("acceptor task");
        self.ini_handle
            .await
            .expect("initiator task")
            .expect("handler initialization");
    }
}

/// Register `target` on `acceptor`, build a matching `Initiator`, connect them
/// over a duplex pipe, and wait until both sides emit `SessionReady`.
pub async fn connect_named_initiator<FA>(
    acceptor: &Acceptor<Message, InMemoryStorage, FA>,
    acc_events: &mut mpsc::UnboundedReceiver<DuplexEvent>,
    target: &'static FixStr,
    settings: SessionSettings,
    pipe_size: usize,
) -> NamedInitiator<impl AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult + use<FA>>
where
    FA: AsyncFn(&SessionContext<'_>) -> DuplexHandlerResult + 'static,
{
    let acc_sid = acceptor_session_id_for(target);
    register_in_memory_session(acceptor, acc_sid.clone(), settings.clone());
    let (ini_tx, mut ini_events) = mpsc::unbounded_channel();
    let ini_controls = HandlerControls::default();
    let initiator = Initiator::new(
        initiator_session_id_for(target),
        settings,
        duplex_handler(ini_tx, ini_controls.clone()),
        |_id, max_message_size| Ok(InMemoryStorage::new(max_message_size)),
    )
    .expect("initiator settings valid");
    let (acc_stream, ini_stream) = io::duplex(pipe_size);
    let (acc_r, acc_w) = split(acc_stream);
    let (ini_r, ini_w) = split(ini_stream);
    let acc_handle = acceptor.run_session(acc_r, acc_w, TEST_PEER_ADDR);
    let ini_handle = initiator.run_session(ini_r, ini_w, None);
    let ini_sender = wait_for_session_ready(&mut ini_events).await;
    let _ = wait_for_session_ready_of(acc_events, &acc_sid).await;
    wait_until(
        &mut ini_events,
        |e| matches!(e, DuplexEvent::AdminMsgIn(_, m) if matches!(m.try_as_admin(), Some(AdminBase::Logon(_)))),
    )
    .await;
    NamedInitiator {
        acc_sid,
        initiator,
        ini_events,
        ini_controls,
        acc_handle,
        ini_handle,
        ini_sender,
    }
}

pub async fn recv_event(rx: &mut mpsc::UnboundedReceiver<DuplexEvent>) -> DuplexEvent {
    timeout(TEST_TIMEOUT, rx.recv())
        .await
        .expect("timeout waiting for DuplexEvent")
        .expect("events channel closed")
}

pub async fn wait_until<F>(
    rx: &mut mpsc::UnboundedReceiver<DuplexEvent>,
    mut predicate: F,
) -> DuplexEvent
where
    F: FnMut(&DuplexEvent) -> bool,
{
    loop {
        let event = recv_event(rx).await;
        if predicate(&event) {
            return event;
        }
    }
}

pub async fn wait_for_session_ready(
    rx: &mut mpsc::UnboundedReceiver<DuplexEvent>,
) -> Sender<Message> {
    match wait_until(rx, |e| matches!(e, DuplexEvent::SessionReady(..))).await {
        DuplexEvent::SessionReady(_, sender) => sender,
        _ => unreachable!(),
    }
}

pub async fn wait_for_session_end(
    rx: &mut mpsc::UnboundedReceiver<DuplexEvent>,
) -> SessionEndSnapshot {
    match wait_until(rx, |e| matches!(e, DuplexEvent::SessionEnd(..))).await {
        DuplexEvent::SessionEnd(_, reason) => reason,
        _ => unreachable!(),
    }
}

pub async fn wait_for_session_ready_of(
    rx: &mut mpsc::UnboundedReceiver<DuplexEvent>,
    expected: &SessionId,
) -> Sender<Message> {
    loop {
        let event = recv_event(rx).await;
        if let DuplexEvent::SessionReady(sid, sender) = event
            && sid == *expected
        {
            return sender;
        }
    }
}

pub async fn wait_for_session_end_of(
    rx: &mut mpsc::UnboundedReceiver<DuplexEvent>,
    expected: &SessionId,
) -> SessionEndSnapshot {
    loop {
        let event = recv_event(rx).await;
        if let DuplexEvent::SessionEnd(sid, reason) = event
            && sid == *expected
        {
            return reason;
        }
    }
}
