//! Inbound message validation and the session's response to failures.
//!
//! All inbound traffic - decoded messages from [`SessionEngine::on_input`],
//! deferred messages drained by [`SessionEngine::next_queued_message`], and
//! recoverable body/trailer decode errors in
//! [`SessionEngine::on_deserialize_error`] - flows through one linear
//! precedence pipeline:
//! 1. Framing / Envelope (`Garbled`, `MsgSeqNumMissing`, `BeginStringMismatch`)
//! 2. Session-state gate (`LogonState` x `MsgType` x `ResetSeqNumFlag`)
//! 3. `CompID` (`49` / `56`)
//! 4. Sequence ceiling, `TooHigh`, `PossDupFlag`/`OrigSendingTime`, `TooLow`
//!    (governed by [`SeqPolicy`], FIX Session Layer §4.8.8 Table 3)
//! 5. `SendingTime(52)` accuracy
//! 6. Body / Admin semantics (or body-level decode `Reject<3>`)
//! 7. Application callback handoff or synchronous refusal tail

use std::borrow::Cow;

use chrono::Utc;
use easyfix_core::{
    base_messages::{
        AdminBase, HeaderBase, MsgTypeBase, ResendRequestBase, SequenceResetBase, SessionStatusBase,
    },
    basic_types::{
        FixStr, FixString, MsgTypeField, SeqNum, SessionStatusField, TagNum, UtcTimestamp,
    },
    fix_str,
    message::SessionMessage,
};
use tracing::{error, warn};

use super::{
    ClosingMode, FatalError, HandlerResult, LogonState, SessionEngine,
    logout::unexpected_reset_logout_text,
};
use crate::{
    application::{InputError, SessionEndReason, SessionHandler, ValidationError},
    messages_storage::MessagesStorage,
};

const TAG_SENDER_COMP_ID: TagNum = 49;
const TAG_TARGET_COMP_ID: TagNum = 56;

/// Envelope and classification inputs for Stages 2-5 of inbound validation,
/// constructed identically from a decoded message or a recoverable decode error.
pub(super) struct InboundEnvelope<'a> {
    /// Raw `MsgType(35)` text when parsed from the wire, even if unknown to the
    /// dictionary (e.g. `"ZZ"`). `None` only when tag 35 itself failed string
    /// parsing.
    pub(super) raw_msg_type: Option<&'a FixStr>,
    /// Compact 1-2 byte `MsgType(35)` when `raw_msg_type` is valid ASCII
    /// alphanumeric of length `1..=2`.
    pub(super) msg_type: Option<MsgTypeField>,
    /// Parsed `HeaderBase` when both `msg_type` and the standard header parsed.
    pub(super) header: Option<&'a HeaderBase<'a>>,
    /// Decoded `Logon` carrying `ResetSeqNumFlag(141)=Y`. Always `false` on
    /// decode errors, where the body did not parse.
    pub(super) reset_seq_num_flag: bool,
    /// Decoded `SequenceReset` `GapFillFlag(123)`, or `None` when absent or
    /// when the body failed to decode.
    pub(super) gap_fill_flag: Option<bool>,
}

impl<'a> InboundEnvelope<'a> {
    pub(super) fn from_decoded(
        msg_type: MsgTypeField,
        header: &'a HeaderBase<'a>,
        admin: Option<&AdminBase<'_>>,
    ) -> Self {
        Self {
            raw_msg_type: None,
            msg_type: Some(msg_type),
            header: Some(header),
            reset_seq_num_flag: matches!(
                admin,
                Some(AdminBase::Logon(lg)) if lg.reset_seq_num_flag == Some(true)
            ),
            gap_fill_flag: match admin {
                Some(AdminBase::SequenceReset(sr)) => sr.gap_fill_flag,
                _ => None,
            },
        }
    }

    pub(super) fn from_reject_error(
        raw_msg_type: Option<&'a FixStr>,
        header: Option<&'a HeaderBase<'a>>,
    ) -> Self {
        let msg_type = raw_msg_type.and_then(|mt| MsgTypeField::from_bytes(mt.as_bytes()).ok());
        Self {
            raw_msg_type,
            msg_type,
            header: msg_type.and(header),
            reset_seq_num_flag: false,
            gap_fill_flag: None,
        }
    }

