//! Heartbeat and TestRequest handling, including keep-alive timeouts.

use std::{
    borrow::Cow,
    num::NonZeroU64,
    time::{Duration, Instant},
};

use chrono::Utc;
use easyfix_core::{
    base_messages::{AdminBase, HeaderBase, HeartbeatBase, MsgTypeBase, TestRequestBase},
    basic_types::{FixStr, FixString, Int, NonZeroSeqNum, SeqNum},
    fix_str,
    message::SessionMessage,
};
use tracing::warn;

use super::{
    FatalError, HandlerResult, LogonState, PendingLocalReset, SessionEngine,
    validation::HeaderCheck,
};
use crate::{
    application::{SessionEndReason, SessionHandler},
    messages_storage::MessagesStorage,
};

impl<M: SessionMessage> SessionEngine<M> {
    /// Hold new keep-alive TestRequests throughout preparation and ACK wait.
    fn keep_alive_probes_held(&self) -> bool {
        self.reset_phase().is_some()
    }

    /// Hold all regular keep-alive output after our reset Logon, and once the
    /// reset probe is satisfied while waiting for old-epoch work to drain.
    fn keep_alive_silent(&self) -> bool {
        self.state.logon_state == LogonState::ResetSent
            || matches!(
                self.state.pending_local_reset,
                Some(PendingLocalReset::ProbeSatisfied)
            )
    }

    /// Effective heartbeat interval, or `None` when heartbeats are disabled
    /// (negotiated `HeartBtInt=0`, FIX Transport §5.1). The single source of
    /// truth for keep-alive deadlines: the output heartbeat fires at this
    /// interval and the input-timeout TestRequest at 1.2x it; when `None` both
    /// deadlines stay unarmed.
    pub(super) fn heartbeat_interval(&self) -> Option<Duration> {
        self.state
            .heartbeat_interval
            .map(|secs| Duration::from_secs(secs.get()))
    }

    /// Push a Heartbeat to admin_output.
    pub(crate) fn send_heartbeat(&mut self, test_req_id: Option<Cow<'static, FixStr>>) {
        self.push_admin(AdminBase::Heartbeat(HeartbeatBase { test_req_id }));
    }

    /// Push a TestRequest to admin_output.
    pub(super) fn send_test_request(&mut self, test_req_id: Cow<'static, FixStr>) {
        self.push_admin(AdminBase::TestRequest(TestRequestBase { test_req_id }));
    }

