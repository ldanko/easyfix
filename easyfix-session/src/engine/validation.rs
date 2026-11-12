//! Inbound message validation and the session's response to failures.

use std::borrow::Cow;

use chrono::Utc;
use easyfix_core::{
    base_messages::{
        HeaderBase, MsgTypeBase, ResendRequestBase, SequenceResetBase, SessionStatusBase,
    },
    basic_types::{
        FixStr, FixString, MsgTypeField, SeqNum, SessionStatusField, TagNum, UtcTimestamp,
    },
    fix_str,
    message::SessionMessage,
};
use tracing::{error, warn};

use super::{
    FatalError, HandlerResult, LogonState, SessionEngine, logout::unexpected_reset_logout_text,
};
use crate::{
    application::{InputError, SessionEndReason, SessionHandler, ValidationError},
    messages_storage::MessagesStorage,
};

const TAG_SENDER_COMP_ID: TagNum = 49;
const TAG_TARGET_COMP_ID: TagNum = 56;

/// Sequence-check and reset-mode flags for header validation.
#[derive(Clone, Copy, Debug)]
pub(super) struct HeaderCheck {
    pub(super) too_high: bool,
    pub(super) too_low: bool,
    pub(super) reset_pending: bool,
}

impl HeaderCheck {
    /// Skip both sequence-number checks (e.g. SequenceReset-Reset or Logout
    /// during an unconfirmed reset).
    pub(super) const NO_SEQ: Self = Self {
        too_high: false,
        too_low: false,
        reset_pending: false,
    };
    /// Enforce both too-high and too-low sequence checks outside a reset.
    pub(super) const STRICT: Self = Self {
        too_high: true,
        too_low: true,
        reset_pending: false,
    };
}

/// Deliver a validation refusal to the handler when a complete decoded
/// message is present.
pub(super) fn notify_validation_error<M: SessionMessage, H: SessionHandler<M>>(
    notify: Option<(&M, &mut H)>,
    error: &ValidationError,
) {
    if let Some((msg, handler)) = notify {
        handler.on_input_error(InputError::Validation { msg, error });
    }
}

/// Failure of header verification.
///
/// Pure observation - no message ownership, no state mutation. Each
/// variant is a specific check that did not pass; the downstream policy
/// (silent ignore, recovery, reject, disconnect) is the caller's
/// concern via [`SessionEngine::validate`].
#[derive(Debug)]
pub(super) enum VerifyError {
    /// Sequence number too high - caller enqueues the message and sends
    /// ResendRequest.
    TooHigh,
    /// Duplicate (PossDupFlag=Y, seq < expected). Silently ignored
    /// downstream - but still a failed seq-num check at this layer.
    Duplicate,
    /// Reject the message (CompID mismatch, SendingTime invalid, etc.).
    Reject {
        error: ValidationError,
        text: Cow<'static, FixStr>,
    },
    /// Sequence number too low without PossDupFlag - caller sends Logout
    /// carrying `text` and disconnects.
    TooLow { text: Cow<'static, FixStr> },
    /// The persisted incoming counter has reached the implementation limit.
    SeqNumExhausted,
    /// Message not allowed in current logon state - caller disconnects.
    InvalidLogonState,
    /// Traffic other than the acknowledgement or refusal during a reset.
    UnexpectedMessageDuringReset { msg_type: MsgTypeField },
}

impl<M: SessionMessage> SessionEngine<M> {
    /// Verify an incoming message's header fields.
    ///
    /// Checks (in order): logon state, CompID, sequence numbers and
    /// duplicate metadata, SendingTime accuracy. Pure observation: returns
    /// `Result<(), VerifyError>`; queueing the message and sending
    /// ResendRequest/Reject/Logout are the caller's responsibility
    /// (via [`SessionEngine::validate`]).
    ///
    /// `reset_pending` is set by [`Self::validate_logon`] when the incoming
    /// Logon carries `ResetSeqNumFlag=Y` - it bypasses the seq-num
    /// checks (the peer is legitimately renumbering) and tells
    /// [`Self::check_logon_state`] to permit a re-Logon while
    /// established. All other callers pass `false`.
    pub(super) fn verify_header(
        &self,
        header: &HeaderBase<'_>,
        msg_type: MsgTypeField,
        storage: &impl MessagesStorage,
        check: HeaderCheck,
    ) -> Result<(), VerifyError> {
        let sending_time = header.sending_time;
        let msg_seq_num = header.msg_seq_num;

        // 1. Logon state check
        self.check_logon_state(msg_type, check.reset_pending)?;

        // 2. CompID validation
        self.check_comp_id(&header.sender_comp_id, &header.target_comp_id)?;

        let next_target = storage.next_target_msg_seq_num().get();

        // An authorized reset Logon may start new numbering. Ordinary input,
        // including SequenceReset, cannot resume an exhausted direction.
        if !check.reset_pending && next_target == SeqNum::MAX {
            return Err(VerifyError::SeqNumExhausted);
        }

        // 3. Sequence number too high
        if check.too_high && !check.reset_pending && msg_seq_num > next_target {
            warn!("Target MsgSeqNum too high, expected {next_target}, got {msg_seq_num}");
            return Err(VerifyError::TooHigh);
        }

        // 4. PossDupFlag / OrigSendingTime
        Self::check_poss_dup(header, msg_type)?;

        // 5. Sequence number too low
        if check.too_low && !check.reset_pending {
            Self::check_seq_num_too_low(header, next_target)?;
        }

        // 6. SendingTime accuracy
        self.check_sending_time(sending_time)?;

        Ok(())
    }