    fn display_msg_type(&self) -> Option<&FixStr> {
        self.raw_msg_type
            .or_else(|| self.msg_type.as_ref().map(MsgTypeField::as_fix_str))
    }
}

/// Declarative header and sequence-number validation policy per message type
/// and reset state (FIX Session Layer §4.8.8 Table 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeqPolicy {
    /// `Logout` outside an unconfirmed local reset when `!verify_logout`: skip
    /// Stages 3-5 (`CompID`, sequence/PossDup, and `SendingTime`).
    BypassHeader,
    /// Decoded `Logon` with `ResetSeqNumFlag(141)=Y` outside an unconfirmed
    /// local reset: validate `CompID`, `PossDup`/`122`, and `SendingTime`; skip
    /// `SeqNum::MAX`, `TooHigh`, and `TooLow` so Stage 6 distinguishes
    /// retransmitted resets from fresh `34=1` resets.
    PeerReset,
    /// `Logon` while `local_reset_unconfirmed`: validate `CompID`,
    /// `PossDup`/`122`, and `SendingTime`; skip `SeqNum::MAX`, `TooHigh`, and
    /// `TooLow` so Stage 6 checks `!poss_dup && 141=Y && 34=1`.
    LocalResetAck,
    /// `SequenceReset` without `GapFillFlag(123)=Y` (Reset mode or unparsed
    /// body) and `Logout` during `local_reset_unconfirmed`: validate `CompID`,
    /// `SeqNum::MAX`, `PossDup`/`122`, and `SendingTime`; skip `TooHigh` and
    /// `TooLow`.
    IgnoreSeq,
    /// `Reject`, `ResendRequest`, and non-reset `Logon`: validate `CompID`,
    /// `SeqNum::MAX`, `PossDup`/`122`, `TooLow`, and `SendingTime`; skip Stage
    /// 4 `TooHigh` (`Reject` never triggers resend; `Logon` and `ResendRequest`
    /// enqueue `QueuedEntry::AlreadyProcessed` on a gap).
    SkipTooHigh,
    /// `Heartbeat`, `TestRequest`, `SequenceReset-GapFill` (`123=Y`), verified
    /// `Logout`, and all application messages: enforce every header and
    /// sequence check.
    Strict,
}

impl SeqPolicy {
    fn checks_ceiling(self) -> bool {
        !matches!(
            self,
            Self::BypassHeader | Self::PeerReset | Self::LocalResetAck
        )
    }

    fn checks_too_high(self) -> bool {
        matches!(self, Self::Strict)
    }

    fn checks_too_low(self) -> bool {
        matches!(self, Self::SkipTooHigh | Self::Strict)
    }
}

/// Failure observed in Stages 3-5 of inbound header validation.
#[derive(Debug)]
enum VerifyError {
    /// Sequence number too high - enqueue or request resend through failed seq.
    TooHigh,
    /// Duplicate (`PossDupFlag=Y`, `seq < expected`) - silently ignored.
    Duplicate,
    /// Reject the message (`CompID` mismatch, `OrigSendingTime`, `SendingTime`).
    Reject {
        error: ValidationError,
        text: Cow<'static, FixStr>,
    },
    /// Sequence number too low without `PossDupFlag` - send `Logout` and disconnect.
    TooLow { text: Cow<'static, FixStr> },
    /// The persisted incoming counter has reached the implementation limit.
    SeqNumExhausted,
}

/// Session-level outcome after a Stage 2-6 validation refusal.
pub(super) enum RefusalEnd {
    /// Keep the session open (`Handled` or `EnqueueProcessed`).
    Continue(HandlerResult),
    /// Disconnect silently without sending `Logout<5>`.
    SilentDisconnect(SessionEndReason),
    /// Stage `Logout<5>` with the refusal text and disconnect.
    Logout {
        session_status: Option<SessionStatusField>,
        reason: SessionEndReason,
    },
}

/// Complete specification of a Stage 2-6 validation refusal applied by
/// [`SessionEngine::refuse_validation`].
pub(super) struct ValidationRefusal {
    pub(super) target: Option<(MsgTypeField, SeqNum)>,
    pub(super) error: ValidationError,
    pub(super) text: Option<Cow<'static, FixStr>>,
    pub(super) consume_seq: bool,
    pub(super) end: RefusalEnd,
}

impl ValidationRefusal {
    /// Refusal for an invalid `Logon<A>`: optional `Reject<3>` (if `error`
    /// defines one), `Logout<5>`, and disconnect with `InvalidLogonState`.
    pub(super) fn logon(
        seq_num: SeqNum,
        error: ValidationError,
        text: Cow<'static, FixStr>,
        session_status: Option<SessionStatusField>,
        consume_seq: bool,
    ) -> Self {
        Self {
            target: Some((MsgTypeBase::Logon.into(), seq_num)),
            error,
            text: Some(text),
            consume_seq,
            end: RefusalEnd::Logout {
                session_status,
                reason: SessionEndReason::InvalidLogonState,
            },
        }
    }
}

impl<M: SessionMessage> SessionEngine<M> {
    fn is_opening_logon(&self, msg_type: MsgTypeField) -> bool {
        msg_type == MsgTypeBase::Logon
            && matches!(
                self.state.logon_state,
                LogonState::Idle | LogonState::LogonSent
            )
    }

