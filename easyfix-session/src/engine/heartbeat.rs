//! Heartbeat and TestRequest handling, including keep-alive timeouts.

use std::{
    borrow::Cow,
    time::{Duration, Instant},
};

use chrono::Utc;
use easyfix_core::{
    base_messages::{AdminBase, HeartbeatBase, TestRequestBase},
    basic_types::{FixStr, FixString, SeqNum},
    fix_str,
    message::SessionMessage,
};
use tracing::warn;

use super::{FatalError, HandlerResult, LogonState, PendingLocalReset, SessionEngine};
use crate::{application::SessionEndReason, messages_storage::MessagesStorage};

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

    /// Whether inbound silence tracking and `TestRequest` probes are active.
    pub(super) fn inbound_keep_alive_active(&self) -> bool {
        self.is_logged_on() && !self.keep_alive_probes_held()
    }

    /// Whether regular outbound `Heartbeat` silence tracking is active.
    pub(super) fn outbound_keep_alive_active(&self) -> bool {
        self.is_logged_on() && !self.keep_alive_silent()
    }

    /// Refresh inbound silence tracking when active and no `TestRequest` probe
    /// awaits a response.
    pub(super) fn record_inbound_activity(&mut self) {
        if self.inbound_keep_alive_active() && self.state.grace_period_test_req_ids.is_empty() {
            self.timers.rearm_inbound_idle();
        }
    }

    /// Effective heartbeat interval, or `None` when heartbeats are disabled
    /// (negotiated `HeartBtInt=0`, FIX Transport §5.1).
    pub(super) fn heartbeat_interval(&self) -> Option<Duration> {
        self.state
            .heartbeat_interval
            .map(|secs| Duration::from_secs(secs.get()))
    }

    /// Push a Heartbeat to the outbound queue.
    pub(super) fn send_heartbeat(&mut self, test_req_id: Option<Cow<'static, FixStr>>) {
        self.push_admin(AdminBase::Heartbeat(HeartbeatBase { test_req_id }));
    }

    /// Queue an outbound `Heartbeat<0>` directly for IO-layer drain/flush unit tests.
    #[cfg(test)]
    pub(crate) fn stage_heartbeat(&mut self) {
        self.send_heartbeat(None);
    }

    /// Push a TestRequest to the outbound queue.
    pub(super) fn send_test_request(&mut self, test_req_id: Cow<'static, FixStr>) {
        self.push_admin(AdminBase::TestRequest(TestRequestBase { test_req_id }));
    }

    pub(super) fn process_heartbeat<S: MessagesStorage>(
        &mut self,
        test_req_id: Option<&FixStr>,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        // Probes clear only on a Heartbeat (Test Cases §4.5.5 Scenario 6);
        // `verify_test_request_id` selects strict TestReqID(112) matching (§4.5.5).
        if self.session_settings.verify_test_request_id {
            if let Some(test_req_id) = test_req_id {
                self.state.grace_period_test_req_ids.remove(test_req_id);
            }
        } else {
            self.state.grace_period_test_req_ids.clear();
        }
        self.record_inbound_activity();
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

    pub(super) fn process_test_request<S: MessagesStorage>(
        &mut self,
        test_req_id: FixString,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        self.send_heartbeat(Some(Cow::Owned(test_req_id)));
        self.advance_target(storage)?;
        Ok(HandlerResult::Handled)
    }

    /// No input received within timeout: send a `TestRequest<1>` probe or
    /// escalate to `Logout<5>` once unanswered probes reach the configured limit.
    // Silent before logon so a probe cannot become a non-Logon first message
    // (§4.3.1, Scenario 2S). Active in LogoutSent while awaiting the peer's reply.
    #[cfg(test)]
    pub(super) fn on_input_timeout(&mut self) {
        self.on_input_timeout_at(self.timers.now());
    }

    pub(super) fn on_input_timeout_at(&mut self, now: Instant) {
        if self.should_disconnect() || !self.inbound_keep_alive_active() {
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
            self.begin_flush_disconnect(SessionEndReason::HeartbeatTimeout);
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
        self.timers.rearm_inbound_idle_at(now);
        self.send_test_request(Cow::Owned(test_req_id));
    }

    /// No output sent within timeout: send a `Heartbeat<0>` once logged on.
    pub(super) fn on_output_timeout(&mut self) {
        if self.should_disconnect() || !self.outbound_keep_alive_active() {
            return;
        }
        self.send_heartbeat(None);
    }
}
