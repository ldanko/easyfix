//! Logon exchange, parameter negotiation, and reset acknowledgement.

use std::{borrow::Cow, num::NonZeroU64};

use easyfix_core::{
    base_messages::{
        AdminBase, EncryptMethodBase, HeaderBase, LogonBase, MsgTypeBase, SessionStatusBase,
    },
    basic_types::{FixStr, FixString, Int, NonZeroSeqNum, SeqNum},
    fix_str,
    message::SessionMessage,
};
use tracing::{error, info, warn};

use super::{
    ClosingMode, FatalError, HandlerResult, LogonState, PendingLocalReset, SessionEngine,
    validation::ValidationRefusal,
};
use crate::{
    application::{SessionHandler, TimeoutKind, ValidationError, invalid_heart_bt_int_text},
    initiator::SessionStart,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
};

fn build_logon(
    settings: &SessionSettings,
    heart_bt_int: Int,
    reset_seq_num_flag: bool,
    next_expected_msg_seq_num: Option<SeqNum>,
) -> LogonBase {
    LogonBase {
        encrypt_method: EncryptMethodBase::None,
        encrypt_method_raw: EncryptMethodBase::None as Int,
        heart_bt_int,
        reset_seq_num_flag: reset_seq_num_flag.then_some(true),
        // Always Some: dictionaries without tag 383 drop it during conversion.
        max_message_size: Some(settings.max_message_size.get()),
        next_expected_msg_seq_num,
        default_appl_ver_id: Some(settings.sender_default_appl_ver_id),
        session_status: None,
    }
}

/// Whether a locally constructed reset Logon survives conversion into `M`.
pub(super) fn supports_seq_num_reset<M: SessionMessage>(settings: &SessionSettings) -> bool {
    let heart_bt_int = settings
        .heartbeat_interval
        .map_or(0, |secs| Int::from(secs.get()));
    let logon = M::from_admin(
        HeaderBase::default(),
        AdminBase::Logon(build_logon(
            settings,
            heart_bt_int,
            true,
            settings.enable_next_expected_msg_seq_num.then_some(1),
        )),
    );
    matches!(logon.try_as_admin(), Some(AdminBase::Logon(logon)) if logon.reset_seq_num_flag == Some(true))
}

impl<M: SessionMessage> SessionEngine<M> {
    fn push_logon(
        &mut self,
        heart_bt_int: Int,
        reset_seq_num_flag: bool,
        next_expected_msg_seq_num: Option<SeqNum>,
        front: bool,
    ) {
        let logon = build_logon(
            &self.session_settings,
            heart_bt_int,
            reset_seq_num_flag,
            next_expected_msg_seq_num,
        );
        if front {
            self.push_admin_front(AdminBase::Logon(logon));
        } else {
            self.push_admin(AdminBase::Logon(logon));
        }
    }

    /// Discard stored history and recovery state, mark the local reset
    /// unconfirmed, and record `NextExpectedMsgSeqNum(789)=1` when enabled.
    fn begin_local_reset<S: MessagesStorage>(
        &mut self,
        storage: &mut S,
    ) -> Result<Option<SeqNum>, FatalError> {
        // No old-numbered admin reply may survive across storage.reset().
        debug_assert!(!self.outbound.has_admin());
        if self.outbound.has_admin() {
            error!("sequence number reset reached with unflushed admin output");
        }
        self.reset_storage(storage)?;
        self.state.pending_local_reset = None;
        self.state.grace_period_test_req_ids.clear();
        self.discard_recovery_state();
        self.state.local_reset_unconfirmed = true;
        let next_expected = self
            .session_settings
            .enable_next_expected_msg_seq_num
            .then_some(NonZeroSeqNum::MIN);
        self.state.next_expected_msg_seq_num = next_expected;
        Ok(next_expected.map(NonZeroSeqNum::get))
    }

    /// Push a Logon request to the outbound queue (initiator path).
    ///
    /// [`SessionStart::Reset`] resets storage and announces tag 141. Tag 789
    /// is derived from `storage.next_target_msg_seq_num()` when enabled and
    /// omitted once the incoming counter reaches `SeqNum::MAX`.
    pub(crate) fn send_logon_request<S: MessagesStorage>(
        &mut self,
        storage: &mut S,
        start: SessionStart,
    ) -> Result<(), FatalError> {
        self.ensure_healthy()?;

        let reset = start == SessionStart::Reset;
        let next_expected = if reset {
            self.begin_local_reset(storage)?
        } else if self.session_settings.enable_next_expected_msg_seq_num
            && storage.next_target_msg_seq_num().get() < SeqNum::MAX
        {
            let next_target = storage.next_target_msg_seq_num();
            self.state.next_expected_msg_seq_num = Some(next_target);
            Some(next_target.get())
        } else {
            None
        };

        // `None` heartbeat_interval proposes HeartBtInt=0 (FIX Transport §5.1).
        let heart_bt_int = self
            .session_settings
            .heartbeat_interval
            .map_or(0, |secs| Int::from(secs.get()));
        self.push_logon(heart_bt_int, reset, next_expected, false);
        self.state.logon_state = LogonState::LogonSent;
        Ok(())
    }