    /// Whether a refusal on `msg_type` must escalate to `Logout<5>` and
    /// disconnect: any rejection during an unconfirmed local reset, or an
    /// invalid opening `Logon<A>` before establishment (Test Cases Scenarios
    /// 1S(d), 1B(d)).
    pub(super) fn escalates_refusal_to_logout(&self, msg_type: Option<MsgTypeField>) -> bool {
        self.state.local_reset_unconfirmed
            || msg_type.is_some_and(|msg_type| self.is_opening_logon(msg_type))
    }

    /// Select the header and sequence-number validation policy for `msg_type`
    /// (FIX Session Layer §4.8.8 Table 3).
    fn seq_policy(
        &self,
        msg_type: MsgTypeField,
        reset_seq_num_flag: bool,
        gap_fill_flag: Option<bool>,
    ) -> SeqPolicy {
        match MsgTypeBase::from_field(msg_type) {
            Some(MsgTypeBase::Logout) if self.state.local_reset_unconfirmed => SeqPolicy::IgnoreSeq,
            Some(MsgTypeBase::Logout) if !self.session_settings.verify_logout => {
                SeqPolicy::BypassHeader
            }
            Some(MsgTypeBase::Logout) if !self.was_established() => SeqPolicy::SkipTooHigh,
            Some(MsgTypeBase::Logout) => SeqPolicy::Strict,
            Some(MsgTypeBase::Logon) if self.state.local_reset_unconfirmed => {
                SeqPolicy::LocalResetAck
            }
            Some(MsgTypeBase::Logon) if reset_seq_num_flag => SeqPolicy::PeerReset,
            Some(MsgTypeBase::Logon) => SeqPolicy::SkipTooHigh,
            Some(MsgTypeBase::SequenceReset) if gap_fill_flag == Some(true) => SeqPolicy::Strict,
            Some(MsgTypeBase::SequenceReset) => SeqPolicy::IgnoreSeq,
            Some(MsgTypeBase::Reject | MsgTypeBase::ResendRequest) => SeqPolicy::SkipTooHigh,
            Some(MsgTypeBase::Heartbeat | MsgTypeBase::TestRequest) | None => SeqPolicy::Strict,
        }
    }

    /// Pure verification across Stages 3-5 (`CompID` -> `SeqPolicy`/`PossDup`
    /// -> `SendingTime`).
    fn verify_header(
        &self,
        msg_type: MsgTypeField,
        header: &HeaderBase<'_>,
        reset_seq_num_flag: bool,
        gap_fill_flag: Option<bool>,
        storage: &impl MessagesStorage,
    ) -> Result<(), VerifyError> {
        let policy = self.seq_policy(msg_type, reset_seq_num_flag, gap_fill_flag);
        if policy == SeqPolicy::BypassHeader {
            return Ok(());
        }

        // Stage 3: CompID validation (49 / 56).
        self.check_comp_id(&header.sender_comp_id, &header.target_comp_id)?;

        // Stage 4: Sequence ceiling, TooHigh, PossDup/OrigSendingTime, TooLow.
        let next_target = storage.next_target_msg_seq_num().get();
        // An authorized reset Logon may start new numbering; ordinary input,
        // including SequenceReset, cannot resume an exhausted direction.
        if policy.checks_ceiling() && next_target == SeqNum::MAX {
            return Err(VerifyError::SeqNumExhausted);
        }
        if policy.checks_too_high() && header.msg_seq_num > next_target {
            warn!(
                "Target MsgSeqNum too high, expected {next_target}, got {}",
                header.msg_seq_num
            );
            return Err(VerifyError::TooHigh);
        }
        Self::check_poss_dup(header, msg_type)?;
        if policy.checks_too_low() {
            self.check_seq_num_too_low(msg_type, header, next_target)?;
        }

        // Stage 5: SendingTime(52) accuracy.
        self.check_sending_time(header.sending_time)
    }