    /// Validate the `OrigSendingTime(122)` that must accompany
    /// `PossDupFlag(43)=Y`: present (Test Cases §4.5.1 Scenario 2(g),
    /// `SessionRejectReason(373)=1`) and not after `SendingTime(52)`
    /// (Scenario 2(f), `373=10`). `SequenceReset<4>` is exempt - a gap fill
    /// carries `43=Y` without an original send to name.
    //
    // Ordered between the too-high and too-low checks in `verify_header`,
    // and that placement is the point of the function existing:
    //
    // - After too-high, because a PossDup message that opens a gap has to
    //   draw a ResendRequest. Rejecting it would leave the gap unrecovered,
    //   and the Reject would not even advance NextNumIn - the message is not
    //   in sequence. It is revalidated in sequence when the queue drains.
    // - Before too-low, so the duplicate path of Scenario 2(e) still decides
    //   on an OrigSendingTime that has been checked.
    //
    // Neither scenario qualifies the sequence number (2(f) says "MsgSeqNum
    // as expected", 2(g) says nothing at all), which is why this cannot stay
    // inside the too-low branch: a PossDup message in sequence never
    // reached it.
    fn check_poss_dup(header: &HeaderBase<'_>, msg_type: MsgTypeField) -> Result<(), VerifyError> {
        if !header.poss_dup_flag.unwrap_or(false) || msg_type == MsgTypeBase::SequenceReset {
            return Ok(());
        }
        let Some(orig_sending_time) = header.orig_sending_time else {
            warn!("PossDupFlag<43>=Y without OrigSendingTime<122>");
            return Err(VerifyError::Reject {
                error: ValidationError::MissingOrigSendingTime,
                text: Cow::Borrowed(fix_str!("Required tag missing: OrigSendingTime(122)")),
            });
        };
        if orig_sending_time.timestamp() > header.sending_time.timestamp() {
            error!("OrigSendingTime<122> after SendingTime<52>");
            return Err(VerifyError::Reject {
                error: ValidationError::OrigSendingTimeAfterSendingTime,
                text: Cow::Borrowed(fix_str!("OrigSendingTime(122) after SendingTime(52)")),
            });
        }
        Ok(())
    }

