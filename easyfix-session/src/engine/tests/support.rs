use std::{
    assert_matches,
    collections::VecDeque,
    future::Future,
    io, mem,
    pin::pin,
    ptr,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use easyfix_core::{
    base_messages::{
        AdminBase, LogonBase, LogoutBase, MsgTypeBase, RejectBase, SessionRejectReasonBase,
        SessionStatusBase, TestRequestBase,
    },
    basic_types::{FixStr, FixString, Int, MsgTypeField, SeqNum},
    deserializer::raw_message,
    fix_str,
    message::{DeserializeError, HeaderAccess, SessionMessage},
    serializer::SerializeError,
};
use easyfix_test_messages::Message;

use crate::{
    application::{
        EndContext, InputAction, InputError, IoOperation, SessionEnd, SessionEndReason,
        SessionHandler, Termination, ValidationError,
    },
    engine::{
        FatalError, InputResult, LoopExit, OutboundPolicy, OutboundStep, PendingOutput, ResendStep,
        SessionEngine,
    },
    initiator::SessionStart,
    io::{ControlMsg, sender::Sender, time::TimerBackend},
    messages_storage::{InMemoryStorage, MessagesStorage},
    session_id::SessionId,
    settings::SessionSettings,
    test_helpers::{self, SerializeErrorSnapshot, as_admin, nz_seq},
};

/// Helper: check msg_type via the SessionMessage trait (returns MsgTypeField
/// which implements PartialEq<MsgTypeBase>). The concrete Message type has an
/// inherent msg_type() returning MsgType - we need the trait version.
#[track_caller]
pub(super) fn assert_msg_type(msg: &Message, expected: MsgTypeBase) {
    assert_eq!(SessionMessage::msg_type(msg), expected);
}

#[track_caller]
pub(super) fn expect_logon(msg: &Message) -> LogonBase {
    assert_msg_type(msg, MsgTypeBase::Logon);
    let AdminBase::Logon(logon) = as_admin(msg) else {
        panic!("expected Logon, got {msg:?}");
    };
    logon
}

#[track_caller]
pub(super) fn expect_logout(msg: &Message) -> LogoutBase<'_> {
    assert_msg_type(msg, MsgTypeBase::Logout);
    let AdminBase::Logout(logout) = as_admin(msg) else {
        panic!("expected Logout, got {msg:?}");
    };
    logout
}

#[track_caller]
pub(super) fn expect_test_request(msg: &Message) -> TestRequestBase<'_> {
    assert_msg_type(msg, MsgTypeBase::TestRequest);
    let AdminBase::TestRequest(tr) = as_admin(msg) else {
        panic!("expected TestRequest, got {msg:?}");
    };
    tr
}

/// Assert that `msg` is a `Reject<3>` with the expected reference fields and
/// `SessionRejectReason`, returning the decoded payload for optional extra checks.
#[track_caller]
pub(super) fn assert_reject(
    msg: &Message,
    ref_seq_num: SeqNum,
    ref_tag_id: Option<Int>,
    reason: SessionRejectReasonBase,
) -> RejectBase<'_> {
    assert_msg_type(msg, MsgTypeBase::Reject);
    let AdminBase::Reject(reject) = as_admin(msg) else {
        panic!("expected Reject, got {msg:?}");
    };
    assert_eq!(reject.ref_seq_num, ref_seq_num);
    assert_eq!(reject.ref_tag_id, ref_tag_id);
    assert_eq!(reject.session_reject_reason, Some(reason.into()));
    reject
}

/// Assert that `msg` is a `Logout<5>` carrying exact `Text(58)`.
#[track_caller]
pub(super) fn assert_logout_text<'a>(msg: &'a Message, expected_text: &FixStr) -> LogoutBase<'a> {
    let logout = expect_logout(msg);
    assert_eq!(logout.text.as_deref(), Some(expected_text));
    logout
}