    /// Stage 2: Check if the message type is allowed in the current logon state.
    fn check_session_state(&self, env: &InboundEnvelope<'_>) -> Option<ValidationRefusal> {
        let admin_type = env.msg_type.and_then(MsgTypeBase::from_field);

        // Unconditional priority in ResetSent ahead of InvalidMsgType: any
        // traffic other than Logon(A) or Logout(5) ends the reset with Logout.
        if self.state.local_reset_unconfirmed
            && self.state.logon_state == LogonState::ResetSent
            && !matches!(admin_type, Some(MsgTypeBase::Logon | MsgTypeBase::Logout))
        {
            return Some(ValidationRefusal {
                target: None,
                error: ValidationError::UnexpectedMessage,
                text: Some(unexpected_reset_logout_text(env.display_msg_type())),
                consume_seq: false,
                end: RefusalEnd::Logout {
                    session_status: None,
                    reason: SessionEndReason::InvalidLogonState,
                },
            });
        }

        // Pre-logon gate applies to every message type, including
        // SequenceReset<4> (Test Cases Scenario 11 suspends only sequence
        // checking, not the first-message rule of §4.3.1 / Scenario 2S).
        let allowed = match &self.state.logon_state {
            LogonState::Idle => admin_type == Some(MsgTypeBase::Logon),
            LogonState::LogonSent | LogonState::ResetSent => {
                matches!(admin_type, Some(MsgTypeBase::Logon | MsgTypeBase::Logout))
            }
            LogonState::LogonAccepted { .. } | LogonState::Established => {
                admin_type != Some(MsgTypeBase::Logon) || env.reset_seq_num_flag
            }
            LogonState::LogoutSent { .. } => {
                if self.was_established() {
                    admin_type != Some(MsgTypeBase::Logon)
                } else {
                    admin_type == Some(MsgTypeBase::Logout)
                }
            }
            LogonState::LogoutAcknowledged { .. } => false,
        };
        if allowed {
            None
        } else {
            warn!(
                state = ?self.state.logon_state,
                reset_seq_num_flag = env.reset_seq_num_flag,
                "Not allowed: Invalid session state",
            );
            Some(ValidationRefusal {
                target: None,
                error: ValidationError::UnexpectedMessage,
                text: None,
                consume_seq: false,
                end: RefusalEnd::SilentDisconnect(SessionEndReason::InvalidLogonState),
            })
        }
    }

    /// Validate `OrigSendingTime(122)` accompanying `PossDupFlag(43)=Y`:
    /// present (Test Cases §4.5.1 Scenario 2(g), `373=1`) and not after
    /// `SendingTime(52)` (Scenario 2(f), `373=10`). `SequenceReset<4>` is
    /// exempt.
    // Ordered after TooHigh (gap opens first) and before TooLow (Scenario 2(e)
    // only ignores duplicates after validating OrigSendingTime).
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
    ///
    /// An opening `Logon<A>` before establishment cannot be silently ignored as
    /// a duplicate (FIX Session Layer §4.3.11, §4.8.5): `MsgSeqNum(34)` below
    /// `next_target` ends the connection with `Logout` regardless of
    /// `PossDupFlag(43)`.
    fn check_seq_num_too_low(
        &self,
        msg_type: MsgTypeField,
        header: &HeaderBase<'_>,
        next_target: SeqNum,
    ) -> Result<(), VerifyError> {
        let seq_num = header.msg_seq_num;
        if seq_num >= next_target {
            return Ok(());
        }
        if header.poss_dup_flag.unwrap_or(false) && !self.is_opening_logon(msg_type) {
            warn!("Target too low (duplicate)");
            return Err(VerifyError::Duplicate);
        }
        error!(next_target, "Target MsgSeqNum too low, got {seq_num}");
        let text = format!("MsgSeqNum too low, expected {next_target}, got {seq_num}");
        Err(VerifyError::TooLow {
            text: Cow::Owned(FixString::from_ascii_lossy(text.into_bytes())),
        })
    }

