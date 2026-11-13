use std::{
    collections::VecDeque,
    future::Future,
    io, mem,
    pin::pin,
    ptr,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use easyfix_core::{
    base_messages::MsgTypeBase,
    basic_types::{MsgTypeField, SeqNum},
    deserializer::raw_message,
    message::{DeserializeError, HeaderAccess, SessionMessage},
    serializer::SerializeError,
};
use easyfix_test_messages::Message;

use crate::{
    application::{
        InputAction, InputError, IoOperation, SessionEnd, SessionHandler, Termination,
        ValidationError,
    },
    engine::{
        AdminStep, AppSendMode, FatalError, InputResult, LoopExit, PendingOutput, ResendStep,
        SessionEngine,
    },
    initiator::SessionStart,
    io::{ControlMsg, sender::Sender, time::TimerBackend},
    messages_storage::{InMemoryStorage, MessagesStorage},
    session_id::SessionId,
    settings::SessionSettings,
    test_helpers::{self, SerializeErrorSnapshot},
};

/// Helper: check msg_type via the SessionMessage trait (returns MsgTypeField
/// which implements PartialEq<MsgTypeBase>). The concrete Message type has an
/// inherent msg_type() returning MsgType - we need the trait version.
#[track_caller]
pub(super) fn assert_msg_type(msg: &Message, expected: MsgTypeBase) {
    assert_eq!(SessionMessage::msg_type(msg), expected);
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

/// Configurable recording [`SessionHandler`] owned by [`EngineDriver`].
pub(super) struct TestHandler {
    admin_actions: VecDeque<InputAction>,
    app_actions: VecDeque<InputAction>,
    should_gap_fill_fn: Box<dyn FnMut(&Message) -> bool>,
    on_admin_msg_out_fn: Box<dyn FnMut(&mut Message)>,
    on_app_msg_out_fn: Box<dyn FnMut(&mut Message)>,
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
    staged_app: VecDeque<Box<Message>>,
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
        Self {
            engine,
            storage,
            handler: TestHandler::default(),
            staged_app: VecDeque::new(),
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
            let _ = self.drain_and_flush_admin_output(&mut out);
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
    /// cycle (`prepare_user_send -> wire flush`).
    ///
    /// Does nothing if outbound application sends are currently disallowed.
    pub(super) fn step_send(&mut self, msg: Box<Message>) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        if self.engine.loop_exit().is_some() || self.engine.app_send_mode() != AppSendMode::Drain {
            return out;
        }
        let _ = self.prepare_and_flush_user_send(msg, &mut out);
        out
    }

    /// Stage an outbound application message to be drained ahead of a fresh
    /// established disconnecting Logout or archived on [`Self::step_finalize`].
    pub(super) fn stage_app(&mut self, msg: Box<Message>) {
        self.staged_app.push_back(msg);
    }

    /// Run post-loop finalization: archive any remaining staged messages into
    /// storage when history is enabled and archiving is allowed, then drop the rest.
    pub(super) fn step_finalize(&mut self) {
        self.last_raw_wire.clear();
        if self.engine.can_archive_on_end() {
            while let Some(msg) = self.staged_app.pop_front() {
                if !matches!(
                    self.engine
                        .archive_user_send(msg, &mut self.storage, &mut self.handler),
                    Ok(true)
                ) {
                    break;
                }
            }
        }
        self.staged_app.clear();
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

    pub(super) fn now(&self) -> Instant {
        self.engine.timer_backend().now()
    }

    pub(super) fn heartbeat_interval(&self) -> Option<Duration> {
        self.engine.heartbeat_interval()
    }

    pub(super) fn is_awaiting_peer_close(&self) -> bool {
        self.engine.peer_close_wait().is_some()
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        self.engine.next_deadline()
    }

    /// Poll all elapsed session timeouts at `now` and flush resulting output.
    pub(super) fn poll_timeouts(&mut self) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        self.engine.poll_timeouts();
        self.settle(&mut out);
        out
    }

    /// Current deadline armed for a given timeout kind, if any.
    pub(super) fn deadline(&self, kind: TimeoutEvent) -> Option<Instant> {
        match kind {
            TimeoutEvent::Logon => self.engine.timers.logon_deadline(),
            TimeoutEvent::Logout => self.engine.timers.logout_deadline(),
            TimeoutEvent::PeerClose => self.engine.timers.peer_close_deadline(),
            TimeoutEvent::InboundRecovery => self
                .engine
                .loop_exit()
                .is_none()
                .then(|| self.engine.timers.inbound_recovery_deadline())
                .flatten(),
            TimeoutEvent::Input => self.engine.timers.active_input_deadline(),
            TimeoutEvent::Output => self.engine.timers.output_deadline(),
            TimeoutEvent::Reset => self.engine.timers.reset_deadline(),
        }
    }

    // --- Internal orchestration mirroring `io.rs` ---

    fn finish_step(&mut self, out: &mut Vec<Message>) {
        if !self.opened {
            if self.drain_and_flush_admin_output(out).is_err() || self.engine.loop_exit().is_some()
            {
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
                Some(LoopExit::Flush { drain_app }) => {
                    if drain_app {
                        let count = self.staged_app.len();
                        for _ in 0..count {
                            let Some(msg) = self.staged_app.pop_front() else {
                                break;
                            };
                            match self.prepare_and_flush_user_send(msg, out) {
                                Ok(true) => {}
                                Ok(false) => break,
                                Err(()) => return,
                            }
                        }
                    }
                    let _ = self.drain_and_flush_admin_output(out);
                    break;
                }
                None => {}
            }

            let Ok(had_output) = self.drain_and_flush_admin_output(out) else {
                break;
            };
            if self.engine.loop_exit().is_some() {
                continue;
            }
            if self.opened {
                self.engine.mark_opening_complete();
            }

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
                if progressed || self.engine.has_resend_work() || self.engine.has_admin_output() {
                    continue;
                }
            }

            if !self.engine.has_admin_output() && !self.engine.has_resend_work() {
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

            self.engine.activate_pending_resend();
            match self.engine.maybe_complete_pending_reset(&mut self.storage) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(_) => break,
            }

            if self.engine.loop_exit().is_some() || (self.engine.has_admin_output() && !had_output)
            {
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

    fn drain_and_flush_admin_output(&mut self, out: &mut Vec<Message>) -> Result<bool, ()> {
        let mut wrote = self.flush_output(out)?;
        loop {
            match self
                .engine
                .prepare_next_admin(&mut self.storage, &mut self.handler)
            {
                Ok(AdminStep::Empty | AdminStep::Stopped) => break,
                Err(_) => return Err(()),
                Ok(AdminStep::SerializeFailed) => {}
                Ok(AdminStep::Prepared) => {
                    wrote |= self.flush_output(out)?;
                    self.engine.mark_admin_written();
                }
            }
        }
        Ok(wrote)
    }

    fn prepare_and_flush_user_send(
        &mut self,
        msg: Box<Message>,
        out: &mut Vec<Message>,
    ) -> Result<bool, ()> {
        if !self
            .engine
            .prepare_user_send(msg, &mut self.storage, &mut self.handler)
            .map_err(|_| ())?
        {
            return Ok(false);
        }
        self.flush_output(out)?;
        Ok(true)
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