/// Assert that `msg` is a `Logout<5>` carrying exact `SessionStatus(1409)`.
#[track_caller]
pub(super) fn assert_logout_status(
    msg: &Message,
    expected_status: SessionStatusBase,
) -> LogoutBase<'_> {
    let logout = expect_logout(msg);
    assert_eq!(logout.session_status, Some(expected_status.into()));
    logout
}

/// Assert that `msg` is a `SequenceReset-GapFill` with `PossDupFlag=Y`,
/// `MsgSeqNum == seq_num`, and `NewSeqNo == new_seq_no`.
#[track_caller]
pub(super) fn assert_gap_fill(msg: &Message, seq_num: SeqNum, new_seq_no: SeqNum) {
    assert_msg_type(msg, MsgTypeBase::SequenceReset);
    assert_eq!(msg.msg_seq_num(), seq_num);
    assert_eq!(msg.poss_dup_flag(), Some(true));
    let AdminBase::SequenceReset(sr) = as_admin(msg) else {
        panic!("expected SequenceReset, got {msg:?}");
    };
    assert_eq!(sr.gap_fill_flag, Some(true));
    assert_eq!(sr.new_seq_no, new_seq_no);
}

/// Assert that `msg` is a `ResendRequest<2>` for `begin..=end`.
#[track_caller]
pub(super) fn assert_resend_request(msg: &Message, begin: SeqNum, end: SeqNum) {
    assert_msg_type(msg, MsgTypeBase::ResendRequest);
    let AdminBase::ResendRequest(rr) = as_admin(msg) else {
        panic!("expected ResendRequest, got {msg:?}");
    };
    assert_eq!(rr.begin_seq_no, begin);
    assert_eq!(rr.end_seq_no, end);
}

/// Assert that `out` contains a single `ResendRequest<2>` for `begin..=end`.
#[track_caller]
pub(super) fn assert_single_resend_request(out: &[Message], begin: SeqNum, end: SeqNum) {
    assert_eq!(out.len(), 1, "expected a single ResendRequest, got {out:?}");
    assert_resend_request(&out[0], begin, end);
}

/// Build an inbound `Logon<A>` matching [`test_helpers::default_session_id`].
pub(super) fn inbound_logon(seq_num: SeqNum) -> Box<Message> {
    test_helpers::logon(seq_num, fix_str!("TARGET"), fix_str!("SENDER"))
}

/// Build an inbound `Logon<A>` with custom options matching
/// [`test_helpers::default_session_id`].
pub(super) fn inbound_logon_with(
    seq_num: SeqNum,
    heart_bt_int: Int,
    reset_seq_num_flag: Option<bool>,
    next_expected_msg_seq_num: Option<SeqNum>,
) -> Box<Message> {
    test_helpers::logon_with_options(
        seq_num,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        heart_bt_int,
        reset_seq_num_flag,
        next_expected_msg_seq_num,
    )
}

/// Trigger a running-session reset barrier and return the emitted probe's `TestReqID`.
#[track_caller]
pub(super) fn request_reset_probe<S: MessagesStorage>(driver: &mut EngineDriver<S>) -> FixString {
    let out = driver.step_control(ControlMsg::ResetRunningSession);
    assert_eq!(out.len(), 1);
    expect_test_request(&out[0]).test_req_id.into_owned()
}

#[track_caller]
fn poll_ready<F: Future>(future: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    match pin!(future).poll(&mut cx) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("test storage or handler future must be immediately ready"),
    }
}

fn snapshot_serialize_error(error: &SerializeError) -> SerializeErrorSnapshot {
    match error {
        SerializeError::MaxMessageSizeExceeded => SerializeErrorSnapshot::MaxMessageSizeExceeded,
        SerializeError::EmptyValue => SerializeErrorSnapshot::EmptyValue,
        SerializeError::InvalidValue => SerializeErrorSnapshot::InvalidValue,
    }
}

/// Timeout events that can be delivered to [`EngineDriver::step_timeout`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TimeoutEvent {
    Input,
    Output,
    Logon,
    Logout,
    PeerClose,
    Reset,
    InboundRecovery,
}