    /// Check `SendingTime(52)` accuracy against `max_latency`.
    fn check_sending_time(&self, sending_time: UtcTimestamp) -> Result<(), VerifyError> {
        let Some(max_latency) = self.session_settings.max_latency else {
            return Ok(());
        };
        let Ok(threshold) = chrono::Duration::from_std(max_latency) else {
            return Ok(());
        };

        let now = Utc::now();
        let abs_time_diff = (now - sending_time.timestamp()).abs();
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

    /// Validate `SenderCompID(49)` and `TargetCompID(56)` against session identity.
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

    /// Apply a Stage 2-6 validation refusal in fixed order:
    /// `on_input_error` -> optional `consume_seq_num` -> optional `Reject<3>`
    /// -> optional `Logout<5>` + `Disconnect`.
    pub(super) fn refuse_validation<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: Option<&M>,
        refusal: ValidationRefusal,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<HandlerResult, FatalError> {
        if let Some(msg) = msg {
            handler.on_input_error(InputError::Validation {
                msg,
                error: &refusal.error,
            });
        }
        if refusal.consume_seq
            && let Some((msg_type, seq_num)) = refusal.target
        {
            self.consume_seq_num(msg_type, seq_num, storage)?;
        }
        // Preserve the original diagnostic on both replies when escalating
        // (Test Cases Scenarios 1S(d), 2(k), and 2(o)).
        if let (Some((msg_type, seq_num)), Some(reason)) =
            (refusal.target, refusal.error.reject_reason())
        {
            self.send_reject(
                Some(Cow::Owned(msg_type.as_fix_str().to_owned())),
                seq_num,
                reason,
                refusal.error.tag(),
                refusal.text.clone(),
            );
        }
        Ok(match refusal.end {
            RefusalEnd::Continue(result) => result,
            RefusalEnd::SilentDisconnect(reason) => {
                HandlerResult::Disconnect(reason, ClosingMode::Silent)
            }
            RefusalEnd::Logout {
                session_status,
                reason,
            } => {
                let can_drain_app = self.can_drain_app_before_logout();
                let staged_logout = self.push_logout(session_status, refusal.text);
                let mode = self.closing_mode_for_logout(can_drain_app, staged_logout);
                HandlerResult::Disconnect(reason, mode)
            }
        })
    }

    /// Run Stages 2-5 on `env`, notifying `handler` when `msg` is present and
    /// staging any synchronous refusal reply. Returns `Ok(None)` when Stage 6
    /// can proceed.
    pub(super) fn validate_envelope<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        env: &InboundEnvelope<'_>,
        storage: &mut S,
        msg: Option<&M>,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        // Stage 2: Session-state gate (`LogonState` x `MsgType` x `ResetSeqNumFlag`).
        if let Some(refusal) = self.check_session_state(env) {
            return self
                .refuse_validation(msg, refusal, storage, handler)
                .map(Some);
        }

        // Without a recovered header, Stages 3-5 cannot run; Stage 6 applies
        // the conservative header-less Reject handling.
        let (Some(msg_type), Some(header)) = (env.msg_type, env.header) else {
            return Ok(None);
        };

        let Some(error) = self
            .verify_header(
                msg_type,
                header,
                env.reset_seq_num_flag,
                env.gap_fill_flag,
                storage,
            )
            .err()
        else {
            return Ok(None);
        };

        let target = Some((msg_type, header.msg_seq_num));
        match error {
            VerifyError::TooHigh => Ok(Some(HandlerResult::EnqueueDeferred)),
            VerifyError::Duplicate => Ok(Some(HandlerResult::Handled)),
            VerifyError::SeqNumExhausted => {
                self.end_session_if_target_numbering_exhausted(storage);
                Ok(Some(HandlerResult::Handled))
            }
            VerifyError::Reject { error, text } => {
                let disconnect = match &error {
                    ValidationError::CompIdMismatch { .. } => Some(SessionEndReason::InvalidCompId),
                    ValidationError::SendingTimeAccuracy { .. } => {
                        Some(SessionEndReason::SendingTimeAccuracyProblem)
                    }
                    ValidationError::OrigSendingTimeAfterSendingTime => {
                        Some(SessionEndReason::InvalidOrigSendingTime)
                    }
                    ValidationError::MissingOrigSendingTime => self
                        .escalates_refusal_to_logout(Some(msg_type))
                        .then_some(SessionEndReason::InvalidLogonState),
                    _ => None,
                };
                let end = match disconnect {
                    Some(reason) => RefusalEnd::Logout {
                        session_status: None,
                        reason,
                    },
                    None => RefusalEnd::Continue(HandlerResult::Handled),
                };
                self.refuse_validation(
                    msg,
                    ValidationRefusal {
                        target,
                        error,
                        text: Some(text),
                        consume_seq: true,
                        end,
                    },
                    storage,
                    handler,
                )
                .map(Some)
            }
            VerifyError::TooLow { text } => self
                .refuse_validation(
                    msg,
                    ValidationRefusal {
                        target,
                        error: ValidationError::MsgSeqNumTooLow {
                            expected: storage.next_target_msg_seq_num().get(),
                        },
                        text: Some(text),
                        consume_seq: false,
                        end: RefusalEnd::Logout {
                            session_status: Some(SessionStatusBase::ReceivedMsgSeqNumTooLow.into()),
                            reason: SessionEndReason::MsgSeqNumTooLow,
                        },
                    },
                    storage,
                    handler,
                )
                .map(Some),
        }
    }

