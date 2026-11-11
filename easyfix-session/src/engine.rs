//! Synchronous session engine: shared state and coordination.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet, VecDeque},
    fmt::Display,
    future, mem,
    num::NonZeroU64,
    ops::{Range, RangeInclusive},
    time::{Duration, Instant},
};

use easyfix_core::{
    base_messages::{AdminBase, LogonBase, MsgTypeBase, ResendRequestBase, SequenceResetBase},
    basic_types::{FixStr, FixString, MsgTypeField, NonZeroSeqNum, SeqNum, SessionStatusField},
    fix_str,
    message::SessionMessage,
};
use thiserror::Error;
use tracing::{Span, error, info, info_span, warn};

use crate::{
    application::{EndContext, SessionEnd, SessionEndReason, Termination, TimeoutKind},
    io::{
        sender::{OutboundQueue, Sender},
        time::TimerBackend,
    },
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
mod timers;
mod transient_arena;
mod validation;

#[cfg(test)]
mod tests;

use logon::supports_seq_num_reset;
pub(crate) use output::OutboundStep;
pub(crate) use recovery::ResendStep;
use recovery::validate_gap_fill_fits;
use timers::SessionTimers;
use transient_arena::TransientArena;

pub(crate) use crate::io::sender::OutboundPolicy;

/// Validated session startup parameters produced before constructing storage.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionPreflight {
    pub(crate) max_message_size: usize,
    pub(crate) supports_seq_num_reset: bool,
}

/// Session configuration failures detected before constructing storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreflightError {
    MaxMessageSizeTooSmall { required: usize, configured: usize },
    ResetSeqNumFlagNotSupportedInLogon,
}

/// Validate that a session's settings can serialize a gap-fill and satisfy any
/// configured sequence-number reset permissions.
pub(crate) fn preflight_session<M: SessionMessage>(
    session_id: &SessionId,
    settings: &SessionSettings,
    check_reset_on_connect: bool,
) -> Result<SessionPreflight, PreflightError> {
    let max_message_size = usize::from(settings.max_message_size.get());
    if let Err(required) =
        validate_gap_fill_fits::<M>(session_id, max_message_size, settings.time_precision)
    {
        return Err(PreflightError::MaxMessageSizeTooSmall {
            required,
            configured: max_message_size,
        });
    }
    let supports_seq_num_reset = supports_seq_num_reset::<M>(settings);
    let requires_reset = settings.accept_reset_in_session
        || (check_reset_on_connect && settings.accept_reset_on_connect);
    if requires_reset && !supports_seq_num_reset {
        return Err(PreflightError::ResetSeqNumFlagNotSupportedInLogon);
    }
    Ok(SessionPreflight {
        max_message_size,
        supports_seq_num_reset,
    })
}

/// How the IO loop should conclude when the engine is ready to leave the main
/// select loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoopExit {
    /// Leave immediately without writing further output.
    Abort,
    /// Drain remaining farewell output per [`OutboundPolicy`] and leave.
    Flush,
}

/// How the IO loop's event select should await outbound queue activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutboundWake {
    /// Do not poll outbound queue wakeups.
    None,
    /// Wake whenever the outbound queue is non-empty (`OutboundPolicy::All`).
    NonEmpty,
    /// Sends are held while logged on with a count cap configured: wake when a
    /// new application send arrives so the slow-consumer count cap can fire.
    NewApp,
}

/// Entry parked in the out-of-order inbound sequence queue.
#[derive(Debug)]
enum QueuedEntry<M> {
    /// Message whose validation and delivery wait until the preceding gap closes.
    Deferred(Box<M>),
    /// Sequence slot of a too-high `Logon` or `ResendRequest` whose protocol
    /// action ran on receipt; draining only advances `NextNumIn`.
    AlreadyProcessed,
}

/// Remaining work after processing an accepted message or a validation refusal.
#[derive(Debug)]
enum HandlerResult {
    /// Engine handled the message internally; nothing more to do.
    Handled,
    /// Sequence number was too high before body processing: park the original
    /// message as [`QueuedEntry::Deferred`] and send a `ResendRequest` for the gap.
    EnqueueDeferred,
    /// Sequence number was too high on a message already processed or refused
    /// at receipt: park [`QueuedEntry::AlreadyProcessed`] and send a
    /// `ResendRequest` for the gap.
    EnqueueProcessed,
    /// End the session by latching the reason and teardown mode.
    Disconnect(SessionEndReason, ClosingMode),
}

/// Output entry produced by engine methods.
#[derive(Debug)]
pub(crate) enum PendingOutput {
    /// Message serialized into storage slot.
    Stored(NonZeroSeqNum),
    /// Byte range in the transient arena: a resend, gap fill, or first send
    /// without history.
    Transient(Range<usize>),
}

