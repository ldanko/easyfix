//! Synchronous session engine: shared state and coordination.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet, VecDeque},
    fmt::Display,
    mem,
    num::NonZeroU64,
    ops::RangeInclusive,
    time::Instant,
};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::{FixStr, FixString, MsgTypeField, NonZeroSeqNum, SeqNum, SessionStatusField},
    fix_str,
    message::{DeserializeError, SessionMessage},
    serializer::SerializeError,
};
use thiserror::Error;
use tracing::{error, info, warn};

use crate::{
    application::{EndContext, SessionEnd, SessionEndReason, Termination, TimeoutKind},
    io::time::TimerBackend,
    messages_storage::MessagesStorage,
    session_id::SessionId,
    settings::SessionSettings,
};

mod heartbeat;
mod input;
mod logon;
mod logout;
mod output;
mod recovery;
mod scratch_buffer;
mod validation;

#[cfg(test)]
mod tests;

pub(crate) use logon::supports_seq_num_reset;
pub(crate) use recovery::validate_gap_fill_fits;
use scratch_buffer::ScratchBuffer;
use validation::{ValidationFailure, ValidationResult, VerifyError};

/// Remaining work after processing an accepted message or a validation refusal.
#[derive(Debug)]
enum HandlerResult {
    /// Engine handled the message internally; nothing more to do.
    Handled,
    /// Sequence number was too high. Dispatcher enqueues the original
    /// message into the out-of-order queue and sends a ResendRequest
    /// for the gap.
    Enqueue,
    /// End the session by latching the reason via [`SessionEngine::begin_disconnect`].
    Disconnect(SessionEndReason),
}

/// Output entry produced by engine methods.
#[derive(Debug)]
pub(crate) enum PendingOutput {
    /// Message serialized into storage slot.
    Stored(NonZeroSeqNum),
    /// Bytes in scratch: a resend, gap fill, or first send without history.
    Transient { len: usize },
}

/// Result of processing an inbound message.
#[derive(Debug)]
pub(crate) enum InputResult<M> {
    /// Decoded message refused by session validation; reaction is deferred.
    ValidationError {
        msg: Box<M>,
        failure: ValidationFailure,
    },
    /// Engine handled internally, no callback needed.
    Handled,
    /// Application message - call on_app_msg_in.
    AppMsg(Box<M>),
    /// Admin message - call on_admin_msg_in.
    AdminMsg(Box<M>),
    /// Deserialization error - call on_input_error with InputError::Deserialize.
    Error(DeserializeError),
}

/// Serialization failure - returned by commit methods.
///
/// The sequence number and `SendingTime` that [`SessionEngine::fill_header`]
/// stamped on `msg` are cleared again (see [`SessionEngine::commit_send`]),
/// so the message can be fixed and staged again without a duplicate number
/// or a stale time. Whatever the producer set itself stays.
#[derive(Debug)]
pub(crate) struct SerializeFailure<M> {
    pub msg: Box<M>,
    pub error: SerializeError,
}

/// The session has latched an unrecoverable storage or replay failure.
#[derive(Debug, Error)]
#[error("fatal storage or replay failure")]
pub(crate) struct FatalError;

#[derive(Debug)]
pub(crate) enum SendFailure<M> {
    Serialize(SerializeFailure<M>),
    Fatal(FatalError),
}

impl<M> From<FatalError> for SendFailure<M> {
    fn from(error: FatalError) -> Self {
        Self::Fatal(error)
    }
}

/// What the last [`SessionEngine::fill_header`] stamped on its message, so a
/// commit that fails can undo exactly that and nothing else.
///
/// `fill_header` and the commit it prepares are always paired in the same
/// synchronous stretch, and `fill_header` overwrites this unconditionally, so
/// the record a commit reads is always the one for its own message.
#[derive(Default)]
struct HeaderFill {
    /// The sequence number allocated from the storage counter - `None` when
    /// the producer numbered the message itself and the counter was not
    /// touched.
    seq_num: Option<NonZeroSeqNum>,
    /// Whether `SendingTime(52)` was stamped (it was `MIN_UTC`).
    sending_time: bool,
}