    /// Complete a satisfied running-session reset barrier once all old-epoch
    /// outbound replies, resends, and inbound recovery have drained.
    ///
    /// Returns `Ok(true)` if storage was reset and `Logon(141=Y, 34=1)` was
    /// staged (entering [`LogonState::ResetSent`]).
    pub(crate) fn maybe_complete_pending_reset<S: MessagesStorage>(
        &mut self,
        storage: &mut S,
    ) -> Result<bool, FatalError> {
        self.ensure_healthy()?;
        if self.loop_exit().is_some()
            || self.state.logon_state != LogonState::Established
            || !matches!(
                self.state.pending_local_reset,
                Some(PendingLocalReset::ProbeSatisfied)
            )
            || self.has_resend_work()
            || self.has_accumulated_resend_gap()
            || self.outbound.has_admin()
            || !self.output.is_empty()
            || !self.state.queue.is_empty()
            || !self.inbound_recovery_finished(storage)
        {
            return Ok(false);
        }
        let next_expected = self.begin_local_reset(storage)?;
        let heart_bt_int = Int::try_from(self.state.heartbeat_interval.map_or(0, NonZeroU64::get))
            .unwrap_or(Int::MAX);
        self.push_logon(heart_bt_int, true, next_expected, false);
        self.state.logon_state = LogonState::ResetSent;
        self.timers.enter_reset_sent(
            self.session_settings
                .auto_disconnect_after_no_logon_response,
        );
        Ok(true)
    }

    /// Record that the peer confirmed our pending sequence-number reset.
    fn confirm_local_reset_state(&mut self) {
        if !self.state.queue.is_empty() {
            error!("discarding queued input after peer confirmed our sequence number reset");
        }
        self.state.queue.clear();
        self.state.resend_range = None;
        self.state.inbound_recovery_target = None;
        self.timers.disarm_inbound_recovery();
        self.state.local_reset_unconfirmed = false;
    }

    /// Stage 6: Validate reset permission, acknowledgement shape, and body
    /// fields of an inbound `Logon<A>` after Stages 2-5 have passed.
    ///
    /// Confirms an unconfirmed local reset once [`Self::check_local_reset_ack`]
    /// passes. Retransmitted peer resets only participate in sequence recovery.
    pub(super) fn validate_logon<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        logon: &LogonBase,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        let reset_seq_num_flag = logon.reset_seq_num_flag.unwrap_or(false);

        if self.state.local_reset_unconfirmed {
            if let Some(refusal) = self.check_local_reset_ack(header, logon, storage) {
                return self
                    .refuse_validation(Some(msg), refusal, storage, handler)
                    .map(Some);
            }
            self.confirm_local_reset_state();
        } else if reset_seq_num_flag
            && self.state.logon_state == LogonState::Established
            && header.poss_dup_flag.unwrap_or(false)
        {
            return self
                .process_retransmitted_reset_logon(header, storage)
                .map(Some);
        } else if reset_seq_num_flag
            && let Some(refusal) = self.check_peer_reset(header.msg_seq_num)
        {
            return self
                .refuse_validation(Some(msg), refusal, storage, handler)
                .map(Some);
        }

        if let Some(refusal) = self.check_logon_body(header.msg_seq_num, logon, storage) {
            return self
                .refuse_validation(Some(msg), refusal, storage, handler)
                .map(Some);
        }