/// Recorded `SessionHandler::on_input_error` callback invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RecordedInputError {
    Deserialize {
        has_header: bool,
        display: String,
    },
    Validation {
        seq_num: SeqNum,
        msg_type: MsgTypeField,
        msg_ptr: usize,
        error: ValidationError,
    },
}

/// Recorded `SessionHandler::on_output_error` callback invocation.
#[derive(Debug)]
pub(super) struct RecordedOutputError {
    pub msg: Box<Message>,
    pub error: SerializeErrorSnapshot,
}

type InputErrorHook = Box<dyn FnMut(&InputError<'_, Message>)>;

/// Configurable recording [`SessionHandler`] owned by [`EngineDriver`].
pub(super) struct TestHandler {
    admin_actions: VecDeque<InputAction>,
    app_actions: VecDeque<InputAction>,
    should_gap_fill_fn: Box<dyn FnMut(&Message) -> bool>,
    on_admin_msg_out_fn: Box<dyn FnMut(&mut Message)>,
    on_app_msg_out_fn: Box<dyn FnMut(&mut Message)>,
    on_input_error_fn: InputErrorHook,
    admin_in: Vec<(SeqNum, MsgTypeField)>,
    app_in: Vec<Message>,
    admin_out_count: usize,
    app_out_count: usize,
    input_errors: Vec<RecordedInputError>,
    output_errors: Vec<RecordedOutputError>,
}

impl Default for TestHandler {
    fn default() -> Self {
        Self {
            admin_actions: VecDeque::new(),
            app_actions: VecDeque::new(),
            should_gap_fill_fn: Box::new(|_| false),
            on_admin_msg_out_fn: Box::new(|_| {}),
            on_app_msg_out_fn: Box::new(|_| {}),
            on_input_error_fn: Box::new(|_| {}),
            admin_in: Vec::new(),
            app_in: Vec::new(),
            admin_out_count: 0,
            app_out_count: 0,
            input_errors: Vec::new(),
            output_errors: Vec::new(),
        }
    }
}

impl TestHandler {
    /// Queue the action returned by the next `on_admin_msg_in` call.
    pub(super) fn push_admin_action(&mut self, action: InputAction) {
        self.admin_actions.push_back(action);
    }

    /// Queue the action returned by the next `on_app_msg_in` call.
    pub(super) fn push_app_action(&mut self, action: InputAction) {
        self.app_actions.push_back(action);
    }

    /// Configure `should_gap_fill` during resend processing.
    #[allow(
        dead_code,
        reason = "available for resend gap-fill policy tests in EngineDriver"
    )]
    pub(super) fn set_should_gap_fill(&mut self, f: impl FnMut(&Message) -> bool + 'static) {
        self.should_gap_fill_fn = Box::new(f);
    }

    /// Configure a mutation hook invoked on every outgoing admin message.
    pub(super) fn set_on_admin_msg_out(&mut self, f: impl FnMut(&mut Message) + 'static) {
        self.on_admin_msg_out_fn = Box::new(f);
    }

    /// Configure a mutation hook invoked on every outgoing application message.
    #[allow(
        dead_code,
        reason = "available for outbound application hook tests in EngineDriver"
    )]
    pub(super) fn set_on_app_msg_out(&mut self, f: impl FnMut(&mut Message) + 'static) {
        self.on_app_msg_out_fn = Box::new(f);
    }

    /// Configure a hook invoked on every `on_input_error` callback.
    pub(super) fn set_on_input_error(&mut self, f: impl FnMut(&InputError<'_, Message>) + 'static) {
        self.on_input_error_fn = Box::new(f);
    }

    pub(super) fn admin_in(&self) -> &[(SeqNum, MsgTypeField)] {
        &self.admin_in
    }

    pub(super) fn app_in(&self) -> &[Message] {
        &self.app_in
    }

    pub(super) fn admin_out_count(&self) -> usize {
        self.admin_out_count
    }

    pub(super) fn app_out_count(&self) -> usize {
        self.app_out_count
    }

    pub(super) fn input_errors(&self) -> &[RecordedInputError] {
        &self.input_errors
    }

    pub(super) fn output_errors(&self) -> &[RecordedOutputError] {
        &self.output_errors
    }

    pub(super) fn take_output_errors(&mut self) -> Vec<RecordedOutputError> {
        mem::take(&mut self.output_errors)
    }
}