/// Logon-protocol lifecycle state.
///
/// Termination is tracked separately via `SessionState::disconnect` - that
/// signal is orthogonal to the protocol state and can fire from any variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogonState {
    /// Pre-logon. Acceptor: waiting for inbound Logon. Initiator:
    /// briefly here before [`SessionEngine::send_logon_request`] runs.
    Idle,
    /// Initiator only: Logon sent, awaiting peer's response.
    LogonSent,
    /// Both directions logged on. Normal traffic flows.
    Established,
    /// Our reset Logon is outstanding; only its ACK or a refusal is accepted
    /// while the reset remains unconfirmed. Uses the separate Logon-response
    /// budget; application sends and normal keep-alive output stay held.
    ResetSent,
    /// Our Logout is queued or awaiting the peer's response. `sent_at` is
    /// absent until delivery, so queued output does not spend the ACK budget.
    /// Never entered while `local_reset_unconfirmed` is true.
    LogoutSent { sent_at: Option<Instant> },
    /// We've acknowledged the peer's Logout request and are waiting for it
    /// to close the connection (or for [`SessionEngine::awaiting_peer_close`]
    /// to expire). Terminal for the protocol: the IO loop stops feeding input
    /// here, so no handler runs in this state. `sent_at` drives the deadline.
    LogoutAcknowledged { sent_at: Instant },
}

/// Progress of a locally requested running-session reset while still in
/// [`LogonState::Established`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingLocalReset {
    /// Our `TestRequest(RESET-n)` barrier is outstanding; waiting for the
    /// peer's matching `Heartbeat`.
    AwaitingProbe(FixString),
    /// The matching `Heartbeat` arrived; waiting for any old-epoch output,
    /// outbound resend, or inbound recovery to drain before resetting storage
    /// and sending `Logon(141=Y, 34=1)`.
    ProbeSatisfied,
}

/// Classification of the admin message most recently dequeued by
/// [`SessionEngine::take_admin_output`], used to react to critical
/// serialization failures and `Logout` delivery without `io` branching on
/// message types.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AdminOutputKind {
    #[default]
    Other,
    Logon,
    Logout,
    ResetProbe,
}

/// Phase of a locally requested running reset, for the IO time budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResetPhase {
    Probe,
    Sent,
}

struct InboundRecovery {
    next_expected: SeqNum,
    progressed_at: Instant,
}

