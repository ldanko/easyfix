use std::{
    collections::VecDeque,
    future::Future,
    mem,
    ops::RangeInclusive,
    pin::pin,
    ptr,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use easyfix_core::{
    base_messages::MsgTypeBase,
    basic_types::{MsgTypeField, NonZeroSeqNum, SeqNum},
    deserializer::raw_message,
    message::{DeserializeError, HeaderAccess, MsgCat, SessionMessage},
    serializer::SerializeError,
};
use easyfix_test_messages::Message;

use crate::{
    application::{
        InputAction, InputError, SessionEnd, SessionHandler, Termination, ValidationError,
    },
    engine::{FatalError, InputResult, PendingOutput, SendFailure, SessionEngine},
    initiator::SessionStart,
    io::{ControlMsg, sender::Sender, time::TimerBackend},
    messages_storage::{InMemoryStorage, MessagesStorage},
    session_id::SessionId,
    settings::SessionSettings,
    test_helpers::{self, SerializeErrorSnapshot},
};

// Retained while `reset_*.rs` tests still drive `SessionEngine` directly.
impl SessionEngine<Message> {
    /// Drive validation and its refusal reaction without an application callback.
    pub(super) fn process_input_without_callback(
        &mut self,
        msg: Box<Message>,
        storage: &mut impl MessagesStorage,
    ) -> Result<InputResult<Message>, FatalError> {
        match self.on_input(msg, storage)? {
            InputResult::ValidationError { msg, failure } => {
                self.process_validation_failure(msg, failure, storage)?;
                Ok(InputResult::Handled)
            }
            other => Ok(other),
        }
    }
}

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
    active_resend: Option<RangeInclusive<SeqNum>>,
    staged_app: VecDeque<Box<Message>>,
    opened: bool,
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

type CommitFn<S> =
    fn(&mut SessionEngine<Message>, Box<Message>, &mut S) -> Result<(), SendFailure<Message>>;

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
            active_resend: None,
            staged_app: VecDeque::new(),
            opened: logged_on,
            last_raw_wire: Vec::new(),
        }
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

    /// Feed one decoded inbound message through the complete input cycle.
    pub(super) fn step_input(&mut self, msg: Box<Message>) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        if let Ok(result) = self.engine.on_input(msg, &mut self.storage)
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
        if let Ok(result) = self.engine.on_deserialize_error(error, &mut self.storage)
            && self.dispatch_input_result(result).is_ok()
        {
            self.finish_step(&mut out);
        }
        out
    }

    /// Send one application or user-supplied message through the full outbound
    /// cycle (`fill_header -> on_*_msg_out -> commit_send -> wire flush`).
    ///
    /// Does nothing if outbound application sends are currently disallowed.
    pub(super) fn step_send(&mut self, msg: Box<Message>) -> Vec<Message> {
        self.last_raw_wire.clear();
        let mut out = Vec::new();
        if self.engine.should_leave_loop()
            || self.engine.has_fatal_error()
            || !self.engine.accepts_app_sends()
            || self.active_resend.is_some()
            || self.engine.has_pending_resends()
        {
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
        if self.engine.session_settings().persist_messages && self.engine.allows_final_archive() {
            while let Some(msg) = self.staged_app.pop_front() {
                if !self.prepare_user_send(msg, SessionEngine::store_for_resend) {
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
                self.engine
                    .request_running_session_reset(self.active_resend.is_none(), &self.storage);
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

    /// Current deadline armed for a given timeout kind, if any.
    pub(super) fn deadline(&self, kind: TimeoutEvent) -> Option<Instant> {
        match kind {
            TimeoutEvent::Logon => self.engine.logon_deadline(),
            TimeoutEvent::Logout => self.engine.logout_deadline(),
            TimeoutEvent::PeerClose => self.engine.awaiting_peer_close(),
            TimeoutEvent::InboundRecovery => self.engine.inbound_recovery_deadline(),
            TimeoutEvent::Input | TimeoutEvent::Output => None,
        }
    }

    // --- Internal orchestration mirroring `io.rs` ---

    fn finish_step(&mut self, out: &mut Vec<Message>) {
        if !self.opened {
            if !self.engine.has_fatal_error() {
                self.drain_and_flush_admin_output(out);
            }
            if self.engine.should_disconnect() {
                return;
            }
            self.engine.mark_opening_complete();
            self.opened = true;
        }
        self.settle(out);
    }

    fn dispatch_input_result(&mut self, result: InputResult<Message>) -> Result<(), FatalError> {
        if self.engine.has_fatal_error() {
            return Err(FatalError);
        }
        match result {
            InputResult::ValidationError { msg, failure } => {
                self.handler.on_input_error(InputError::Validation {
                    msg: &msg,
                    error: &failure.error,
                });
                self.engine
                    .process_validation_failure(msg, failure, &mut self.storage)?;
            }
            InputResult::Handled => {}
            InputResult::AppMsg(msg) => {
                let ref_seq_num = msg.msg_seq_num();
                let ref_msg_type = SessionMessage::msg_type(&*msg);
                let action = poll_ready(self.handler.on_app_msg_in(msg));
                self.engine.process_app_input(
                    ref_seq_num,
                    ref_msg_type,
                    action,
                    &mut self.storage,
                )?;
            }
            InputResult::AdminMsg(msg) => {
                let action = poll_ready(self.handler.on_admin_msg_in(&msg));
                self.engine
                    .process_admin_input(msg, action, &mut self.storage)?;
            }
            InputResult::Error(error) => {
                self.handler.on_input_error(InputError::Deserialize(&error));
            }
        }
        self.engine
            .end_session_if_reset_ack_number_consumed(&self.storage);
        self.engine
            .end_session_if_target_numbering_exhausted(&self.storage);
        self.engine.request_next_queued_gap(&self.storage);
        Ok(())
    }

    fn settle(&mut self, out: &mut Vec<Message>) {
        loop {
            if self.engine.has_fatal_error() {
                break;
            }
            if self.engine.should_leave_loop() {
                if self.engine.drains_app_sends_before_disconnect()
                    && self.active_resend.is_none()
                    && !self.engine.has_pending_resends()
                {
                    let count = self.staged_app.len();
                    for _ in 0..count {
                        let Some(msg) = self.staged_app.pop_front() else {
                            break;
                        };
                        if !self.prepare_and_flush_user_send(msg, out) {
                            break;
                        }
                    }
                }
                if !self.engine.has_fatal_error() {
                    self.drain_and_flush_admin_output(out);
                }
                break;
            }

            let had_output = if self.active_resend.is_some() || self.engine.has_pending_resends() {
                self.flush_output(out)
            } else {
                self.drain_and_flush_admin_output(out)
            };
            if self.engine.has_fatal_error() {
                break;
            }
            if self.engine.should_leave_loop() {
                continue;
            }

            if self.active_resend.is_none() {
                self.active_resend = self.engine.take_pending_resend();
            }

            if self.active_resend.is_some() {
                let mut progressed = false;
                while self.active_resend.is_some() {
                    match self.process_one_resend() {
                        Ok(true) => {
                            progressed = true;
                            self.flush_output(out);
                            if self.engine.has_fatal_error() {
                                return;
                            }
                        }
                        Ok(false) => break,
                        Err(()) => return,
                    }
                }
                if self.active_resend.is_none() && self.engine.has_accumulated_resend_gap() {
                    if self.engine.flush_resend_gap().is_err() {
                        return;
                    }
                    self.flush_output(out);
                    if self.engine.has_fatal_error() {
                        return;
                    }
                    progressed = true;
                }
                if progressed || self.engine.has_pending_resends() || self.engine.has_admin_output()
                {
                    continue;
                }
            }

            if !self.engine.has_admin_output()
                && self.active_resend.is_none()
                && !self.engine.has_pending_resends()
            {
                match self.engine.next_queued_message(&mut self.storage) {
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

            if self.engine.should_leave_loop() || (self.engine.has_admin_output() && !had_output) {
                continue;
            }
            break;
        }
    }

    fn flush_output(&mut self, out: &mut Vec<Message>) -> bool {
        if self.engine.has_fatal_error() {
            return false;
        }
        let mut wrote = false;
        while let Some(pending) = self.engine.take_pending() {
            let bytes: Vec<u8> = match pending {
                PendingOutput::Stored(seq_num) => {
                    match poll_ready(self.storage.fetch(seq_num, seq_num)) {
                        Ok(bytes) => bytes.to_vec(),
                        Err(err) => {
                            let _ = self.engine.fail_storage("fetch for send", &err);
                            return wrote;
                        }
                    }
                }
                PendingOutput::Transient { len } => self.engine.scratch()[..len].to_vec(),
            };
            let (_, raw) = raw_message(&bytes).expect("engine emitted valid FIX frame");
            let decoded =
                Message::from_raw_message(raw).expect("engine emitted decodable FIX message");
            self.last_raw_wire.push(bytes);
            out.push(*decoded);
            wrote = true;
        }
        wrote
    }

    fn drain_and_flush_admin_output(&mut self, out: &mut Vec<Message>) -> bool {
        let mut wrote = self.flush_output(out);
        while let Some(mut admin_msg) = self.engine.take_admin_output() {
            match self.engine.fill_header(&mut admin_msg, &mut self.storage) {
                Ok(true) => {}
                Ok(false) | Err(_) => break,
            }
            let msg_type = SessionMessage::msg_type(&*admin_msg);
            let is_logout = msg_type == MsgTypeBase::Logout;
            let is_logon = msg_type == MsgTypeBase::Logon;
            let is_reset_probe = self.engine.is_reset_probe(&admin_msg);

            self.handler.on_admin_msg_out(&mut admin_msg);
            if !self.engine.session_settings().manages_admin_output
                && let Err(failure) = self.engine.commit_send(admin_msg, &mut self.storage)
            {
                match failure {
                    SendFailure::Serialize(failure) => {
                        self.handler.on_output_error(failure.msg, &failure.error);
                        if is_logon {
                            self.engine.end_logon_serialize_error(failure.error);
                            return wrote;
                        }
                        if is_logout {
                            self.engine.end_logout_serialize_error(failure.error);
                            return wrote;
                        }
                        if is_reset_probe {
                            self.engine.end_reset_probe_serialize_error(failure.error);
                            return wrote;
                        }
                    }
                    SendFailure::Fatal(_) => return wrote,
                }
            }
            wrote |= self.flush_output(out);
            if self.engine.has_fatal_error() {
                return wrote;
            }
            if is_logout {
                self.engine.mark_logout_written();
            }
        }
        wrote
    }

    fn prepare_and_flush_user_send(&mut self, msg: Box<Message>, out: &mut Vec<Message>) -> bool {
        if !self.prepare_user_send(msg, SessionEngine::commit_send) {
            return false;
        }
        self.flush_output(out);
        !self.engine.has_fatal_error()
    }

    fn prepare_user_send(&mut self, mut msg: Box<Message>, commit_fn: CommitFn<S>) -> bool {
        match self.engine.fill_header(&mut msg, &mut self.storage) {
            Ok(true) => {}
            Ok(false) | Err(_) => return false,
        }
        match msg.msg_cat() {
            MsgCat::Admin => self.handler.on_admin_msg_out(&mut msg),
            MsgCat::App => self.handler.on_app_msg_out(&mut msg),
        }
        if let Err(failure) = commit_fn(&mut self.engine, msg, &mut self.storage) {
            match failure {
                SendFailure::Serialize(failure) => {
                    self.handler.on_output_error(failure.msg, &failure.error);
                }
                SendFailure::Fatal(_) => return false,
            }
        }
        true
    }

    fn process_one_resend(&mut self) -> Result<bool, ()> {
        if self.engine.has_fatal_error() {
            return Err(());
        }
        let Some(range) = &self.active_resend else {
            return Ok(false);
        };
        let seq_num = *range.start();
        let range_end = *range.end();
        if seq_num > range_end {
            self.active_resend = None;
            return Ok(false);
        }

        let mut advance = true;
        if !self.engine.session_settings().persist_messages {
            self.engine.accumulate_resend_gap(seq_num);
        } else {
            let (Some(seq), Some(end)) =
                (NonZeroSeqNum::new(seq_num), NonZeroSeqNum::new(range_end))
            else {
                let _ = self
                    .engine
                    .fail_storage("replay range", &"zero sequence number");
                return Err(());
            };
            let bytes = match poll_ready(self.storage.fetch(seq, end)) {
                Ok(bytes) => bytes.to_vec(),
                Err(err) => {
                    let _ = self.engine.fail_storage("fetch for replay", &err);
                    return Err(());
                }
            };
            match Message::from_bytes(&bytes) {
                Ok(msg) => {
                    let should_gap_fill =
                        self.engine.resend_as_gap_fill(&msg) || self.handler.should_gap_fill(&msg);
                    if should_gap_fill {
                        self.engine.accumulate_resend_gap(seq_num);
                    } else if self.engine.has_accumulated_resend_gap() {
                        if self.engine.flush_resend_gap().is_err() {
                            return Err(());
                        }
                        advance = false;
                    } else if self.engine.process_resend_message(seq_num, &bytes).is_err() {
                        return Err(());
                    }
                }
                Err(err) => {
                    let _ = self.engine.fail_storage("decode replay", &err);
                    return Err(());
                }
            }
        }

        if advance {
            self.active_resend = (seq_num < range_end).then(|| (seq_num + 1)..=range_end);
        }
        Ok(true)
    }
}
