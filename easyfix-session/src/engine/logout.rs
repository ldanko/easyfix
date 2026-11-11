//! Logout exchange and waiting for the peer to close the connection.

use std::borrow::Cow;

use easyfix_core::{
    base_messages::{AdminBase, LogoutBase, MsgTypeBase, SessionStatusBase},
    basic_types::{FixStr, FixString, SeqNum, SessionStatusField},
    fix_str,
    message::SessionMessage,
};
use tracing::{info, warn};

use super::{
    ClosingMode, FatalError, HandlerResult, LogonState, PendingLogout, SessionEngine,
    output::text_field,
};
use crate::{
    application::{SessionEndReason, Termination, TimeoutKind},
    messages_storage::MessagesStorage,
};

/// Describe a message that cannot acknowledge or refuse the pending reset.
pub(super) fn unexpected_reset_logout_text(msg_type: Option<&FixStr>) -> Cow<'static, FixStr> {
    let Some(raw) = msg_type else {
        return Cow::Borrowed(fix_str!("Unexpected message during sequence number reset"));
    };
    let name = MsgTypeBase::from_bytes(raw.as_bytes())
        .map_or_else(|| "MsgType".to_owned(), |kind| format!("{kind:?}"));
    Cow::Owned(FixString::from_ascii_lossy(
        format!("Unexpected {name}({raw}) during sequence number reset").into_bytes(),
    ))
}

impl<M: SessionMessage> SessionEngine<M> {
    /// Push a Logout to the outbound queue and transition to
    /// [`LogonState::LogoutSent`] without arming its response deadline - for a
    /// Logout the session then waits to have answered. A farewell on a
    /// connection that ends in this same iteration is [`Self::push_logout`]
    /// instead.
    ///
    /// While a local sequence-number reset awaits confirmation, a local Logout
    /// never enters `LogoutSent`: it sends the farewell Logout and closes the
    /// connection immediately with `reset_unconfirmed = true`.
    ///
    /// The shared `push_logout` gate suppresses repeats in both ending states,
    /// preserving the state and original response deadline.
    pub(super) fn send_logout(
        &mut self,
        session_status: Option<SessionStatusField>,
        text: Option<Cow<'static, FixStr>>,
    ) {
        if self.state.local_reset_unconfirmed {
            self.push_logout(session_status, text);
            self.begin_flush_disconnect(SessionEndReason::ApplicationForcedDisconnect);
            return;
        }
        if let LogonState::LogonAccepted { pending_logout } = &mut self.state.logon_state {
            if pending_logout.is_none() {
                *pending_logout = Some(PendingLogout {
                    session_status,
                    text,
                });
            } else {
                info!("logout requested while already logging out, ignoring");
            }
            return;
        }
        let drain_app = self.can_drain_app_before_logout();
        if self.push_logout(session_status, text) {
            self.cancel_pending_local_reset();
            self.state.logon_state = LogonState::LogoutSent { drain_app };
            self.timers.enter_logout_sent(self.was_established());
        }
    }

    /// Arm the reply or peer-close budget once the queued `Logout<5>` has been
    /// delivered. Repeated notifications must not extend an outstanding
    /// deadline.
    pub(super) fn mark_logout_written(&mut self) {
        if matches!(
            self.state.logon_state,
            LogonState::LogoutSent { .. } | LogonState::LogoutAcknowledged { .. }
        ) {
            self.timers
                .mark_protocol_written(self.session_settings.auto_disconnect_after_no_logout);
        }
    }

    /// Push a Logout to the outbound queue without entering
    /// [`LogonState::LogoutSent`] - for a farewell on a connection that ends in
    /// this same iteration, where there is no response to wait for.
    /// Returns false once a Logout has been sent or acknowledged, without
    /// adding a message or changing the first Logout's deadline.
    //
    // The state is not a cosmetic difference: entering `LogoutSent` from an
    // ordinary `LogonSent` would mark a half-open handshake as logged on and
    // start a Logout response wait where the connection is ending immediately.
    pub(super) fn push_logout(
        &mut self,
        session_status: Option<SessionStatusField>,
        text: Option<Cow<'static, FixStr>>,
    ) -> bool {
        if matches!(
            self.state.logon_state,
            LogonState::LogoutSent { .. } | LogonState::LogoutAcknowledged { .. }
        ) {
            return false;
        }
        self.push_admin(AdminBase::Logout(LogoutBase {
            session_status,
            text: text_field(text, MsgTypeBase::Logout),
        }));
        true
    }

    pub(super) fn process_logout<S: MessagesStorage>(
        &mut self,
        msg_seq_num: SeqNum,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        let drain_app = self.can_drain_app_before_logout();
        self.cancel_pending_local_reset();
        self.consume_seq_num(MsgTypeBase::Logout.into(), msg_seq_num, storage)?;
        Ok(match &self.state.logon_state {
            LogonState::LogoutSent { .. } => {
                info!("Received logout response");
                self.end_transport(Termination::LocalClose);
                HandlerResult::Handled
            }
            // The peer's request: acknowledge it, then leave the connection
            // to the peer. The Logout initiator is the one who terminates
            // the transport (FIX Session Layer §4.6, Figure 9); the IO loop
            // waits out the close, bounded by `auto_disconnect_after_no_logout`
            // (Test Cases Scenario 13(b)), and names the reason from what ends
            // the wait.
            _ => {
                info!("Received logout request");
                self.drop_unsent_requests();
                self.push_logout(
                    Some(SessionStatusBase::SessionLogoutComplete.into()),
                    Some(Cow::Borrowed(fix_str!("Responding"))),
                );
                self.state.logon_state = LogonState::LogoutAcknowledged { drain_app };
                self.state.inbound_recovery_target = None;
                self.timers.enter_logout_acknowledged();
                HandlerResult::Handled
            }
        })
    }

    /// Logout response not received in time.
    pub(super) fn on_logout_timeout(&mut self) {
        self.end_timeout(TimeoutKind::LogoutResponse, ClosingMode::Silent);
    }

    /// The peer did not close the connection after its Logout was
    /// acknowledged. Test Cases Scenario 13(b) has us disconnect and report
    /// an error condition.
    pub(crate) fn on_peer_close_timeout(&mut self) {
        warn!("peer did not close the connection after its Logout was acknowledged");
        self.end_timeout(TimeoutKind::PeerClose, ClosingMode::Silent);
    }
}