/// Internal session state.
struct SessionState<M> {
    /// Logon-protocol lifecycle position. See [`LogonState`] for the
    /// per-variant semantics.
    logon_state: LogonState,
    /// The opening output was delivered. An acceptor enters Established
    /// before flushing its acknowledgement, which can still fail as Logon.
    opening_complete: bool,
    /// A locally initiated reset has not yet been confirmed by the peer.
    /// Cleared only by validation of a fresh, correctly formed reset ACK.
    local_reset_unconfirmed: bool,
    pending_local_reset: Option<PendingLocalReset>,
    // Never reset with the FIX counters: a late Heartbeat must not match a
    // later probe, even when the clock has not advanced.
    reset_probe_count: u64,
    /// Kind of the admin message currently being prepared/flushed.
    in_flight_admin: AdminOutputKind,
    /// `Some` once the session has decided to end the connection, carrying
    /// why. Read by the IO loop via [`SessionEngine::should_disconnect`];
    /// the TCP socket isn't actually closed until the loop breaks and the
    /// writer is dropped. First writer wins - see
    /// [`SessionEngine::begin_disconnect`].
    disconnect: Option<SessionEnd>,
    // An earlier cause may already be recorded. This latch independently
    // forbids further storage work and output.
    fatal_error: bool,
    // A Logon failed to serialize and rolled back its sequence number; do not
    // send or archive app messages under the aborted sequence number.
    logon_serialize_failed: bool,
    // Set when an established session ends via a freshly staged application
    // Logout (`disconnect: true`), allowing already-staged app sends to go out
    // ahead of that farewell Logout.
    drain_app_before_logout: bool,
    /// TestReqIDs of outstanding grace period TestRequests.
    grace_period_test_req_ids: HashSet<FixString>,
    /// Value of tag 789 (NextExpectedMsgSeqNum) from the last Logon we sent.
    /// Used to determine if the peer has enough information to avoid a
    /// ResendRequest. `None` means no tag 789 was sent (the type makes the
    /// old `0` sentinel unrepresentable - a wire `SeqNum` is always >= 1).
    next_expected_msg_seq_num: Option<NonZeroSeqNum>,
    /// Effective heartbeat interval - the single source of truth for both the
    /// output-heartbeat and input-timeout (TestRequest) deadlines. `Some(n)` is
    /// `n` seconds; `None` means heartbeats are disabled (negotiated
    /// `HeartBtInt=0`, FIX Transport §5.1). Seeded from the settings value in
    /// [`SessionEngine::new`] and overwritten on the acceptor path with the
    /// initiator's adopted `HeartBtInt`.
    //
    // Wider than the settings field: the peer's value is any non-negative
    // `Int`, adopted as-is (no upper bound, see `check_heart_bt_int`), and
    // `u64` is what `Duration::from_secs` takes.
    heartbeat_interval: Option<NonZeroU64>,
    /// Range of sequence numbers we've requested the peer to resend
    /// (via ResendRequest). Used for suppression of redundant requests.
    resend_range: Option<RangeInclusive<SeqNum>>,
    inbound_recovery: Option<InboundRecovery>,
    /// Messages received out of sequence, held until the gap is filled.
    /// Keyed by MsgSeqNum for retrieval by sequence number.
    queue: BTreeMap<SeqNum, Box<M>>,
    /// Header stamps of the message most recently passed through
    /// [`SessionEngine::fill_header`], awaiting its commit.
    last_fill: HeaderFill,
    /// When this session began, driving [`SessionEngine::logon_deadline`].
    //
    // The whole handshake is measured from here, the write of our own
    // `Logon<A>` included, rather than from the moment that write completes:
    // one anchor covers both roles, and `LogonState` never returns to a
    // pre-handshake variant, so it cannot go stale.
    started_at: Instant,
}

impl<M> SessionState<M> {
    fn new(started_at: Instant) -> Self {
        SessionState {
            logon_state: LogonState::Idle,
            opening_complete: false,
            local_reset_unconfirmed: false,
            pending_local_reset: None,
            reset_probe_count: 0,
            in_flight_admin: AdminOutputKind::Other,
            disconnect: None,
            fatal_error: false,
            logon_serialize_failed: false,
            drain_app_before_logout: false,
            grace_period_test_req_ids: HashSet::new(),
            next_expected_msg_seq_num: None,
            heartbeat_interval: None,
            resend_range: None,
            inbound_recovery: None,
            queue: BTreeMap::new(),
            last_fill: HeaderFill::default(),
            started_at,
        }
    }
}