/// Owned admin-body projection carried from validation across the async
/// `on_admin_msg_in` callback into [`SessionEngine::process_admin_input`].
#[derive(Debug)]
pub(crate) enum ValidatedAdmin {
    Heartbeat { test_req_id: Option<FixString> },
    TestRequest { test_req_id: FixString },
    ResendRequest(ResendRequestBase),
    Reject,
    SequenceReset(SequenceResetBase),
    Logout,
    Logon(LogonBase),
}

pub(super) fn msg_span(dir: &'static str, msg_type: MsgTypeField, seq_num: SeqNum) -> Span {
    info_span!("msg", dir, %msg_type, seq_num)
}

/// Result of processing an inbound message.
#[derive(Debug)]
pub(crate) enum InputResult<M> {
    /// Engine handled internally, no async callback needed.
    Handled,
    /// Validated message ready for the async application callback inside
    /// `span`. `admin` is `Some` for administrative messages (`on_admin_msg_in`
    /// -> [`SessionEngine::process_admin_input`]) and `None` for application
    /// messages (`on_app_msg_in` -> [`SessionEngine::process_app_input`]).
    Deliver {
        msg: Box<M>,
        seq_num: SeqNum,
        msg_type: MsgTypeField,
        admin: Option<ValidatedAdmin>,
        span: Span,
    },
}

/// The session has latched an unrecoverable storage or replay failure.
#[derive(Debug, Error)]
#[error("fatal storage or replay failure")]
pub(crate) struct FatalError;

/// Deferred graceful `Logout<5>` requested while the acceptor's opening
/// `Logon<A>` acknowledgement is still awaiting transport flush.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingLogout {
    session_status: Option<SessionStatusField>,
    text: Option<Cow<'static, FixStr>>,
}

/// Logon-protocol lifecycle state.
///
/// Session closing and transport teardown are tracked separately via
/// [`SessionState::closing`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum LogonState {
    /// Pre-logon. Acceptor: waiting for inbound Logon. Initiator:
    /// briefly here before [`SessionEngine::send_logon_request`] runs.
    Idle,
    /// Initiator only: Logon sent, awaiting peer's response.
    LogonSent,
    /// Acceptor: peer's initial Logon accepted and our Logon acknowledgement
    /// staged, awaiting transport flush before readiness. A graceful local
    /// Logout requested in this window waits in `pending_logout` until the
    /// opening `Logon<A>` ACK has reached the transport and opening completes.
    LogonAccepted {
        pending_logout: Option<PendingLogout>,
    },
    /// Both directions logged on and opening output flushed. Normal traffic flows.
    Established,
    /// Our reset Logon is outstanding; only its ACK or a refusal is accepted
    /// while the reset remains unconfirmed. Uses the separate Logon-response
    /// budget; application sends and normal keep-alive output stay held.
    ResetSent,
    /// Our Logout is queued or awaiting the peer's response. Never entered
    /// while `local_reset_unconfirmed` is true. `drain_app` stays `true` until
    /// our `Logout<5>` is dequeued from the unified outbound queue.
    LogoutSent { drain_app: bool },
    /// We've acknowledged the peer's Logout request and are waiting for it
    /// to close the connection. Terminal for the protocol: the IO loop stops
    /// feeding input here, so no handler runs in this state. `drain_app` stays
    /// `true` until our `Logout<5>` acknowledgement is dequeued.
    LogoutAcknowledged { drain_app: bool },
}

/// Delivery state of the one-shot `SessionHandler::on_session_ready` callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadyState {
    /// Session has not reached [`LogonState::Established`] yet.
    Pending,
    /// First transition into [`LogonState::Established`] happened; ready to
    /// hand over a [`Sender`] to `on_session_ready`.
    Ready,
    /// `on_session_ready` has been handed its [`Sender`].
    Delivered,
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

/// Phase of a locally requested running reset, for time-budget selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResetPhase {
    Probe,
    Sent,
}

/// Mutually exclusive teardown posture once a session has decided to close.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClosingMode {
    /// Drain staged application entries ahead of the farewell `Logout<5>` in
    /// strict FIFO order, switching to [`Self::FlushAdmin`] when `Logout<5>`
    /// is dequeued.
    DrainAppThenAdmin,
    /// Flush farewell pending and admin output only; post-loop archiving into
    /// storage remains allowed.
    FlushAdmin,
    /// Silent/immediate disconnect: leave via [`LoopExit::Abort`] without
    /// writing further queued output; post-loop archiving remains allowed when
    /// storage is healthy and no unsent `Logon<A>` remains in the queue.
    Silent,
    /// An outgoing `Logon<A>` failed serialization without consuming its
    /// sequence number: forbid application sends, drain, and post-loop
    /// archiving under the aborted number.
    LogonAborted,
    /// Unrecoverable storage or replay failure: halt all further output,
    /// storage access, and post-loop archiving.
    FatalStorage,
}