impl SessionHandler<Message> for TestHandler {
    async fn on_session_ready(&mut self, _session_id: &SessionId, _sender: Sender<Message>) {}

    async fn on_session_end(&mut self, _session_id: &SessionId, _end: SessionEnd) {}

    async fn on_app_msg_in(&mut self, msg: Box<Message>) -> InputAction {
        self.app_in.push(*msg);
        self.app_actions.pop_front().unwrap_or(InputAction::Accept)
    }

    async fn on_admin_msg_in(&mut self, msg: &Message) -> InputAction {
        self.admin_in
            .push((msg.msg_seq_num(), SessionMessage::msg_type(msg)));
        self.admin_actions
            .pop_front()
            .unwrap_or(InputAction::Accept)
    }

    fn on_admin_msg_out(&mut self, msg: &mut Message) {
        self.admin_out_count += 1;
        (self.on_admin_msg_out_fn)(msg);
    }

    fn on_app_msg_out(&mut self, msg: &mut Message) {
        self.app_out_count += 1;
        (self.on_app_msg_out_fn)(msg);
    }

    fn should_gap_fill(&mut self, msg: &Message) -> bool {
        (self.should_gap_fill_fn)(msg)
    }

    fn on_input_error(&mut self, error: InputError<'_, Message>) {
        (self.on_input_error_fn)(&error);
        let recorded = match error {
            InputError::Deserialize(error) => RecordedInputError::Deserialize {
                has_header: error.header.is_some(),
                display: error.to_string(),
            },
            InputError::Validation { msg, error } => RecordedInputError::Validation {
                seq_num: msg.msg_seq_num(),
                msg_type: SessionMessage::msg_type(msg),
                msg_ptr: ptr::from_ref(msg).addr(),
                error: error.clone(),
            },
        };
        self.input_errors.push(recorded);
    }

    fn on_output_error(&mut self, msg: Box<Message>, error: &SerializeError) {
        self.output_errors.push(RecordedOutputError {
            msg,
            error: snapshot_serialize_error(error),
        });
    }
}

/// Black-box driver for [`SessionEngine`] tests.
///
/// Executes complete external protocol steps matching the IO loop and exposes
/// only wire messages, storage state, recorded [`SessionHandler`] callbacks,
/// external deadlines, and [`SessionEnd`].
pub(super) struct EngineDriver<S = InMemoryStorage> {
    engine: SessionEngine<Message>,
    storage: S,
    handler: TestHandler,
    sender: Sender<Message>,
    opened: bool,
    next_write_error: Option<io::Error>,
    last_raw_wire: Vec<Vec<u8>>,
}

impl EngineDriver<InMemoryStorage> {
    /// Create an idle (pre-logon) driver backed by a fresh [`InMemoryStorage`].
    pub(super) fn new(settings: SessionSettings) -> Self {
        let storage = InMemoryStorage::new(usize::from(settings.max_message_size.get()));
        Self::with_storage(settings, storage)
    }

    /// Create an already-established driver backed by a fresh [`InMemoryStorage`].
    pub(super) fn logged_on(settings: SessionSettings) -> Self {
        let storage = InMemoryStorage::new(usize::from(settings.max_message_size.get()));
        Self::logged_on_with_storage(settings, storage)
    }
}

impl<S: MessagesStorage> EngineDriver<S> {
    /// Create an idle (pre-logon) driver backed by `storage`.
    pub(super) fn with_storage(settings: SessionSettings, storage: S) -> Self {
        Self::init(settings, storage, false)
    }

    /// Create an already-established driver backed by `storage`.
    pub(super) fn logged_on_with_storage(settings: SessionSettings, storage: S) -> Self {
        Self::init(settings, storage, true)
    }