/// Synchronous FIX session protocol engine.
///
/// Pure protocol logic with `&mut self` methods - no async, no `Rc`, no
/// channels. The IO loop drives this engine and handles async operations
/// (TCP I/O, handler callbacks, timers).
pub(crate) struct SessionEngine<M> {
    /// Internal protocol state.
    state: SessionState<M>,
    /// Session identity (SenderCompID / TargetCompID pair).
    session_id: SessionId,
    /// Static configuration.
    session_settings: SessionSettings,
    timer_backend: TimerBackend,
    /// Serialized messages ready for TCP write.
    output: VecDeque<PendingOutput>,
    /// Admin messages awaiting on_admin_msg_out callback.
    admin_output: VecDeque<Box<M>>,
    /// Pending resend ranges from incoming ResendRequests and from implicit
    /// requests via Logon NextExpectedMsgSeqNum(789).
    pending_resends: VecDeque<RangeInclusive<SeqNum>>,
    /// Current accumulating gap-fill range (begin, end) for resend processing.
    gap_fill_range: Option<(SeqNum, SeqNum)>,
    /// Scratch buffer for transient message serialization. Encapsulates
    /// the shared-buffer aliasing invariant - see [`ScratchBuffer`].
    scratch: ScratchBuffer,
}

impl<M: SessionMessage> SessionEngine<M> {
    pub(crate) fn new(
        session_id: SessionId,
        session_settings: SessionSettings,
        timer_backend: TimerBackend,
    ) -> Self {
        let max_message_size = usize::from(session_settings.max_message_size.get());
        let mut state = SessionState::new(timer_backend.now());
        // Seed the effective heartbeat interval from settings; the acceptor
        // overwrites it with the initiator's adopted value during Logon.
        state.heartbeat_interval = session_settings.heartbeat_interval.map(NonZeroU64::from);
        SessionEngine {
            state,
            session_id,
            session_settings,
            timer_backend,
            output: VecDeque::new(),
            admin_output: VecDeque::new(),
            pending_resends: VecDeque::new(),
            gap_fill_range: None,
            scratch: ScratchBuffer::new(max_message_size),
        }
    }

    pub(crate) fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    pub(crate) fn session_settings(&self) -> &SessionSettings {
        &self.session_settings
    }

    pub(crate) fn timer_backend(&self) -> TimerBackend {
        self.timer_backend
    }

    pub(crate) fn is_logged_on(&self) -> bool {
        matches!(
            self.state.logon_state,
            LogonState::Established | LogonState::ResetSent | LogonState::LogoutSent { .. }
        )
    }

    /// Gate normal application sends. Application traffic is only legal while
    /// the session is established - never before `Logon` acknowledgement
    /// (FIX Session Layer §4.3.10), during a running reset, after our own
    /// `Logout<5>` (FIX Transport §5.7), or after a `Logon` serialization
    /// failure. With `manages_admin_output`, `Sender` remains open in
    /// `LogoutSent` so the application can re-submit its intercepted
    /// `Logout<5>`.
    pub(crate) fn accepts_app_sends(&self) -> bool {
        !self.state.logon_serialize_failed
            && self.state.pending_local_reset.is_none()
            && match self.state.logon_state {
                LogonState::Established => true,
                LogonState::LogoutSent { .. } => self.session_settings.manages_admin_output,
                _ => false,
            }
    }

    /// Whether the terminating iteration may drain already-staged application
    /// messages ahead of a freshly staged farewell `Logout<5>`.
    ///
    /// True only when an established session closes through an application
    /// disconnecting Logout whose `Logout<5>` has not yet been written, and no
    /// fatal or transport error has occurred.
    pub(crate) fn drains_app_sends_before_disconnect(&self) -> bool {
        self.state.drain_app_before_logout
            && matches!(self.state.logon_state, LogonState::Established)
            && self.state.pending_local_reset.is_none()
            && !self.state.logon_serialize_failed
            && !self.has_fatal_error()
    }

    /// Whether finalization may archive unsent application messages into
    /// storage for later replay.
    pub(crate) fn allows_final_archive(&self) -> bool {
        !self.has_fatal_error() && !self.state.logon_serialize_failed
    }