    /// Check for a sequence number below `next_target`.
    /// A message marked `PossDupFlag(43)=Y` is a legitimate
    /// retransmission and yields [`VerifyError::Duplicate`]; anything else is
    /// [`VerifyError::TooLow`]. Its `OrigSendingTime(122)` was already judged
    /// by [`Self::check_poss_dup`].
    pub(super) fn check_seq_num_too_low(
        header: &HeaderBase<'_>,
        next_target: SeqNum,
    ) -> Result<(), VerifyError> {
        let msg_seq_num = header.msg_seq_num;
        if msg_seq_num >= next_target {
            return Ok(());
        }
        if header.poss_dup_flag.unwrap_or(false) {
            warn!("Target too low (duplicate)");
            return Err(VerifyError::Duplicate);
        }
        error!(next_target, "Target MsgSeqNum too low, got {msg_seq_num}");
        let text = format!("MsgSeqNum too low, expected {next_target}, got {msg_seq_num}");
        Err(VerifyError::TooLow {
            text: Cow::Owned(FixString::from_ascii_lossy(text.into_bytes())),
        })
    }

    /// Check if the message type is allowed in the current logon state.
    ///
    /// `reset_pending` is forwarded from [`Self::verify_header`] - true
    /// only when [`Self::validate_logon`] is processing a Logon with
    /// `ResetSeqNumFlag=Y`. It permits a re-Logon over an already
    /// established session.
    fn check_logon_state(
        &self,
        msg_type: MsgTypeField,
        reset_pending: bool,
    ) -> Result<(), VerifyError> {
        if self.state.local_reset_unconfirmed
            && self.state.logon_state == LogonState::ResetSent
            && msg_type != MsgTypeBase::Logon
            && msg_type != MsgTypeBase::Logout
        {
            return Err(VerifyError::UnexpectedMessageDuringReset { msg_type });
        }
        // No message type is exempt from the pre-logon gate below. In
        // particular SequenceReset<4> is not: processing it "without regard
        // to its MsgSeqNum(34)" (Test Cases Scenario 11; FIX Session Layer
        // §4.8.8, Transport §4.5) suspends the *sequence* check, never the
        // first-message rule. Letting it through in Idle would let an
        // unauthenticated peer drive `set_next_target_msg_seq_num` on a
        // persisted store.
        let allowed = match self.state.logon_state {
            // Pre-logon: only the initial Logon is permitted. FIX Session
            // Layer §4.3.1: "If the acceptor receives anything other than
            // a valid Logon(35=A) request message, an error should be
            // logged and the transport layer connection terminated
            // without Logout(35=5) processing." (Test Cases §4.4.2
            // Scenario 2S.) `InvalidLogonState` is that silent
            // disconnect.
            LogonState::Idle => msg_type == MsgTypeBase::Logon,
            // Awaiting peer's Logon acknowledgement: only Logon and Logout are
            // permitted before Established. On initial Logon (`LogonSent`),
            // Test Cases §4.3.1 Scenario 1B(e) puts non-Logon traffic on the
            // disconnect path (Reject and Logout are optional there, so
            // disconnecting silently conforms). On a running reset
            // (`ResetSent`, either role per §4.4.2), non-Logon/non-Logout
            // traffic while `local_reset_unconfirmed` is already intercepted
            // above with `UnexpectedMessageDuringReset` (sending Logout).
            LogonState::LogonSent | LogonState::ResetSent => {
                msg_type == MsgTypeBase::Logon || msg_type == MsgTypeBase::Logout
            }
            // Established: anything except a spurious second Logon without
            // ResetSeqNumFlag=Y. A crossing reset Logon(141=Y) while a local
            // reset barrier is pending is refused by `check_peer_reset` with
            // Logout.
            LogonState::Established => msg_type != MsgTypeBase::Logon || reset_pending,
            // Logout in flight: keep accepting messages already on the wire -
            // heartbeats, app messages, the peer's Logout response, and any
            // ResendRequest or resend response expected before disconnect
            // (FIX Session Layer §4.10 row 16, §4.10.2). A Logon is never
            // admitted: §4.10.2 leaves Logout Pending only through resend
            // handling or disconnect, never back into an active session.
            LogonState::LogoutSent { .. } => msg_type != MsgTypeBase::Logon,
            // The exchange is complete once our acknowledgement is out
            // (FIX Session Layer §4.6); the IO loop reads nothing more, so
            // this arm only keeps the match total.
            LogonState::LogoutAcknowledged { .. } => false,
        };
        if allowed {
            Ok(())
        } else {
            warn!(
                state = ?self.state.logon_state,
                reset_pending,
                "Not allowed: Invalid session state",
            );
            Err(VerifyError::InvalidLogonState)
        }
    }