/// Latched closing state combining the first-writer [`SessionEnd`] report with
/// the active [`ClosingMode`]. `end` becomes `None` once consumed when a sticky
/// mode (`LogonAborted` / `FatalStorage`) must remain latched.
struct ClosingState {
    end: Option<SessionEnd>,
    mode: ClosingMode,
}

/// Internal session state.
struct SessionState<M> {
    /// Logon-protocol lifecycle position. See [`LogonState`] for the
    /// per-variant semantics.
    logon_state: LogonState,
    /// One-shot `on_session_ready` readiness state for this connection.
    ready: ReadyState,
    /// A locally initiated reset has not yet been confirmed by the peer.
    /// Cleared only by validation of a fresh, correctly formed reset ACK.
    local_reset_unconfirmed: bool,
    pending_local_reset: Option<PendingLocalReset>,
    // Never reset with the FIX counters: a late Heartbeat must not match a
    // later probe, even when the clock has not advanced.
    reset_probe_count: u64,
    /// Whether the admin message most recently prepared by
    /// `prepare_next_outbound` is a `Logout<5>` whose transport write arms the
    /// logout/peer-close timer.
    in_flight_logout: bool,
    /// `Some` once the session has decided to close, carrying the first-writer
    /// [`SessionEnd`] report and teardown [`ClosingMode`].
    closing: Option<ClosingState>,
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
    /// Active outbound resend range currently being replayed.
    active_resend: Option<RangeInclusive<SeqNum>>,
    /// Range of sequence numbers we've requested the peer to resend
    /// (via ResendRequest). Used for suppression of redundant requests.
    resend_range: Option<RangeInclusive<SeqNum>>,
    /// Next expected `MsgSeqNum` tracked for inbound recovery progress.
    inbound_recovery_target: Option<SeqNum>,
    /// Out-of-sequence entries held until the preceding gap is filled, keyed by
    /// `MsgSeqNum`.
    queue: BTreeMap<SeqNum, QueuedEntry<M>>,
}

impl<M> SessionState<M> {
    fn new() -> Self {
        SessionState {
            logon_state: LogonState::Idle,
            ready: ReadyState::Pending,
            local_reset_unconfirmed: false,
            pending_local_reset: None,
            reset_probe_count: 0,
            in_flight_logout: false,
            closing: None,
            grace_period_test_req_ids: HashSet::new(),
            next_expected_msg_seq_num: None,
            heartbeat_interval: None,
            active_resend: None,
            resend_range: None,
            inbound_recovery_target: None,
            queue: BTreeMap::new(),
        }
    }
}

/// Synchronous FIX session protocol engine.
///
/// Protocol logic runs through plain `&mut self` methods - no transport I/O and
/// no control channels. The engine owns the consumer half of the shared
/// [`OutboundQueue`] so engine administrative messages and application sends
/// share one FIFO queue governed by [`OutboundPolicy`]. The IO loop drives
/// this engine and handles async transport I/O, handler callbacks, and timers.
pub(crate) struct SessionEngine<M> {
    /// Internal protocol state.
    state: SessionState<M>,
    /// Synchronous protocol and keep-alive deadlines.
    timers: SessionTimers,
    /// Session identity (SenderCompID / TargetCompID pair).
    session_id: SessionId,
    /// Static configuration.
    session_settings: SessionSettings,
    timer_backend: TimerBackend,
    /// Serialized messages ready for TCP write.
    output: VecDeque<PendingOutput>,
    /// Unified outbound FIFO queue shared with `Sender<M>` handles.
    outbound: OutboundQueue<M>,
    /// Pending resend ranges from incoming ResendRequests and from implicit
    /// requests via Logon NextExpectedMsgSeqNum(789).
    pending_resends: VecDeque<RangeInclusive<SeqNum>>,
    /// Current accumulating gap-fill range (begin, end) for resend processing.
    gap_fill_range: Option<(SeqNum, SeqNum)>,
    /// Linear cursor arena for transient message serialization (resends,
    /// gap fills, and sends without history).
    transient: TransientArena,
}