    /// Handle a serialization failure of the most recently dequeued admin
    /// message. Returns `true` if the failure ended the connection (for
    /// critical admin messages: `Logon<A>`, `Logout<5>`, or the pending
    /// running-reset probe `TestRequest<1>`).
    pub(crate) fn on_admin_serialize_error(&mut self, error: SerializeError) -> bool {
        match mem::take(&mut self.state.in_flight_admin) {
            AdminOutputKind::Logon => {
                self.state.logon_serialize_failed = true;
                self.admin_output.clear();
                self.end_transport(Termination::SerializeError(error));
                true
            }
            AdminOutputKind::Logout => {
                self.admin_output.clear();
                self.end_transport(Termination::SerializeError(error));
                true
            }
            AdminOutputKind::ResetProbe => {
                self.state.pending_local_reset = None;
                self.admin_output.clear();
                self.end_transport(Termination::SerializeError(error));
                true
            }
            AdminOutputKind::Other => false,
        }
    }

    /// Mark the most recently dequeued admin message as delivered to the
    /// transport (or handed to the application under `manages_admin_output`).
    pub(crate) fn mark_admin_written(&mut self) {
        if mem::take(&mut self.state.in_flight_admin) == AdminOutputKind::Logout {
            self.mark_logout_written();
        }
    }

    pub(crate) fn reset_phase(&self) -> Option<ResetPhase> {
        if self.state.logon_state == LogonState::ResetSent {
            Some(ResetPhase::Sent)
        } else if self.state.pending_local_reset.is_some() {
            Some(ResetPhase::Probe)
        } else {
            None
        }
    }

    /// Start a running-session reset barrier with a `TestRequest` probe while
    /// remaining in `Established` (FIX Session Layer §4.4.2). Ignores requests
    /// outside established state, while disconnecting, or while a local reset
    /// barrier is already pending.
    pub(crate) fn request_running_session_reset(&mut self) {
        if self.state.logon_state != LogonState::Established
            || !self.state.opening_complete
            || self.should_disconnect()
            || self.state.pending_local_reset.is_some()
        {
            warn!("running reset requested outside established state or already pending, ignoring");
            return;
        }
        let Some(count) = self.state.reset_probe_count.checked_add(1) else {
            error!("reset probe identifiers exhausted");
            self.begin_disconnect(SessionEndReason::InvalidLogonState);
            return;
        };
        self.state.reset_probe_count = count;
        let id = FixString::from_ascii_lossy(format!("RESET-{count}").into_bytes());
        self.state.pending_local_reset = Some(PendingLocalReset::AwaitingProbe(id.clone()));
        self.send_test_request(Cow::Owned(id));
    }

    /// Whether the session has recorded an ending decision or transport loss.
    pub(crate) fn should_disconnect(&self) -> bool {
        self.state.disconnect.is_some()
    }

    /// Whether the IO loop should stop dispatching: the connection is ending
    /// ([`Self::should_disconnect`]), or the peer's Logout has been
    /// acknowledged and only its close remains
    /// ([`Self::awaiting_peer_close`]).
    pub(crate) fn should_leave_loop(&self) -> bool {
        self.should_disconnect() || self.awaiting_peer_close().is_some()
    }

    /// The recorded session ending, if one has been decided.
    #[cfg(test)]
    pub(crate) fn session_end(&self) -> Option<&SessionEnd> {
        self.state.disconnect.as_ref()
    }

    fn end_context(&self) -> EndContext {
        match self.state.logon_state {
            LogonState::Idle | LogonState::LogonSent => EndContext::Logon,
            LogonState::Established if self.state.opening_complete => EndContext::Established,
            LogonState::Established => EndContext::Logon,
            LogonState::ResetSent => EndContext::Reset,
            LogonState::LogoutSent { .. } => EndContext::LocalLogout,
            LogonState::LogoutAcknowledged { .. } => EndContext::RemoteLogout,
        }
    }