    /// [`Self::check_logon_state`] for a message that failed to decode, where
    /// the MsgType may not have been recovered at all.
    ///
    /// An unresolvable MsgType cannot be the `Logon<A>` the pre-logon states
    /// require, so it fails the gate there and passes once established.
    pub(super) fn check_failed_decode_logon_state(
        &self,
        msg_type: Option<MsgTypeField>,
    ) -> Result<(), VerifyError> {
        match msg_type {
            Some(msg_type) => self.check_logon_state(msg_type, false),
            None if matches!(
                self.state.logon_state,
                LogonState::Idle
                    | LogonState::LogonSent
                    | LogonState::ResetSent
                    | LogonState::LogoutAcknowledged { .. }
            ) =>
            {
                Err(VerifyError::InvalidLogonState)
            }
            None => Ok(()),
        }
    }

    /// Check SendingTime accuracy against max_latency.
    fn check_sending_time(&self, sending_time: UtcTimestamp) -> Result<(), VerifyError> {
        let Some(max_latency) = self.session_settings.max_latency else {
            return Ok(());
        };
        // If max_latency is too large for chrono::Duration, treat it as
        // "no limit" - skip the check rather than panicking.
        let Ok(threshold) = chrono::Duration::from_std(max_latency) else {
            return Ok(());
        };

        let now = Utc::now();
        let sending_timestamp = sending_time.timestamp();
        let abs_time_diff = (now - sending_timestamp).abs();
        if abs_time_diff > threshold {
            warn!(
                ?abs_time_diff,
                ?max_latency,
                "SendingTime<52> verification failed"
            );
            Err(VerifyError::Reject {
                error: ValidationError::SendingTimeAccuracy { max_latency },
                text: Cow::Borrowed(fix_str!("SendingTime accuracy problem")),
            })
        } else {
            Ok(())
        }
    }

    /// Validate SenderCompID and TargetCompID against the session identity.
    fn check_comp_id(
        &self,
        sender_comp_id: &FixStr,
        target_comp_id: &FixStr,
    ) -> Result<(), VerifyError> {
        if !self.session_settings.check_comp_id {
            return Ok(());
        }
        if self.session_id.sender_comp_id() != target_comp_id {
            Err(VerifyError::Reject {
                error: ValidationError::CompIdMismatch {
                    tag: TAG_TARGET_COMP_ID,
                    expected: self.session_id.sender_comp_id().to_owned(),
                },
                text: Cow::Borrowed(fix_str!("TargetCompID does not match")),
            })
        } else if self.session_id.target_comp_id() != sender_comp_id {
            Err(VerifyError::Reject {
                error: ValidationError::CompIdMismatch {
                    tag: TAG_SENDER_COMP_ID,
                    expected: self.session_id.target_comp_id().to_owned(),
                },
                text: Cow::Borrowed(fix_str!("SenderCompID does not match")),
            })
        } else {
            Ok(())
        }
    }

    /// Emit a session-level `Reject<3>` when `error` maps to a reject reason.
    pub(super) fn reject_validation(
        &mut self,
        msg_type: MsgTypeField,
        seq_num: SeqNum,
        error: &ValidationError,
        text: Cow<'static, FixStr>,
    ) {
        if let Some(reason) = error.reject_reason() {
            self.send_reject(
                Some(Cow::Owned(msg_type.as_fix_str().to_owned())),
                seq_num,
                reason,
                error.tag(),
                Some(text),
            );
        }
    }