impl<M: SessionMessage> SessionEngine<M> {
    pub(crate) fn new(
        session_id: SessionId,
        session_settings: SessionSettings,
        timer_backend: TimerBackend,
    ) -> Self {
        let max_message_size = usize::from(session_settings.max_message_size.get());
        let mut state = SessionState::new();
        // Seed the effective heartbeat interval from settings; the acceptor
        // overwrites it with the initiator's adopted value during Logon.
        state.heartbeat_interval = session_settings.heartbeat_interval.map(NonZeroU64::from);
        let initial_heartbeat = state
            .heartbeat_interval
            .map(|secs| Duration::from_secs(secs.get()));
        let timers = SessionTimers::new(
            initial_heartbeat,
            session_settings.auto_disconnect_after_no_logon_response,
            timer_backend,
        );
        SessionEngine {
            state,
            timers,
            session_id,
            session_settings,
            timer_backend,
            output: VecDeque::new(),
            outbound: OutboundQueue::new(timer_backend),
            pending_resends: VecDeque::new(),
            gap_fill_range: None,
            transient: TransientArena::new(max_message_size),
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

    pub(super) fn was_established(&self) -> bool {
        self.state.ready != ReadyState::Pending
    }

    pub(super) fn enter_established_state(&mut self) {
        self.state.logon_state = LogonState::Established;
        if self.state.ready == ReadyState::Pending {
            self.state.ready = ReadyState::Ready;
        }
    }

    /// Consume the one-shot readiness transition and hand out the connection's
    /// [`Sender`], returning `None` if not ready, already delivered, or closing.
    pub(crate) fn take_ready_sender(&mut self) -> Option<Sender<M>> {
        if self.state.ready != ReadyState::Ready || self.loop_exit().is_some() {
            return None;
        }
        self.state.ready = ReadyState::Delivered;
        Some(self.outbound.sender())
    }

    /// Obtain a [`Sender`] bound to this engine's outbound queue for unit tests.
    #[cfg(test)]
    pub(crate) fn test_sender(&self) -> Sender<M> {
        self.outbound.sender()
    }

    #[cfg(test)]
    pub(crate) fn has_admin_output(&self) -> bool {
        self.outbound.has_admin()
    }

    pub(crate) fn is_logged_on(&self) -> bool {
        match &self.state.logon_state {
            LogonState::LogonAccepted { .. } | LogonState::Established | LogonState::ResetSent => {
                true
            }
            LogonState::LogoutSent { .. } => self.was_established(),
            LogonState::Idle | LogonState::LogonSent | LogonState::LogoutAcknowledged { .. } => {
                false
            }
        }
    }

    fn closing_mode(&self) -> Option<ClosingMode> {
        self.state.closing.as_ref().map(|closing| closing.mode)
    }

    fn is_fatal(&self) -> bool {
        self.closing_mode() == Some(ClosingMode::FatalStorage)
    }

    /// Current dequeue policy governing [`Self::prepare_next_outbound`].
    pub(crate) fn outbound_policy(&self) -> OutboundPolicy {
        if matches!(
            self.closing_mode(),
            Some(ClosingMode::FatalStorage | ClosingMode::LogonAborted | ClosingMode::Silent)
        ) {
            return OutboundPolicy::Hold;
        }
        if let Some(mode) = self.closing_mode() {
            return if mode == ClosingMode::DrainAppThenAdmin && !self.has_resend_work() {
                OutboundPolicy::All
            } else {
                OutboundPolicy::AdminOnly
            };
        }
        if let LogonState::LogoutAcknowledged { drain_app } = self.state.logon_state {
            return if drain_app && !self.has_resend_work() {
                OutboundPolicy::All
            } else {
                OutboundPolicy::AdminOnly
            };
        }
        // Non-closing admin output waits behind active/pending replay
        // (FIX Session Layer §4.8.8), except the acceptor's opening Logon ACK
        // which must precede implicit tag-789 replay (§4.4.1).
        if !matches!(self.state.logon_state, LogonState::LogonAccepted { .. })
            && self.has_resend_work()
        {
            return OutboundPolicy::Hold;
        }
        match &self.state.logon_state {
            LogonState::Established if self.state.pending_local_reset.is_none() => {
                OutboundPolicy::All
            }
            LogonState::LogoutSent { drain_app: true } => OutboundPolicy::All,
            LogonState::Idle
            | LogonState::LogonSent
            | LogonState::LogonAccepted { .. }
            | LogonState::Established
            | LogonState::ResetSent
            | LogonState::LogoutSent { drain_app: false }
            | LogonState::LogoutAcknowledged { .. } => OutboundPolicy::AdminOnly,
        }
    }

    /// Whether the next `drain_outbound` call can immediately dequeue an
    /// engine administrative entry.
    pub(crate) fn has_ready_admin(&self) -> bool {
        match self.outbound_policy() {
            OutboundPolicy::Hold => false,
            OutboundPolicy::AdminOnly => self.outbound.has_admin(),
            OutboundPolicy::All => self.outbound.front_is_admin(),
        }
    }

    /// Number of staged application entries currently queued.
    pub(crate) fn outbound_app_len(&self) -> usize {
        self.outbound.app_len()
    }

    /// Decide how the IO loop's event select should await outbound activity.
    pub(crate) fn outbound_wake(&self) -> OutboundWake {
        match self.outbound_policy() {
            OutboundPolicy::All => OutboundWake::NonEmpty,
            OutboundPolicy::AdminOnly
                if self.is_logged_on()
                    && self.session_settings.max_outbound_queued_messages.is_some() =>
            {
                OutboundWake::NewApp
            }
            OutboundPolicy::Hold | OutboundPolicy::AdminOnly => OutboundWake::None,
        }
    }

    /// Whether `mode` would resolve immediately without parking.
    pub(crate) fn is_outbound_wake_ready(&self, mode: OutboundWake) -> bool {
        match mode {
            OutboundWake::None => false,
            OutboundWake::NonEmpty => !self.outbound.is_empty(),
            OutboundWake::NewApp => self.outbound.has_unseen_app_pushes(),
        }
    }

    /// Wait for outbound queue activity according to `mode`, without popping.
    pub(crate) async fn wait_for_outbound(&self, mode: OutboundWake) {
        match mode {
            OutboundWake::None => future::pending().await,
            OutboundWake::NonEmpty => self.outbound.wait_until_non_empty().await,
            OutboundWake::NewApp => self.outbound.wait_for_new_app().await,
        }
    }

    /// How the IO loop should conclude if the engine is ready to leave the main
    /// select loop, or `None` while normal loop execution continues.
    pub(crate) fn loop_exit(&self) -> Option<LoopExit> {
        match self.closing_mode() {
            Some(ClosingMode::FatalStorage | ClosingMode::LogonAborted | ClosingMode::Silent) => {
                Some(LoopExit::Abort)
            }
            Some(ClosingMode::DrainAppThenAdmin | ClosingMode::FlushAdmin) => Some(LoopExit::Flush),
            None if matches!(
                self.state.logon_state,
                LogonState::LogoutAcknowledged { .. }
            ) =>
            {
                Some(LoopExit::Flush)
            }
            None => None,
        }
    }

    /// When the peer's `Logout<5>` has been acknowledged without a local
    /// closing decision, returns `Some(deadline)` for waiting on the peer's
    /// transport close (FIX Session Layer §4.6, Figure 9; Test Cases Scenario
    /// 13(b)).
    pub(crate) fn peer_close_wait(&self) -> Option<Option<Instant>> {
        (self.state.closing.is_none()
            && matches!(
                self.state.logon_state,
                LogonState::LogoutAcknowledged { .. }
            ))
        .then(|| self.timers.protocol_deadline())
    }

    /// Whether post-loop finalization may archive unsent application messages
    /// into storage for later replay.
    pub(crate) fn can_archive_on_end(&self) -> bool {
        self.session_settings.persist_messages
            && !matches!(
                self.closing_mode(),
                Some(ClosingMode::LogonAborted | ClosingMode::FatalStorage)
            )
            && !self
                .outbound
                .any_admin(|msg| msg.msg_type() == MsgTypeBase::Logon)
    }

    /// Mark the most recently dequeued admin message as delivered to the
    /// transport.
    pub(crate) fn mark_admin_written(&mut self) {
        if mem::take(&mut self.state.in_flight_logout) {
            self.mark_logout_written();
        }
    }

    pub(super) fn reset_phase(&self) -> Option<ResetPhase> {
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
            || self.should_disconnect()
            || self.state.pending_local_reset.is_some()
        {
            warn!("running reset requested outside established state or already pending, ignoring");
            return;
        }
        let Some(count) = self.state.reset_probe_count.checked_add(1) else {
            error!("reset probe identifiers exhausted");
            self.begin_silent_disconnect(SessionEndReason::InvalidLogonState);
            return;
        };
        self.state.reset_probe_count = count;
        let id = FixString::from_ascii_lossy(format!("RESET-{count}").into_bytes());
        self.state.pending_local_reset = Some(PendingLocalReset::AwaitingProbe(id.clone()));
        self.timers
            .begin_reset_probe(self.session_settings.running_session_reset_timeout);
        self.send_test_request(Cow::Owned(id));
    }

    /// Whether the session has recorded an ending decision or transport loss.
    pub(super) fn should_disconnect(&self) -> bool {
        self.state.closing.is_some()
    }

    /// Earliest armed protocol or keep-alive deadline, or `None` when no
    /// finite deadline is armed or the session has decided to disconnect.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        if self.should_disconnect() {
            return None;
        }
        self.timers.next_deadline()
    }