    fn init(settings: SessionSettings, storage: S, logged_on: bool) -> Self {
        let mut engine = SessionEngine::new(
            test_helpers::default_session_id(),
            settings,
            TimerBackend::Tokio,
        );
        if logged_on {
            engine.set_logged_on();
        }
        let sender = engine.test_sender();
        Self {
            engine,
            storage,
            handler: TestHandler::default(),
            sender,
            opened: logged_on,
            next_write_error: None,
            last_raw_wire: Vec::new(),
        }
    }

    /// Inject a transport write error on the next outbound frame flush.
    pub(super) fn fail_next_write(&mut self, error: io::Error) {
        self.next_write_error = Some(error);
    }

    /// Start an initiator session by staging and flushing its opening `Logon<A>`.
    pub(super) fn open_initiator(&mut self, start: SessionStart) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        if self
            .engine
            .send_logon_request(&mut self.storage, start)
            .is_ok()
        {
            self.finish_step(&mut out);
        }
        out
    }

    /// Process the acceptor's opening `Logon<A>` and flush its acknowledgement
    /// without calling `mark_opening_complete` yet.
    pub(super) fn open_acceptor_pending(&mut self, msg: Box<Message>) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        if let Ok(result) =
            self.engine
                .on_first_message(Ok(msg), &mut self.storage, &mut self.handler)
            && self.dispatch_input_result(result).is_ok()
        {
            let _ = self.drain_outbound(&mut out, 0);
        }
        out
    }

    /// Complete the acceptor opening (`mark_opening_complete`) and settle any
    /// remaining work.
    pub(super) fn complete_opening(&mut self) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        if self.engine.loop_exit().is_none() {
            self.engine.mark_opening_complete();
            self.opened = true;
        }
        self.settle(&mut out);
        out
    }

    /// Feed one decoded inbound message through the complete input cycle.
    pub(super) fn step_input(&mut self, msg: Box<Message>) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        let res = if self.opened {
            self.engine
                .on_input(msg, &mut self.storage, &mut self.handler)
        } else {
            self.engine
                .on_first_message(Ok(msg), &mut self.storage, &mut self.handler)
        };
        if let Ok(result) = res
            && self.dispatch_input_result(result).is_ok()
        {
            self.finish_step(&mut out);
        }
        out
    }

    /// Feed one deserialization error through the complete input cycle.
    pub(super) fn step_deserialize_error(&mut self, error: DeserializeError) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        let res = if self.opened {
            self.engine
                .on_deserialize_error(error, &mut self.storage, &mut self.handler)
        } else {
            self.engine
                .on_first_message(Err(error), &mut self.storage, &mut self.handler)
                .map(|_| ())
        };
        if res.is_ok() {
            self.finish_step(&mut out);
        }
        out
    }

    /// Send one application or user-supplied message through the full outbound
    /// cycle (`sender.send -> drain_outbound`).
    ///
    /// Does nothing if outbound application sends are currently disallowed.
    pub(super) fn step_send(&mut self, msg: Box<Message>) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        if self.engine.loop_exit().is_some() || self.engine.outbound_policy() != OutboundPolicy::All
        {
            return out;
        }
        if self.sender.send(msg).is_ok() {
            let _ = self.drain_outbound(&mut out, 1);
        }
        out
    }

    /// Stage an outbound application message into the engine's unified queue
    /// without draining it yet.
    pub(super) fn stage_app(&mut self, msg: Box<Message>) {
        self.sender.send(msg).expect("outbound queue open");
    }

    /// Clone of the engine's outbound [`Sender`] for callback hooks.
    pub(super) fn sender(&self) -> Sender<Message> {
        self.sender.clone()
    }

    /// Run post-loop finalization: seal the outbound queue, archive any
    /// remaining staged messages into storage when history is enabled and
    /// archiving is allowed, then drop the rest.
    pub(super) fn step_finalize(&mut self) {
        self.last_raw_wire.clear();
        self.engine
            .finish_outbound(&mut self.storage, &mut self.handler);
    }

    /// Deliver a session control command (`Logout`, `Disconnect`, `ResetRunningSession`).
    pub(super) fn step_control(&mut self, msg: ControlMsg) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        match msg {
            ControlMsg::Logout {
                session_status,
                text,
                disconnect,
            } => self
                .engine
                .on_control_logout(session_status, text, disconnect),
            ControlMsg::Disconnect => self.engine.on_control_disconnect(),
            ControlMsg::ResetRunningSession => {
                self.engine.request_running_session_reset();
            }
        }
        self.settle(&mut out);
        out
    }

    /// Deliver a timeout expiration event and flush any resulting output.
    pub(super) fn step_timeout(&mut self, event: TimeoutEvent) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        match event {
            TimeoutEvent::Input => self.engine.on_input_timeout(),
            TimeoutEvent::Output => self.engine.on_output_timeout(),
            TimeoutEvent::Logon => self.engine.on_logon_timeout(),
            TimeoutEvent::Logout => self.engine.on_logout_timeout(),
            TimeoutEvent::PeerClose => self.engine.on_peer_close_timeout(),
            TimeoutEvent::Reset => self.engine.on_reset_timeout(),
            TimeoutEvent::InboundRecovery => self.engine.check_inbound_recovery_timeout(),
        }
        self.settle(&mut out);
        out
    }

    /// Deliver a transport-level termination (e.g. read/write I/O error or peer EOF).
    pub(super) fn step_transport_error(&mut self, termination: Termination) {
        self.last_raw_wire.clear();
        self.engine.end_transport(termination);
    }

    /// Raw serialized wire frames produced by the most recent step.
    pub(super) fn last_raw_wire(&self) -> &[Vec<u8>] {
        &self.last_raw_wire
    }

    pub(super) fn storage(&self) -> &S {
        &self.storage
    }

    pub(super) fn storage_mut(&mut self) -> &mut S {
        &mut self.storage
    }

    pub(super) fn into_storage(self) -> S {
        self.storage
    }

    pub(super) fn handler(&self) -> &TestHandler {
        &self.handler
    }

    pub(super) fn handler_mut(&mut self) -> &mut TestHandler {
        &mut self.handler
    }

    pub(super) fn session_end(&self) -> Option<&SessionEnd> {
        self.engine.session_end()
    }

    pub(super) fn next_sender(&self) -> SeqNum {
        self.storage.next_sender_msg_seq_num().get()
    }

    pub(super) fn next_target(&self) -> SeqNum {
        self.storage.next_target_msg_seq_num().get()
    }

    #[track_caller]
    pub(super) fn set_next_sender(&mut self, seq_num: SeqNum) {
        self.storage
            .set_next_sender_msg_seq_num(nz_seq(seq_num))
            .unwrap();
    }

    #[track_caller]
    pub(super) fn set_next_target(&mut self, seq_num: SeqNum) {
        self.storage
            .set_next_target_msg_seq_num(nz_seq(seq_num))
            .unwrap();
    }

    /// Deliver `ControlMsg::Logout` with no custom `SessionStatus` or `Text`.
    pub(super) fn step_logout(&mut self, disconnect: bool) -> Vec<Message> {
        self.step_control(ControlMsg::Logout {
            session_status: None,
            text: None,
            disconnect,
        })
    }

    /// Send an application `NewOrderSingle` with an empty header.
    pub(super) fn send_app_order(&mut self) -> Vec<Message> {
        self.step_send(test_helpers::new_order_single_with_empty_header())
    }

    /// Stage an application `NewOrderSingle` with an empty header.
    pub(super) fn stage_app_order(&mut self) {
        self.stage_app(test_helpers::new_order_single_with_empty_header());
    }

    /// Assert that the session ended with `expected` [`EndContext`] and return
    /// the recorded [`SessionEnd`].
    #[track_caller]
    pub(super) fn assert_end_context(&self, expected: EndContext) -> &SessionEnd {
        let end = self
            .session_end()
            .unwrap_or_else(|| panic!("expected session end {expected:?}, but session is open"));
        assert_eq!(end.context, expected);
        end
    }

    /// Assert that the session is closing with `reason` and return [`SessionEnd`].
    #[track_caller]
    pub(super) fn assert_closing(&self, reason: SessionEndReason) -> &SessionEnd {
        self.assert_end_context(EndContext::Closing(reason))
    }

    /// Assert that the session is closing with `reason` and the expected
    /// `reset_unconfirmed` flag, returning [`SessionEnd`].
    #[track_caller]
    pub(super) fn assert_closing_reset(
        &self,
        reason: SessionEndReason,
        reset_unconfirmed: bool,
    ) -> &SessionEnd {
        let end = self.assert_closing(reason);
        assert_eq!(end.reset_unconfirmed, reset_unconfirmed);
        end
    }

    /// Assert that `on_input_error` recorded a single validation error with
    /// `seq_num` and `expected`.
    #[track_caller]
    pub(super) fn assert_validation_error(&self, seq_num: SeqNum, expected: ValidationError) {
        assert_matches!(
            self.handler.input_errors(),
            [RecordedInputError::Validation {
                seq_num: actual_seq,
                error,
                ..
            }] if *actual_seq == seq_num && *error == expected
        );
    }

    /// Assert that `on_input_error` recorded a single deserialize error with
    /// the expected recovered-header presence.
    #[track_caller]
    pub(super) fn assert_deserialize_error(&self, has_header: bool) {
        assert_matches!(
            self.handler.input_errors(),
            [RecordedInputError::Deserialize {
                has_header: actual,
                ..
            }] if *actual == has_header
        );
    }

    pub(super) fn now(&self) -> Instant {
        self.engine.timer_backend().now()
    }

    pub(super) fn heartbeat_interval(&self) -> Option<Duration> {
        self.engine.heartbeat_interval()
    }

    pub(super) fn peer_close_wait(&self) -> Option<Option<Instant>> {
        self.engine.peer_close_wait()
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.engine.next_deadline()
    }

    pub(super) fn check_slow_consumer(&mut self) -> bool {
        self.engine.check_slow_consumer()
    }

    /// Poll all elapsed session timeouts at `now` and flush resulting output.
    pub(super) fn poll_timeouts(&mut self) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        self.engine.poll_timeouts();
        self.settle(&mut out);
        out
    }

    // --- Internal orchestration mirroring `io.rs` ---

    fn finish_step(&mut self, out: &mut Vec<Message>) {
        if !self.opened {
            if self.drain_outbound(out, 0).is_err() || self.engine.loop_exit().is_some() {
                return;
            }
            self.engine.mark_opening_complete();
            self.opened = true;
        }
        self.settle(out);
    }

    fn dispatch_input_result(&mut self, result: InputResult<Message>) -> Result<(), FatalError> {
        let InputResult::Deliver {
            msg,
            seq_num,
            msg_type,
            admin,
            span,
        } = result
        else {
            return Ok(());
        };

        let _entered = span.enter();
        match admin {
            Some(admin) => {
                let action = poll_ready(self.handler.on_admin_msg_in(&msg));
                self.engine.process_admin_input(
                    msg,
                    seq_num,
                    msg_type,
                    admin,
                    action,
                    &mut self.storage,
                )
            }
            None => {
                let action = poll_ready(self.handler.on_app_msg_in(msg));
                self.engine
                    .process_app_input(seq_num, msg_type, action, &mut self.storage)
            }
        }
    }

    fn settle(&mut self, out: &mut Vec<Message>) {
        loop {
            match self.engine.loop_exit() {
                Some(LoopExit::Abort) => break,
                Some(LoopExit::Flush) => {
                    let app_budget = self.engine.outbound_app_len();
                    let _ = self.drain_outbound(out, app_budget);
                    break;
                }
                None => {}
            }

            let app_budget = if self.engine.has_admin_output() {
                self.engine.outbound_app_len()
            } else {
                0
            };
            let Ok(had_output) = self.drain_outbound(out, app_budget) else {
                break;
            };
            if self.engine.loop_exit().is_some() {
                continue;
            }

            self.engine.activate_pending_resend();
            if self.engine.has_resend_work() {
                let mut progressed = false;
                while self.engine.has_resend_work() {
                    match self.process_one_resend() {
                        Ok(true) => {
                            progressed = true;
                            if self.flush_output(out).is_err() {
                                return;
                            }
                        }
                        Ok(false) => break,
                        Err(()) => return,
                    }
                }
                if progressed || self.engine.has_resend_work() || self.engine.has_ready_admin() {
                    continue;
                }
            }

            if !self.engine.has_ready_admin() && !self.engine.has_resend_work() {
                match self
                    .engine
                    .next_queued_message(&mut self.storage, &mut self.handler)
                {
                    Ok(Some(result)) => {
                        if self.dispatch_input_result(result).is_err() {
                            break;
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }

            match self.engine.maybe_complete_pending_reset(&mut self.storage) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => break,
            }

            if self.engine.loop_exit().is_some() || (self.engine.has_ready_admin() && !had_output) {
                continue;
            }
            break;
        }
    }

    fn flush_output(&mut self, out: &mut Vec<Message>) -> Result<bool, ()> {
        let mut wrote = false;
        while let Some(pending) = self.engine.take_pending().map_err(|_| ())? {
            let bytes: Vec<u8> = match pending {
                PendingOutput::Stored(seq_num) => {
                    match poll_ready(self.storage.fetch(seq_num, seq_num)) {
                        Ok(bytes) => bytes.to_vec(),
                        Err(err) => {
                            let _ = self.engine.fail_storage("fetch for send", &err);
                            return Err(());
                        }
                    }
                }
                PendingOutput::Transient(range) => self.engine.transient_bytes(range).to_vec(),
            };
            if let Some(error) = self.next_write_error.take() {
                self.engine.end_transport(Termination::IoError {
                    operation: IoOperation::Write,
                    error,
                });
                return Err(());
            }
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                let (next, raw) = raw_message(rest).expect("engine emitted valid FIX frame");
                let frame_len = rest.len() - next.len();
                let decoded =
                    Message::from_raw_message(raw).expect("engine emitted decodable FIX message");
                self.last_raw_wire.push(rest[..frame_len].to_vec());
                out.push(*decoded);
                rest = next;
            }
            wrote = true;
        }
        self.engine.reset_transient_buffer();
        if wrote {
            self.engine.on_output_written();
        }
        Ok(wrote)
    }

    fn drain_outbound(
        &mut self,
        out: &mut Vec<Message>,
        mut app_budget: usize,
    ) -> Result<bool, ()> {
        let mut wrote = self.flush_output(out)?;
        loop {
            match self.engine.prepare_next_outbound(
                &mut self.storage,
                &mut self.handler,
                &mut app_budget,
            ) {
                Ok(OutboundStep::Empty | OutboundStep::Stopped) => break,
                Err(_) => return Err(()),
                Ok(OutboundStep::SerializeFailed) => {}
                Ok(OutboundStep::Prepared) => {
                    wrote |= self.flush_output(out)?;
                    self.engine.mark_admin_written();
                }
            }
        }
        Ok(wrote)
    }

    fn process_one_resend(&mut self) -> Result<bool, ()> {
        match self.engine.next_resend_step().map_err(|_| ())? {
            ResendStep::Done => Ok(false),
            ResendStep::Advanced => Ok(true),
            ResendStep::Fetch { seq, end } => {
                let bytes = match poll_ready(self.storage.fetch(seq, end)) {
                    Ok(bytes) => bytes.to_vec(),
                    Err(err) => {
                        let _ = self.engine.fail_storage("fetch for replay", &err);
                        return Err(());
                    }
                };
                self.engine
                    .process_resend_bytes(&bytes, &mut self.handler)
                    .map_err(|_| ())?;
                Ok(true)
            }
        }
    }
}