    /// Emit any `Reject<3>` for `error`, stage a farewell `Logout<5>` with the
    /// same diagnostic text, and return a disconnect outcome.
    pub(super) fn refuse_with_logout(
        &mut self,
        msg_type: MsgTypeField,
        seq_num: SeqNum,
        error: &ValidationError,
        text: Cow<'static, FixStr>,
        session_status: Option<SessionStatusField>,
        reason: SessionEndReason,
    ) -> HandlerResult {
        // Preserve the original diagnostic on both replies
        // (Test Cases Scenarios 1S(d), 2(k), and 2(o)).
        self.reject_validation(msg_type, seq_num, error, text.clone());
        self.push_logout(session_status, Some(text));
        HandlerResult::Disconnect(reason)
    }

    /// Check the header, notify `notify` (when a complete message is present)
    /// and apply any protocol refusal synchronously. Returns `Ok(None)` when
    /// message-specific validation can continue.
    pub(super) fn validate<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        header: &HeaderBase<'_>,
        msg_type: MsgTypeField,
        storage: &mut S,
        notify: Option<(&M, &mut H)>,
        check: HeaderCheck,
    ) -> Result<Option<HandlerResult>, FatalError> {
        let Some(error) = self.verify_header(header, msg_type, storage, check).err() else {
            return Ok(None);
        };

        Ok(Some(match error {
            VerifyError::TooHigh => HandlerResult::Enqueue,

            VerifyError::Duplicate => HandlerResult::Handled,

            VerifyError::SeqNumExhausted => {
                self.end_session_if_target_numbering_exhausted(storage);
                HandlerResult::Handled
            }

            VerifyError::Reject { error, text } => {
                notify_validation_error(notify, &error);
                self.consume_seq_num(msg_type, header.msg_seq_num, storage)?;
                let disconnect = match &error {
                    ValidationError::CompIdMismatch { .. } => Some(SessionEndReason::InvalidCompId),
                    ValidationError::SendingTimeAccuracy { .. } => {
                        Some(SessionEndReason::SendingTimeAccuracyProblem)
                    }
                    ValidationError::OrigSendingTimeAfterSendingTime => {
                        Some(SessionEndReason::InvalidOrigSendingTime)
                    }
                    // Rejecting the reset ACK number cannot leave it waiting for reuse.
                    ValidationError::MissingOrigSendingTime => self
                        .state
                        .local_reset_unconfirmed
                        .then_some(SessionEndReason::InvalidLogonState),
                    _ => None,
                };
                if let Some(reason) = disconnect {
                    self.refuse_with_logout(
                        msg_type,
                        header.msg_seq_num,
                        &error,
                        text,
                        None,
                        reason,
                    )
                } else {
                    self.reject_validation(msg_type, header.msg_seq_num, &error, text);
                    HandlerResult::Handled
                }
            }

            VerifyError::TooLow { text } => {
                let error = ValidationError::MsgSeqNumTooLow {
                    expected: storage.next_target_msg_seq_num().get(),
                };
                notify_validation_error(notify, &error);
                self.refuse_with_logout(
                    msg_type,
                    header.msg_seq_num,
                    &error,
                    text,
                    Some(SessionStatusBase::ReceivedMsgSeqNumTooLow.into()),
                    SessionEndReason::MsgSeqNumTooLow,
                )
            }

            VerifyError::InvalidLogonState => {
                notify_validation_error(notify, &ValidationError::UnexpectedMessage);
                HandlerResult::Disconnect(SessionEndReason::InvalidLogonState)
            }

            VerifyError::UnexpectedMessageDuringReset { msg_type: actual } => {
                let error = ValidationError::UnexpectedMessage;
                notify_validation_error(notify, &error);
                self.refuse_with_logout(
                    msg_type,
                    header.msg_seq_num,
                    &error,
                    Cow::Owned(unexpected_reset_logout_text(actual)),
                    None,
                    SessionEndReason::InvalidLogonState,
                )
            }
        }))
    }