    pub(super) fn on_heartbeat<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        self.validate(
            header,
            MsgTypeBase::Heartbeat.into(),
            storage,
            Some((msg, handler)),
            HeaderCheck::STRICT,
        )
    }

    pub(super) fn process_heartbeat<S: MessagesStorage>(
        &mut self,
        test_req_id: Option<&FixStr>,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        // Session Layer §4.5.5 (and Transport §5.1 para 3) answers a
        // TestRequest with a Heartbeat carrying its TestReqID(112), whereas
        // Transport §5.1 para 2 states the timeout condition broadly ("If
        // there is still no Heartbeat message received").
        // `verify_test_request_id` picks between the strict and lenient checks.
        // Either way the probe is cleared by a Heartbeat and by nothing else -
        // Testcases §4.5.5 Scenario 6 notes the answer "may not be the next
        // message received", so intervening traffic proves nothing.
        if self.session_settings.verify_test_request_id {
            if let Some(test_req_id) = test_req_id {
                self.state.grace_period_test_req_ids.remove(test_req_id);
            }
        } else {
            self.state.grace_period_test_req_ids.clear();
        }
        if self.state.grace_period_test_req_ids.is_empty() {
            self.timers.exit_grace_period();
        }
        self.advance_target(storage)?;
        if matches!(
            &self.state.pending_local_reset,
            Some(PendingLocalReset::AwaitingProbe(id)) if test_req_id == Some(&**id)
        ) {
            if storage.next_target_msg_seq_num().get() == SeqNum::MAX {
                warn!("reset probe response exhausted incoming sequence numbers");
            } else {
                self.state.pending_local_reset = Some(PendingLocalReset::ProbeSatisfied);
                self.timers.hold_all_keep_alive();
            }
        }
        Ok(HandlerResult::Handled)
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
        if self.should_leave_loop()
            || self.state.logon_state != LogonState::Established
            || !matches!(
                self.state.pending_local_reset,
                Some(PendingLocalReset::ProbeSatisfied)
            )
            || self.has_resend_work()
            || self.has_accumulated_resend_gap()
            || !self.admin_output.is_empty()
            || !self.output.is_empty()
            || !self.state.queue.is_empty()
            || !self.inbound_recovery_finished(storage)
        {
            return Ok(false);
        }
        self.reset_storage(storage)?;
        self.state.pending_local_reset = None;
        self.state.grace_period_test_req_ids.clear();
        self.discard_recovery_state();
        self.state.local_reset_unconfirmed = true;
        let next_expected = self
            .session_settings
            .enable_next_expected_msg_seq_num
            .then_some(1);
        self.state.next_expected_msg_seq_num = next_expected.and_then(NonZeroSeqNum::new);
        // Production writers originate in u16 settings or nonnegative
        // wire Int values, so the effective interval always fits Int.
        let heart_bt_int = Int::try_from(self.state.heartbeat_interval.map_or(0, NonZeroU64::get))
            .unwrap_or(Int::MAX);
        self.send_logon_response(heart_bt_int, true, next_expected);
        self.state.logon_state = LogonState::ResetSent;
        self.timers.enter_reset_sent(
            self.session_settings
                .auto_disconnect_after_no_logon_response,
        );
        Ok(true)
    }

    pub(super) fn on_test_request<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        self.validate(
            header,
            MsgTypeBase::TestRequest.into(),
            storage,
            Some((msg, handler)),
            HeaderCheck::STRICT,
        )
    }

    pub(super) fn process_test_request<S: MessagesStorage>(
        &mut self,
        test_req_id: FixString,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        self.send_heartbeat(Some(Cow::Owned(test_req_id)));
        self.advance_target(storage)?;
        Ok(HandlerResult::Handled)
    }

    /// No input received within timeout. Send TestRequest or escalate.
    ///
    /// If grace period is active (unanswered TestRequests >= limit),
    /// sends Logout and sets disconnect. Otherwise generates a unique
    /// TestReqID, sends TestRequest, and registers it for grace period
    /// tracking. Does nothing while the session is not logged on.
    //
    // Silent while not logged on because a `TestRequest<1>` there asks the peer
    // to prove the liveness of a session that does not exist yet. Worse, if our
    // own `Logon<A>` never reached the peer, the probe becomes its first
    // message - and a first message that is not a Logon puts us on the
    // disconnect path (Session Layer §4.3.1; Test Cases Scenario 2S), which is
    // exactly what `check_logon_state` does to a peer in `Idle`. An incomplete
    // handshake is `logon_deadline`'s job instead.
    //
    // `is_logged_on()` also covers `LogoutSent`, which a session can enter
    // straight from `Idle` / `LogonSent` when the application or a `ControlMsg`
    // logs out mid-handshake. Probing there is a deliberate non-exception: we
    // have written a `Logout<5>` the peer owes an answer to, so the keep-alive
    // has something to keep alive, and `logout_deadline` bounds it regardless.
    #[cfg(test)]
    pub(super) fn on_input_timeout(&mut self) {
        self.on_input_timeout_at(self.timers.now());
    }

    pub(super) fn on_input_timeout_at(&mut self, now: Instant) {
        if self.should_disconnect() || !self.is_logged_on() || self.keep_alive_probes_held() {
            return;
        }
        let limit = usize::from(
            self.session_settings
                .auto_disconnect_after_no_heartbeat
                .get(),
        );
        if self.state.grace_period_test_req_ids.len() >= limit {
            warn!("Grace period is over");
            self.push_logout(None, Some(Cow::Borrowed(fix_str!("Heartbeat timeout"))));
            self.begin_disconnect(SessionEndReason::HeartbeatTimeout);
            return;
        }

        let test_req_id = FixString::from_ascii_lossy(
            Utc::now()
                .format("%Y%m%d-%H:%M:%S.%f")
                .to_string()
                .into_bytes(),
        );
        self.state
            .grace_period_test_req_ids
            .insert(test_req_id.clone());
        self.timers.enter_grace_period_at(now);
        self.send_test_request(Cow::Owned(test_req_id));
    }

    /// No output sent within timeout. Sends a Heartbeat once the session is
    /// logged on, and nothing before that.
    //
    // Same reasoning as [`Self::on_input_timeout`]: a `Heartbeat<0>` that
    // overtakes a lost `Logon<A>` is a first message that is not a Logon.
    pub(super) fn on_output_timeout(&mut self) {
        if self.should_disconnect() || !self.is_logged_on() || self.keep_alive_silent() {
            return;
        }
        self.send_heartbeat(None);
    }
}