    /// Restart outbound keep-alive silence tracking after bytes are written.
    pub(crate) fn on_output_written(&mut self) {
        if self.outbound_keep_alive_active() {
            self.timers.rearm_outbound_idle();
        }
    }

    /// Enforce `max_outbound_queued_messages` and `max_outbound_lag`, including
    /// one `max_outbound_lag` grace window after held sends resume.
    pub(crate) fn check_slow_consumer(&mut self) -> bool {
        // Gated on `is_logged_on()`: `SlowConsumer` means an *established* peer
        // falling behind, including while sends are held during replay, reset,
        // or graceful logout (subject to the count cap).
        if !self.is_logged_on() {
            return false;
        }
        self.outbound.mark_app_pushes_seen();

        let sends_held = self.outbound_policy() != OutboundPolicy::All;
        let max_lag = self.session_settings.max_outbound_lag;
        let in_send_grace = self.timers.in_send_grace(sends_held, max_lag);

        let backlog_len = self.outbound.app_len();
        let head_age = self.outbound.head_app_age();

        let over_count = self
            .session_settings
            .max_outbound_queued_messages
            .is_some_and(|max| backlog_len > max.get());
        let over_lag = !sends_held
            && !in_send_grace
            && max_lag.zip(head_age).is_some_and(|(max, age)| age > max);
        if over_count || over_lag {
            self.begin_silent_disconnect(SessionEndReason::SlowConsumer);
            return true;
        }
        false
    }