    /// Cancel any pending running-session reset barrier and drop its unsent
    /// probe `TestRequest<1>` from `admin_output`, if still queued.
    pub(super) fn cancel_pending_local_reset(&mut self) {
        if let Some(PendingLocalReset::AwaitingProbe(id)) = self.state.pending_local_reset.take() {
            self.admin_output.retain(|msg| {
                !matches!(
                    msg.try_as_admin(),
                    Some(AdminBase::TestRequest(tr)) if tr.test_req_id.as_ref() == &*id
                )
            });
        }
    }

    fn record_end(&mut self, context: EndContext, termination: Termination) {
        if self.state.disconnect.is_none() {
            self.cancel_pending_local_reset();
            self.state.disconnect = Some(SessionEnd {
                context,
                termination,
                reset_unconfirmed: self.state.local_reset_unconfirmed,
            });
        }
    }

    /// Decide to close locally. The first decision remains the context even
    /// if flushing its farewell message later fails.
    pub(crate) fn begin_disconnect(&mut self, reason: SessionEndReason) {
        self.record_end(EndContext::Closing(reason), Termination::LocalClose);
    }

    /// Record a transport outcome without replacing an earlier session cause.
    pub(crate) fn end_transport(&mut self, termination: Termination) {
        self.state.drain_app_before_logout = false;
        if let Some(end) = &mut self.state.disconnect {
            end.termination = termination;
        } else {
            self.record_end(self.end_context(), termination);
        }
    }

    /// End a protocol wait without replacing an earlier ending decision.
    pub(crate) fn end_timeout(&mut self, kind: TimeoutKind) {
        // The peer-close wait follows the completed Logout exchange; no
        // farewell output remains whose failure could obscure this timeout.
        let context = match kind {
            TimeoutKind::PeerClose => EndContext::RemoteLogout,
            _ => EndContext::Closing(SessionEndReason::Timeout(kind)),
        };
        self.record_end(context, Termination::Timeout(kind));
    }

    /// Consume the report after releasing the transport and finishing sends.
    pub(crate) fn take_session_end(&mut self) -> SessionEnd {
        self.state.disconnect.take().unwrap_or_else(|| SessionEnd {
            context: self.end_context(),
            termination: Termination::LocalClose,
            reset_unconfirmed: self.state.local_reset_unconfirmed,
        })
    }

    /// Mark the initial output as delivered before announcing readiness.
    pub(crate) fn mark_opening_complete(&mut self) {
        self.state.opening_complete = true;
    }

    /// Set the engine into a logged-on state. Used by test helpers to
    /// construct an engine that skips the logon handshake.
    #[cfg(test)]
    pub(crate) fn set_logged_on(&mut self) {
        self.state.logon_state = LogonState::Established;
        self.mark_opening_complete();
    }

    /// Mutable access to session settings. Used by tests to adjust timeouts.
    #[cfg(test)]
    pub(crate) fn session_settings_mut(&mut self) -> &mut SessionSettings {
        &mut self.session_settings
    }

    pub(crate) fn has_fatal_error(&self) -> bool {
        self.state.fatal_error
    }

    // Check at fallible engine entry points. Internal helpers propagate fatal
    // errors immediately, so nested checks cannot observe a new failure.
    fn ensure_healthy(&self) -> Result<(), FatalError> {
        if self.has_fatal_error() {
            Err(FatalError)
        } else {
            Ok(())
        }
    }

    pub(crate) fn fail_storage(
        &mut self,
        operation: &'static str,
        error: &impl Display,
    ) -> FatalError {
        error!(operation, %error, "Fatal storage or replay failure");
        self.state.fatal_error = true;
        self.begin_disconnect(SessionEndReason::StorageError);
        FatalError
    }

    /// Consume the incoming sequence number just processed.
    // The dispatch tail handles reaching MAX, including via SequenceReset.
    fn advance_target<S: MessagesStorage>(&mut self, storage: &mut S) -> Result<(), FatalError> {
        let seq_num = storage.next_target_msg_seq_num();
        if let Some(next) = seq_num.checked_add(1) {
            storage.set_next_target_msg_seq_num(next).map_err(|error| {
                error!(%seq_num, %next, "Failed to advance incoming sequence number");
                self.fail_storage("set_next_target_msg_seq_num", &error)
            })?;
            self.track_inbound_recovery(next.get());
        }
        Ok(())
    }