    /// Stage 6: Validate `NewSeqNo(36)` on a `SequenceReset<4>` after Stages
    /// 2-5 have passed.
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

        // GapFill equality is invalid (Scenario 10(e)); Reset equality is
        // accepted (Scenario 11(b)). Refusals never consume NextNumIn (11(c)).
        let new_seq_no = sequence_reset.new_seq_no;
        let next_target = storage.next_target_msg_seq_num().get();
        if new_seq_no < next_target || (gap_fill_flag && new_seq_no == next_target) {
            return self
                .refuse_validation(
                    Some(msg),
                    ValidationRefusal {
                        target: Some((MSG_TYPE, header.msg_seq_num)),
                        error: ValidationError::InvalidNewSeqNo {
                            expected: next_target,
                        },
                        text: Some(Cow::Borrowed(fix_str!(
                            "ValueIsIncorrect (tag=36) - attempt to lower sequence number"
                        ))),
                        consume_seq: false,
                        end: RefusalEnd::Continue(HandlerResult::Handled),
                    },
                    storage,
                    handler,
                )
                .map(Some);
        }

        Ok(None)
    }

    /// Stage 6: Validate requested range on a `ResendRequest<2>` after Stages
    /// 2-5 have passed.
    pub(super) fn validate_resend_request<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        resend_request: ResendRequestBase,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        const MSG_TYPE: MsgTypeField = MsgTypeBase::ResendRequest.raw_value();

        let begin_seq_no = resend_request.begin_seq_no;
        let end_seq_no = resend_request.end_seq_no;
        // BeginSeqNo >= 1; EndSeqNo=0 means infinity (§4.1, §4.8.2). Invalid
        // ranges draw Reject 373=5 (Scenario 14(e)), even when too high.
        if begin_seq_no == 0 || (end_seq_no != 0 && begin_seq_no > end_seq_no) {
            let too_high = header.msg_seq_num > storage.next_target_msg_seq_num().get();
            let text = Cow::Owned(FixString::from_ascii_lossy(
                format!(
                    "ValueIsIncorrect (tag=7) - invalid resend range {begin_seq_no}..{end_seq_no}"
                )
                .into_bytes(),
            ));
            return self
                .refuse_validation(
                    Some(msg),
                    ValidationRefusal {
                        target: Some((MSG_TYPE, header.msg_seq_num)),
                        error: ValidationError::InvalidResendRange,
                        text: Some(text),
                        consume_seq: !too_high,
                        end: RefusalEnd::Continue(if too_high {
                            HandlerResult::EnqueueProcessed
                        } else {
                            HandlerResult::Handled
                        }),
                    },
                    storage,
                    handler,
                )
                .map(Some);
        }

        Ok(None)
    }
}