    /// Poll and process all session timeouts that have elapsed up to `now`.
    ///
    /// Terminating budgets run ahead of keep-alive timers, and periodic timers
    /// are rearmed from `now` so [`Self::next_deadline`] is `None` or strictly
    /// after `now` on return.
    pub(crate) fn poll_timeouts(&mut self) {
        if self.is_fatal() {
            return;
        }
        let now = self.timers.now();
        if self.expire_terminating_timeouts_at(now) {
            return;
        }
        if self.timers.take_expired_inbound_idle(now) {
            self.on_input_timeout_at(now);
            if self.loop_exit().is_some() {
                return;
            }
        }
        if self.timers.take_expired_outbound_idle(now) {
            self.on_output_timeout();
        }
    }

    /// Expire any elapsed terminating session budget before starting new
    /// inbound, queued-drain, or resend work. Returns `true` if the session
    /// must leave the main loop.
    pub(super) fn expire_terminating_timeouts(&mut self) -> bool {
        self.expire_terminating_timeouts_at(self.timers.now())
    }

    fn expire_terminating_timeouts_at(&mut self, now: Instant) -> bool {
        if self.should_disconnect() {
            return true;
        }
        if matches!(
            self.state.logon_state,
            LogonState::LogoutAcknowledged { .. }
        ) {
            if self.timers.take_expired_protocol(now) {
                self.on_peer_close_timeout();
            }
            return true;
        }
        if self.timers.take_expired_protocol(now) {
            match &self.state.logon_state {
                LogonState::Idle | LogonState::LogonSent => {
                    warn!("no Logon response from peer, disconnecting");
                    self.on_logon_timeout();
                    return true;
                }
                LogonState::LogoutSent { .. } => {
                    self.on_logout_timeout();
                    return true;
                }
                _ => {
                    self.on_reset_timeout();
                    return self.loop_exit().is_some();
                }
            }
        }
        if self.timers.take_expired_inbound_recovery(now) {
            self.on_inbound_recovery_timeout();
            return self.loop_exit().is_some();
        }
        false
    }

    /// The recorded session ending, if one has been decided.
    #[cfg(test)]
    pub(crate) fn session_end(&self) -> Option<&SessionEnd> {
        self.state
            .closing
            .as_ref()
            .and_then(|closing| closing.end.as_ref())
    }

    fn end_context(&self) -> EndContext {
        match &self.state.logon_state {
            LogonState::Idle | LogonState::LogonSent | LogonState::LogonAccepted { .. } => {
                EndContext::Logon
            }
            LogonState::Established => EndContext::Established,
            LogonState::ResetSent => EndContext::Reset,
            LogonState::LogoutSent { .. } => EndContext::LocalLogout,
            LogonState::LogoutAcknowledged { .. } => EndContext::RemoteLogout,
        }
    }

    /// Cancel any pending running-session reset barrier and drop its unsent
    /// probe `TestRequest<1>` from the outbound queue, if still queued.
    pub(super) fn cancel_pending_local_reset(&mut self) {
        if let Some(pending) = self.state.pending_local_reset.take() {
            if let PendingLocalReset::AwaitingProbe(id) = pending {
                self.outbound.retain_admin(|msg| {
                    !matches!(
                        msg.try_as_admin(),
                        Some(AdminBase::TestRequest(tr)) if tr.test_req_id.as_ref() == &*id
                    )
                });
            }
            self.timers.disarm_protocol();
        }
    }

    /// Drop unsent engine-generated `TestRequest<1>` and `ResendRequest<2>`
    /// entries when entering teardown so they do not go out ahead of `Logout<5>`.
    pub(super) fn drop_unsent_requests(&mut self) {
        self.outbound.retain_admin(|msg| {
            !matches!(
                msg.try_as_admin(),
                Some(AdminBase::TestRequest(_) | AdminBase::ResendRequest(_))
            )
        });
    }

    /// Whether application entries staged ahead of a fresh (or still-queued)
    /// `Logout<5>` may drain in FIFO order before it.
    pub(super) fn can_drain_app_before_logout(&self) -> bool {
        self.state.closing.is_none()
            && self.state.ready == ReadyState::Delivered
            && (matches!(
                self.state.logon_state,
                LogonState::Established if self.state.pending_local_reset.is_none()
            ) || matches!(
                self.state.logon_state,
                LogonState::LogoutSent { drain_app: true }
                    | LogonState::LogoutAcknowledged { drain_app: true }
            ))
    }