    fn reset_storage<S: MessagesStorage>(&mut self, storage: &mut S) -> Result<(), FatalError> {
        storage
            .reset()
            .map_err(|error| self.fail_storage("reset", &error))
    }

    /// Consume the seq num of an in-sequence message whose protocol handler
    /// does not run - because the session rejects it or the application
    /// refuses it. SequenceReset does not consume its own number (Session
    /// Layer 4.8.8; Test Cases 11(c)). The caller must apply the configured
    /// sequence consumption policy for an initial Logon refusal.
    fn consume_seq_num<S: MessagesStorage>(
        &mut self,
        msg_type: MsgTypeField,
        seq_num: SeqNum,
        storage: &mut S,
    ) -> Result<(), FatalError> {
        if msg_type != MsgTypeBase::SequenceReset
            && seq_num == storage.next_target_msg_seq_num().get()
        {
            self.advance_target(storage)?;
        }
        Ok(())
    }

    /// End a running reset whose current phase exceeded its time budget.
    pub(crate) fn on_reset_timeout(&mut self) {
        let (kind, text) = match self.reset_phase() {
            Some(ResetPhase::Probe) => {
                self.cancel_pending_local_reset();
                (
                    TimeoutKind::ResetPreparation,
                    fix_str!(
                        "Sequence number reset preparation timed out (no response to TestRequest)"
                    ),
                )
            }
            Some(ResetPhase::Sent) => (
                TimeoutKind::Logon,
                fix_str!("Sequence number reset not acknowledged"),
            ),
            None => return,
        };
        self.push_logout(None, Some(Cow::Borrowed(text)));
        self.end_timeout(kind);
    }

    /// Stage a farewell Logout and disconnect immediately. When called from
    /// `Established` (with no pending reset barrier) before any Logout has
    /// been staged, allow the terminating iteration to flush application
    /// messages already staged ahead of that Logout.
    pub(super) fn disconnect_with_logout(
        &mut self,
        session_status: Option<SessionStatusField>,
        text: Option<Cow<'static, FixStr>>,
    ) {
        let was_established = !self.state.logon_serialize_failed
            && self.state.logon_state == LogonState::Established
            && self.state.pending_local_reset.is_none();
        self.cancel_pending_local_reset();
        let staged_logout = self.push_logout(session_status, text);
        if was_established && staged_logout {
            self.state.drain_app_before_logout = true;
        }
        self.begin_disconnect(SessionEndReason::ApplicationForcedDisconnect);
    }

    pub(crate) fn on_control_logout(
        &mut self,
        session_status: Option<SessionStatusField>,
        text: Option<Cow<'static, FixStr>>,
        disconnect: bool,
    ) {
        if self.should_disconnect() {
            info!("logout requested while already disconnecting, ignoring");
            return;
        }
        if disconnect {
            self.disconnect_with_logout(session_status, text);
        } else if matches!(
            self.state.logon_state,
            LogonState::LogoutSent { .. } | LogonState::LogoutAcknowledged { .. }
        ) {
            // Preserve the first Logout and its original deadline.
            info!("logout requested while already logging out, ignoring");
        } else {
            self.send_logout(session_status, text);
        }
    }

    pub(crate) fn on_control_disconnect(&mut self) {
        self.begin_disconnect(SessionEndReason::ApplicationForcedDisconnect);
    }