    /// Validate the header and NewSeqNo before delivering a SequenceReset.
    /// A Reset ignores its own MsgSeqNum; a GapFill follows normal ordering.
    pub(super) fn validate_sequence_reset<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        sequence_reset: SequenceResetBase,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        let gap_fill_flag = sequence_reset.gap_fill_flag.unwrap_or(false);
        const MSG_TYPE: MsgTypeField = MsgTypeBase::SequenceReset.raw_value();
        let check = if gap_fill_flag {
            HeaderCheck::STRICT
        } else {
            HeaderCheck::NO_SEQ
        };
        if let Some(result) =
            self.validate(header, MSG_TYPE, storage, Some((msg, handler)), check)?
        {
            return Ok(Some(result));
        }

        // A GapFill reaches this check in sequence. Equality is invalid
        // there (Test Cases Scenario 10(e)), but a Reset with the same
        // NewSeqNo is accepted (Scenario 11(b)). Neither refusal consumes
        // an incoming number (Scenario 11(c)).
        let new_seq_no = sequence_reset.new_seq_no;
        let next_target = storage.next_target_msg_seq_num().get();
        if new_seq_no < next_target || (gap_fill_flag && new_seq_no == next_target) {
            let error = ValidationError::InvalidNewSeqNo {
                expected: next_target,
            };
            notify_validation_error(Some((msg, handler)), &error);
            self.reject_validation(
                MSG_TYPE,
                header.msg_seq_num,
                &error,
                Cow::Borrowed(fix_str!(
                    "ValueIsIncorrect (tag=36) - attempt to lower sequence number"
                )),
            );
            return Ok(Some(HandlerResult::Handled));
        }

        Ok(None)
    }

    /// Validate the header and requested range before delivering a ResendRequest.
    /// A valid request's too-high MsgSeqNum is handled after application acceptance.
    pub(super) fn validate_resend_request<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        resend_request: ResendRequestBase,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        const MSG_TYPE: MsgTypeField = MsgTypeBase::ResendRequest.raw_value();
        if let Some(result) = self.validate(
            header,
            MSG_TYPE,
            storage,
            Some((msg, handler)),
            HeaderCheck {
                too_high: false,
                too_low: true,
                reset_pending: false,
            },
        )? {
            return Ok(Some(result));
        }

        let begin_seq_no = resend_request.begin_seq_no;
        let end_seq_no = resend_request.end_seq_no;
        // BeginSeqNo starts at 1; EndSeqNo=0 means infinity (Session Layer
        // Sections 4.1, 4.8.2). An invalid range draws Reject 373=5
        // (Test Cases Scenario 14(e)), even when its MsgSeqNum is too high:
        // a queued ResendRequest is not processed again after gap recovery.
        if begin_seq_no == 0 || (end_seq_no != 0 && begin_seq_no > end_seq_no) {
            let error = ValidationError::InvalidResendRange;
            notify_validation_error(Some((msg, handler)), &error);
            let text = Cow::Owned(FixString::from_ascii_lossy(
                format!(
                    "ValueIsIncorrect (tag=7) - invalid resend range {begin_seq_no}..{end_seq_no}"
                )
                .into_bytes(),
            ));
            let too_high = header.msg_seq_num > storage.next_target_msg_seq_num().get();
            if !too_high {
                self.consume_seq_num(MSG_TYPE, header.msg_seq_num, storage)?;
            }
            self.reject_validation(MSG_TYPE, header.msg_seq_num, &error, text);
            return Ok(Some(if too_high {
                HandlerResult::Enqueue
            } else {
                HandlerResult::Handled
            }));
        }

        Ok(None)
    }
}