    pub(super) fn closing_mode_for_logout(
        &self,
        can_drain_app: bool,
        staged_logout: bool,
    ) -> ClosingMode {
        if can_drain_app
            && (staged_logout
                || matches!(
                    self.state.logon_state,
                    LogonState::LogoutSent { drain_app: true }
                        | LogonState::LogoutAcknowledged { drain_app: true }
                ))
        {
            ClosingMode::DrainAppThenAdmin
        } else {
            ClosingMode::FlushAdmin
        }
    }

    fn record_end(&mut self, context: EndContext, termination: Termination, mode: ClosingMode) {
        if self.state.closing.is_none() {
            self.cancel_pending_local_reset();
            self.drop_unsent_requests();
            self.state.closing = Some(ClosingState {
                end: Some(SessionEnd {
                    context,
                    termination,
                    reset_unconfirmed: self.state.local_reset_unconfirmed,
                }),
                mode,
            });
        }
    }

    /// Decide to close locally with an explicit teardown mode. The first
    /// decision remains the context even if flushing its farewell message
    /// later fails.
    pub(super) fn begin_disconnect_with_mode(
        &mut self,
        reason: SessionEndReason,
        mode: ClosingMode,
    ) {
        self.record_end(EndContext::Closing(reason), Termination::LocalClose, mode);
    }

    /// Decide to close locally, flushing farewell admin output only.
    pub(super) fn begin_flush_disconnect(&mut self, reason: SessionEndReason) {
        self.begin_disconnect_with_mode(reason, ClosingMode::FlushAdmin);
    }

    /// Decide to close locally and silently (`LoopExit::Abort`), without
    /// writing further queued output.
    pub(super) fn begin_silent_disconnect(&mut self, reason: SessionEndReason) {
        self.begin_disconnect_with_mode(reason, ClosingMode::Silent);
    }

    /// Stage a farewell `Logout<5>` (when none has been sent/acknowledged yet)
    /// and record a closing decision, preserving FIFO drain of preceding `App`
    /// entries when the session was in active application flow.
    pub(super) fn begin_logout_disconnect(
        &mut self,
        reason: SessionEndReason,
        session_status: Option<SessionStatusField>,
        text: Option<Cow<'static, FixStr>>,
    ) {
        let can_drain_app = self.can_drain_app_before_logout();
        self.cancel_pending_local_reset();
        let (session_status, text) = match &mut self.state.logon_state {
            LogonState::LogonAccepted { pending_logout } => pending_logout
                .take()
                .map_or((session_status, text), |prev| {
                    (prev.session_status, prev.text)
                }),
            _ => (session_status, text),
        };
        let staged_logout = self.push_logout(session_status, text);
        let mode = self.closing_mode_for_logout(can_drain_app, staged_logout);
        self.begin_disconnect_with_mode(reason, mode);
    }

    /// Record a transport outcome without replacing an earlier session cause.
    pub(crate) fn end_transport(&mut self, termination: Termination) {
        let mode = match termination {
            Termination::LocalClose
                if self
                    .outbound
                    .any_admin(|msg| msg.msg_type() == MsgTypeBase::Logout) =>
            {
                ClosingMode::FlushAdmin
            }
            _ => ClosingMode::Silent,
        };
        if let Some(closing) = &mut self.state.closing {
            if let Some(end) = &mut closing.end {
                end.termination = termination;
            }
            if !matches!(
                closing.mode,
                ClosingMode::LogonAborted | ClosingMode::FatalStorage
            ) {
                closing.mode = mode;
            }
        } else {
            self.record_end(self.end_context(), termination, mode);
        }
    }

    /// End a protocol wait without replacing an earlier ending decision.
    pub(super) fn end_timeout(&mut self, kind: TimeoutKind, mode: ClosingMode) {
        // The peer-close wait follows the completed Logout exchange; no
        // farewell output remains whose failure could obscure this timeout.
        let context = match kind {
            TimeoutKind::PeerClose => EndContext::RemoteLogout,
            _ => EndContext::Closing(SessionEndReason::Timeout(kind)),
        };
        self.record_end(context, Termination::Timeout(kind), mode);
    }

    /// Consume the report after releasing the transport and finishing sends.
    pub(crate) fn take_session_end(&mut self) -> SessionEnd {
        let taken = match &mut self.state.closing {
            Some(closing)
                if matches!(
                    closing.mode,
                    ClosingMode::LogonAborted | ClosingMode::FatalStorage
                ) =>
            {
                closing.end.take()
            }
            closing => closing.take().and_then(|c| c.end),
        };
        taken.unwrap_or_else(|| SessionEnd {
            context: self.end_context(),
            termination: Termination::LocalClose,
            reset_unconfirmed: self.state.local_reset_unconfirmed,
        })
    }