        Ok(None)
    }

    /// Verify that `logon` is a fresh, non-contradictory acknowledgement of
    /// our outstanding local reset (`!poss_dup && 141=Y && 34=1` and
    /// `789 <= next_sender`).
    fn check_local_reset_ack(
        &self,
        header: &HeaderBase<'_>,
        logon: &LogonBase,
        storage: &impl MessagesStorage,
    ) -> Option<ValidationRefusal> {
        if header.poss_dup_flag.unwrap_or(false) {
            return Some(ValidationRefusal::logon(
                header.msg_seq_num,
                ValidationError::InvalidSeqNumReset,
                Cow::Borrowed(fix_str!(
                    "Retransmitted Logon cannot acknowledge sequence number reset"
                )),
                None,
                true,
            ));
        }
        if !logon.reset_seq_num_flag.unwrap_or(false) || header.msg_seq_num != 1 {
            return Some(ValidationRefusal::logon(
                header.msg_seq_num,
                ValidationError::InvalidSeqNumReset,
                Cow::Borrowed(fix_str!(
                    "Sequence number reset acknowledgement requires ResetSeqNumFlag=Y and MsgSeqNum=1"
                )),
                None,
                false,
            ));
        }
        // Too-high 789 contradicts the ACK; zero is judged in check_logon_body
        // after confirmation.
        if self.session_settings.enable_next_expected_msg_seq_num {
            return self.check_logon_next_expected_range(
                header.msg_seq_num,
                logon.next_expected_msg_seq_num.filter(|seq| *seq != 0),
                storage.next_sender_msg_seq_num().get(),
            );
        }
        None
    }

    /// Apply only sequence recovery for a retransmitted peer reset Logon.
    fn process_retransmitted_reset_logon<S: MessagesStorage>(
        &mut self,
        header: &HeaderBase<'_>,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        let next_target = storage.next_target_msg_seq_num().get();
        if next_target == SeqNum::MAX || header.msg_seq_num < next_target {
            return Ok(HandlerResult::Handled);
        }
        if header.msg_seq_num > next_target {
            return Ok(HandlerResult::EnqueueProcessed);
        }
        self.consume_seq_num(MsgTypeBase::Logon.into(), header.msg_seq_num, storage)?;
        Ok(HandlerResult::Handled)
    }

    /// Check the numbering and permission for a new peer reset request.
    fn check_peer_reset(&self, seq_num: SeqNum) -> Option<ValidationRefusal> {
        let (error, text) = if self.state.pending_local_reset.is_some() {
            (
                ValidationError::SeqNumResetNotAllowed,
                Cow::Borrowed(fix_str!(
                    "Simultaneous sequence number reset is not supported"
                )),
            )
        } else if seq_num != 1 {
            (
                ValidationError::InvalidSeqNumReset,
                Cow::Owned(FixString::from_ascii_lossy(
                    format!("ResetSeqNumFlag=Y requires MsgSeqNum=1, got {seq_num}").into_bytes(),
                )),
            )
        } else if matches!(self.state.logon_state, LogonState::LogonSent) {
            (
                ValidationError::SeqNumResetNotAllowed,
                Cow::Borrowed(fix_str!("Unsolicited ResetSeqNumFlag=Y in Logon response")),
            )
        } else if matches!(self.state.logon_state, LogonState::Idle)
            && !self.session_settings.accept_reset_on_connect
        {
            (
                ValidationError::SeqNumResetNotAllowed,
                Cow::Borrowed(fix_str!(
                    "Resetting the sequence number upon FIX connection establishment is not supported"
                )),
            )
        } else if matches!(
            self.state.logon_state,
            LogonState::LogonAccepted { .. } | LogonState::Established
        ) && !self.session_settings.accept_reset_in_session
        {
            (
                ValidationError::SeqNumResetNotAllowed,
                Cow::Borrowed(fix_str!("Resetting the sequence number is not supported")),
            )
        } else {
            return None;
        };
        error!("{text}");
        Some(ValidationRefusal::logon(seq_num, error, text, None, false))
    }

    /// Check Logon parameters after header and reset validation.
    // Peer MaxMessageSize(383) is left to the application callback.
    fn check_logon_body(
        &self,
        seq_num: SeqNum,
        logon: &LogonBase,
        storage: &impl MessagesStorage,
    ) -> Option<ValidationRefusal> {
        self.check_encrypt_method(seq_num, logon.encrypt_method_raw)
            .or_else(|| self.check_heart_bt_int(seq_num, logon.heart_bt_int))
            .or_else(|| {
                if !self.session_settings.enable_next_expected_msg_seq_num {
                    return None;
                }
                let next_sender =
                    if logon.reset_seq_num_flag.unwrap_or(false) && self.answers_logon() {
                        1
                    } else {
                        storage.next_sender_msg_seq_num().get()
                    };
                self.check_logon_next_expected_range(
                    seq_num,
                    logon.next_expected_msg_seq_num,
                    next_sender,
                )
            })
    }

    /// Whether the session answers an incoming Logon with an acknowledgement
    /// of its own (acceptor initial Logon or mid-session peer reset, §4.4.2).
    pub(super) fn answers_logon(&self) -> bool {
        matches!(
            self.state.logon_state,
            LogonState::Idle | LogonState::Established
        )
    }

    /// Apply a validated, application-accepted Logon: acknowledge a peer
    /// request or complete our exchange.
    pub(super) fn process_logon<S: MessagesStorage>(
        &mut self,
        msg_seq_num: SeqNum,
        logon: LogonBase,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        let reset_seq_num_flag = logon.reset_seq_num_flag.unwrap_or(false);
        let heart_bt_int = logon.heart_bt_int;
        let next_expected_msg_seq_num = logon.next_expected_msg_seq_num;

        let acknowledge = self.answers_logon();
        let first_logon = matches!(self.state.logon_state, LogonState::Idle);
        debug_assert!(heart_bt_int >= 0);
        let heart_bt_secs = heart_bt_int.unsigned_abs();
        let did_reset = reset_seq_num_flag && acknowledge;

        // 1. Apply the peer's sequence reset before reading final counters.
        if did_reset {
            self.outbound.clear_admin();
            info!("Resetting sequence numbers on logon");
            self.reset_storage(storage)?;
            self.discard_recovery_state();
        }

        // 2. Transition to LogonAccepted on the acceptor's initial Logon (while
        // our acknowledgement awaits transport flush), or Established otherwise.
        if first_logon {
            self.state.logon_state = LogonState::LogonAccepted {
                pending_logout: None,
            };
        } else {
            self.enter_established_state();
        }
        self.state.pending_local_reset = None;

        let enable_next_expected = self.session_settings.enable_next_expected_msg_seq_num
            && next_expected_msg_seq_num.is_some();

        let next_sender_at_logon = storage.next_sender_msg_seq_num().get();
        let next_target = storage.next_target_msg_seq_num().get();
        let is_normal = msg_seq_num <= next_target || did_reset;

        // 3. Acknowledge a Logon we did not ask for. Adopt HeartBtInt only on
        // the first Logon; running resets echo the validated effective value.
        if acknowledge {
            if first_logon {
                self.state.heartbeat_interval = NonZeroU64::new(heart_bt_secs);
            }
            self.send_logon_ack(
                heart_bt_int,
                did_reset,
                is_normal,
                enable_next_expected,
                storage,
            );
        } else {
            info!("Received logon response");
        }

        self.state.grace_period_test_req_ids.clear();
        let interval = self.heartbeat_interval();
        self.timers.enter_established(interval);

        // 4. Handle out-of-sequence logon (too high).
        if !acknowledge && is_normal {
            self.state.next_expected_msg_seq_num = None;
        }
        if !is_normal {
            if let Some(next_expected) = self.state.next_expected_msg_seq_num {
                // Finite range suppresses explicit ResendRequest for the gap
                // covered by tag 789 without hiding later gaps.
                self.state.resend_range = Some(next_expected.get()..=msg_seq_num.saturating_sub(1));
                self.track_inbound_recovery(next_target);
                self.state.next_expected_msg_seq_num = None;
                info!("Required resend will be suppressed as we are setting tag 789");
            }
            warn!("Target MsgSeqNum too high, expected {next_target}, got {msg_seq_num}");
        }

        // 5. Handle implicit resend via tag 789.
        if enable_next_expected
            && let Some(next_expected) = next_expected_msg_seq_num
            && next_expected != next_sender_at_logon
        {
            // On the acceptor, our staged Logon ACK will take
            // `next_sender_at_logon`, so replay includes it as a GapFill
            // (FIX Session Layer §4.4.1 Figure 6, FIX Transport §4.6).
            let end = if acknowledge && next_sender_at_logon < SeqNum::MAX {
                next_sender_at_logon
            } else {
                next_sender_at_logon.saturating_sub(1)
            };
            info!("Received implicit ResendRequest via Logon FROM: {next_expected} TO: {end}");
            self.pending_resends.push_back(next_expected..=end);
        }

        Ok(if is_normal {
            self.advance_target(storage)?;
            HandlerResult::Handled
        } else {
            HandlerResult::EnqueueProcessed
        })
    }

    /// Validate `NextExpectedMsgSeqNum(789)` against `next_sender`: must be
    /// in `1..=next_sender` (FIX Session Layer §4.1, §4.4.1; Scenario 1S(d)).
    fn check_logon_next_expected_range(
        &self,
        seq_num: SeqNum,
        next_expected_msg_seq_num: Option<SeqNum>,
        next_sender: SeqNum,
    ) -> Option<ValidationRefusal> {
        let next_expected = next_expected_msg_seq_num?;
        let (session_status, text): (_, Cow<'static, FixStr>) = if next_expected == 0 {
            (
                None,
                Cow::Borrowed(fix_str!("NextExpectedMsgSeqNum(789) is zero")),
            )
        } else if next_expected > next_sender {
            (
                Some(SessionStatusBase::ReceivedNextExpectedMsgSeqNumTooHigh.into()),
                Cow::Owned(FixString::from_ascii_lossy(
                    format!(
                        "NextExpectedMsgSeqNum(789) too high \
                         (expected {next_sender}, got {next_expected})"
                    )
                    .into_bytes(),
                )),
            )
        } else {
            return None;
        };

        error!("{text}");
        Some(ValidationRefusal::logon(
            seq_num,
            ValidationError::InvalidNextExpectedMsgSeqNum { next_sender },
            text,
            session_status,
            false,
        ))
    }

    /// Refuse a nonzero `EncryptMethod(98)` before application input.
    fn check_encrypt_method(
        &self,
        seq_num: SeqNum,
        encrypt_method: Int,
    ) -> Option<ValidationRefusal> {
        if encrypt_method == EncryptMethodBase::None as Int {
            return None;
        }
        let text = FixString::from_ascii_lossy(
            format!("Unsupported EncryptMethod(98) value {encrypt_method}; only 0 is supported")
                .into_bytes(),
        );
        error!("{text}");
        Some(ValidationRefusal::logon(
            seq_num,
            ValidationError::UnsupportedEncryptMethod,
            Cow::Owned(text),
            None,
            true,
        ))
    }

    /// Reject a negative `HeartBtInt(108)` or, after the first Logon, a value
    /// that disagrees with the interval already in force (FIX Transport §5.1).
    fn check_heart_bt_int(&self, seq_num: SeqNum, heart_bt_int: Int) -> Option<ValidationRefusal> {
        let Ok(heart_bt_secs) = u64::try_from(heart_bt_int) else {
            error!("Invalid HeartBtInt {heart_bt_int} (must be >= 0)");
            // Scenario 1S(d): Reject + Logout with Text(58).
            return Some(ValidationRefusal::logon(
                seq_num,
                ValidationError::InvalidHeartBtInt,
                Cow::Borrowed(fix_str!("Invalid HeartBtInt(108)")),
                None,
                true,
            ));
        };

        let first_logon = matches!(self.state.logon_state, LogonState::Idle);
        let expected_heart_bt_secs = self.state.heartbeat_interval.map_or(0, NonZeroU64::get);
        if !first_logon && heart_bt_secs != expected_heart_bt_secs {
            let text = if self.answers_logon() {
                self.state.heartbeat_interval.map_or_else(
                    || Cow::Borrowed(fix_str!("Invalid HeartBtInt(108)")),
                    |interval| Cow::Owned(invalid_heart_bt_int_text(interval)),
                )
            } else {
                Cow::Owned(FixString::from_ascii_lossy(
                    format!(
                        "HeartBtInt(108) not echoed: expected {expected_heart_bt_secs}, got {heart_bt_secs}"
                    )
                    .into_bytes(),
                ))
            };
            error!("{text}");
            return Some(ValidationRefusal::logon(
                seq_num,
                ValidationError::HeartBtIntMismatch {
                    expected: expected_heart_bt_secs,
                },
                text,
                None,
                false,
            ));
        }

        None
    }

    /// Echo the validated peer `HeartBtInt(108)` and stage the Logon response
    /// (FIX Session Layer §4.3.4, §4.4.2).
    fn send_logon_ack<S: MessagesStorage>(
        &mut self,
        heart_bt_int: Int,
        did_reset: bool,
        logon_in_sequence: bool,
        enable_next_expected: bool,
        storage: &mut S,
    ) {
        let next_expected_target = if enable_next_expected {
            let next_target = storage.next_target_msg_seq_num();
            let adjusted = if logon_in_sequence {
                next_target.checked_add(1)
            } else {
                Some(next_target)
            };
            self.state.next_expected_msg_seq_num = adjusted;
            adjusted.map(NonZeroSeqNum::get)
        } else {
            None
        };

        self.push_logon(heart_bt_int, did_reset, next_expected_target, did_reset);
    }

    /// The handshake did not complete in time (bare disconnect, §4.3.1).
    pub(super) fn on_logon_timeout(&mut self) {
        self.end_timeout(TimeoutKind::Logon, ClosingMode::Silent);
    }
}