    /// End the session when the incoming counter reaches `SeqNum::MAX`.
    ///
    /// Called once per processed input, after the protocol handlers have run.
    /// A `Logout<5>` goes out unless one already has - the session then ends
    /// with a `Text(58)` saying why, rather than a bare transport close.
    //
    // Deliberately not inlined at the ten sites that advance the counter.
    // Three of them emit a Logout of their own in the same call - the peer
    // would see "Logout, Reject, Logout" - and a fourth runs after the Logon
    // acknowledgement. One reaction per input keeps the wire honest.
    //
    // The `LogoutSent` arm is load-bearing, not belt-and-braces: a Logout can
    // be staged without latching `should_disconnect` at all - `ControlMsg::
    // Logout` and `InputAction::Logout { disconnect: false }` both do - so the
    // early return above does not cover it. An application asking for a
    // graceful logout, followed by a peer message that uses up the incoming
    // numbering, is exactly the case that arm catches.
    //
    // The state is deliberately NOT narrowed to `Established`. A missing
    // OrigSendingTime on the ordinary Logon path does not require a disconnect
    // of its own, and its Reject advances the counter on the way out, so it
    // can be the message that uses up the numbering - leaving this method as
    // the only thing left to end a handshake that never completed. Test Cases
    // §4.4.1 Scenario 1S(d) step 3 (and §4.3.1 Scenario 1B(d) step 3 for the
    // initiator) makes the Logout mandatory there, unlike the Reject in step 2
    // which is marked optional.
    //
    // §4.3.1's bare-drop mandate is not weakened by that: a non-Logon first
    // message never reaches here, because `check_logon_state` turns it into an
    // `InvalidLogonState` disconnect that latches above. Neither do Scenario
    // 1S(b)/(c) - duplicate or unauthenticated identity is settled before the
    // engine sees a message, which is what keeps their "would consume a
    // MsgSeqNum" warning satisfied.
    //
    // The counter itself preserves exhaustion across reconnects. This also
    // handles SequenceReset raising NextNumIn directly to MAX.
    pub(crate) fn end_session_if_target_numbering_exhausted<S: MessagesStorage>(
        &mut self,
        storage: &S,
    ) {
        if self.should_disconnect() || storage.next_target_msg_seq_num().get() < SeqNum::MAX {
            return;
        }
        // The peer's Logout took the last number and is already answered; the
        // connection is now the peer's to close. The exhausted counter still
        // prevents resuming the old numbering on the next connection.
        if let LogonState::LogoutAcknowledged { .. } = self.state.logon_state {
            return;
        }
        error!("Incoming sequence numbers exhausted; a sequence number reset is required");
        if !matches!(self.state.logon_state, LogonState::LogoutSent { .. }) {
            // `push_logout`, not `send_logout`: the connection ends in this
            // same iteration, so there is no response to wait for, and
            // entering `LogoutSent` from `LogonSent` would mark a half-open
            // handshake as logged on.
            self.push_logout(
                None,
                Some(Cow::Borrowed(fix_str!(
                    "Incoming sequence numbers exhausted"
                ))),
            );
        }
        self.begin_disconnect(SessionEndReason::SeqNumExhausted);
    }

    /// Stop an unconfirmed reset if a completed input used up the number
    /// reserved for its acknowledgement. Call only after the callback and
    /// its decision have been fully applied.
    pub(crate) fn end_session_if_reset_ack_number_consumed<S: MessagesStorage>(
        &mut self,
        storage: &S,
    ) {
        if self.should_disconnect()
            || !self.state.local_reset_unconfirmed
            || !matches!(
                self.state.logon_state,
                LogonState::LogonSent | LogonState::ResetSent
            )
            || storage.next_target_msg_seq_num().get() == 1
        {
            return;
        }
        if !self
            .admin_output
            .iter()
            .any(|msg| msg.msg_type() == MsgTypeBase::Logout)
        {
            self.push_logout(
                None,
                Some(Cow::Borrowed(fix_str!(
                    "Sequence number expected for reset acknowledgement already consumed"
                ))),
            );
        }
        self.begin_disconnect(SessionEndReason::InvalidLogonState);
    }
}