    /// Complete the acceptor's opening transition once its initial `Logon<A>`
    /// acknowledgement has been flushed.
    pub(crate) fn mark_opening_complete(&mut self) {
        if let LogonState::LogonAccepted { pending_logout } = &mut self.state.logon_state {
            let pending = pending_logout.take();
            self.enter_established_state();
            if let Some(pending) = pending {
                self.send_logout(pending.session_status, pending.text);
            }
        }
    }

    /// Set the engine into a logged-on state. Used by test helpers to
    /// construct an engine that skips the logon handshake.
    #[cfg(test)]
    pub(crate) fn set_logged_on(&mut self) {
        self.state.logon_state = LogonState::Established;
        self.state.ready = ReadyState::Delivered;
        let interval = self.heartbeat_interval();
        self.timers.enter_established(interval);
    }

    /// Mutable access to session settings. Used by tests to adjust timeouts.
    #[cfg(test)]
    pub(crate) fn session_settings_mut(&mut self) -> &mut SessionSettings {
        &mut self.session_settings
    }

    // Check at fallible engine entry points. Internal helpers propagate fatal
    // errors immediately, so nested checks cannot observe a new failure.
    fn ensure_healthy(&self) -> Result<(), FatalError> {
        if self.is_fatal() {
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
        if let Some(closing) = &mut self.state.closing {
            closing.mode = ClosingMode::FatalStorage;
        } else {
            self.record_end(
                EndContext::Closing(SessionEndReason::StorageError),
                Termination::LocalClose,
                ClosingMode::FatalStorage,
            );
        }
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
    pub(super) fn on_reset_timeout(&mut self) {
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
        self.end_timeout(kind, ClosingMode::FlushAdmin);
    }

    /// Stage a farewell Logout and disconnect immediately. When called from
    /// active `Established` (or `LogoutSent` / `LogoutAcknowledged` while
    /// `Logout<5>` is still queued) before any closing decision, allow the
    /// terminating iteration to flush application messages already staged ahead
    /// of that Logout.
    pub(super) fn disconnect_with_logout(
        &mut self,
        session_status: Option<SessionStatusField>,
        text: Option<Cow<'static, FixStr>>,
    ) {
        self.begin_logout_disconnect(
            SessionEndReason::ApplicationForcedDisconnect,
            session_status,
            text,
        );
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
        if let Some(closing) = &mut self.state.closing {
            if !matches!(
                closing.mode,
                ClosingMode::LogonAborted | ClosingMode::FatalStorage
            ) {
                closing.mode = ClosingMode::Silent;
            }
        } else {
            self.begin_silent_disconnect(SessionEndReason::ApplicationForcedDisconnect);
        }
    }

    /// Complete an inbound processing step once its protocol reaction and any
    /// application callback have finished.
    pub(super) fn finish_input_step<S: MessagesStorage>(
        &mut self,
        storage: &mut S,
    ) -> Result<(), FatalError> {
        self.ensure_healthy()?;
        self.end_session_if_reset_ack_number_consumed(storage);
        self.end_session_if_target_numbering_exhausted(storage);
        self.request_next_queued_gap(storage);
        let _ = self.maybe_complete_pending_reset(storage)?;
        Ok(())
    }

    /// End the session when the incoming counter reaches `SeqNum::MAX`.
    //
    // Runs once per input after handlers to emit at most one Logout; stays open
    // across Idle/LogonSent/LogonAccepted/LogoutSent (without weakening the
    // bare-drop rule for non-Logon first frames from Test Cases §4.4.2
    // Scenario 2S; §4.3.1 recommends the same) and covers SequenceReset jumps
    // to MAX.
    pub(super) fn end_session_if_target_numbering_exhausted<S: MessagesStorage>(
        &mut self,
        storage: &S,
    ) {
        if self.should_disconnect() || storage.next_target_msg_seq_num().get() < SeqNum::MAX {
            return;
        }
        // Peer's Logout already took the last number and was answered.
        if matches!(
            self.state.logon_state,
            LogonState::LogoutAcknowledged { .. }
        ) {
            return;
        }
        error!("Incoming sequence numbers exhausted; a sequence number reset is required");
        self.begin_logout_disconnect(
            SessionEndReason::SeqNumExhausted,
            None,
            Some(Cow::Borrowed(fix_str!(
                "Incoming sequence numbers exhausted"
            ))),
        );
    }

    /// Stop an unconfirmed reset if a completed input used up the number
    /// reserved for its acknowledgement. Call only after the callback and
    /// its decision have been fully applied.
    fn end_session_if_reset_ack_number_consumed<S: MessagesStorage>(&mut self, storage: &S) {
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
            .outbound
            .any_admin(|msg| msg.msg_type() == MsgTypeBase::Logout)
        {
            self.push_logout(
                None,
                Some(Cow::Borrowed(fix_str!(
                    "Sequence number expected for reset acknowledgement already consumed"
                ))),
            );
        }
        self.begin_flush_disconnect(SessionEndReason::InvalidLogonState);
    }
}
