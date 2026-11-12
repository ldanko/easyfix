//! Logout exchange and waiting for the peer to close the connection.

use std::{borrow::Cow, time::Instant};

use easyfix_core::{
    base_messages::{AdminBase, HeaderBase, LogoutBase, MsgTypeBase, SessionStatusBase},
    basic_types::{FixStr, FixString, MsgTypeField, SessionStatusField},
    fix_str,
    message::SessionMessage,
};
use tracing::{info, warn};

use super::{
    FatalError, HandlerResult, LogonState, SessionEngine, output::text_field,
    validation::HeaderCheck,
};
use crate::{
    application::{SessionEndReason, SessionHandler, Termination, TimeoutKind},
    messages_storage::MessagesStorage,
};

/// Describe a message that cannot acknowledge or refuse the pending reset.
pub(super) fn unexpected_reset_logout_text(msg_type: MsgTypeField) -> FixString {
    let name = MsgTypeBase::ALL
        .iter()
        .find(|&&kind| kind == msg_type)
        .map_or_else(|| "MsgType".to_owned(), |kind| format!("{kind:?}"));
    FixString::from_ascii_lossy(
        format!("Unexpected {name}({msg_type}) during sequence number reset").into_bytes(),
    )
}

impl<M: SessionMessage> SessionEngine<M> {
    /// When the session gives up waiting for the peer to close the connection
    /// after its Logout was acknowledged. `None` unless that is what the
    /// session is doing.
    pub(crate) fn awaiting_peer_close(&self) -> Option<Instant> {
        if let LogonState::LogoutAcknowledged { sent_at } = self.state.logon_state {
            sent_at.checked_add(self.session_settings.auto_disconnect_after_no_logout)
        } else {
            None
        }
    }

    /// When the session gives up waiting for the peer's `Logout<5>` reply.
    /// `None` before our Logout is sent, including while it is queued.
    pub(crate) fn logout_deadline(&self) -> Option<Instant> {
        if let LogonState::LogoutSent {
            sent_at: Some(sent_at),
        } = self.state.logon_state
        {
            sent_at.checked_add(self.session_settings.auto_disconnect_after_no_logout)
        } else {
            None
        }
    }

    /// Push a Logout to admin_output and transition to
    /// [`LogonState::LogoutSent`] without arming its deadline - for a Logout
    /// the session then waits to have answered. A farewell on a connection
    /// that ends in this same iteration is [`Self::push_logout`] instead.
    ///
    /// While a local sequence-number reset awaits confirmation, a local Logout
    /// never enters `LogoutSent`: it sends the farewell Logout and closes the
    /// connection immediately with `reset_unconfirmed = true`.
    ///
    /// The shared `push_logout` gate suppresses repeats in both ending states;
    /// suppression preserves the state and original `sent_at`.
    pub(super) fn send_logout(
        &mut self,
        session_status: Option<SessionStatusField>,
        text: Option<Cow<'static, FixStr>>,
    ) {
        if self.state.local_reset_unconfirmed {
            self.push_logout(session_status, text);
            self.begin_disconnect(SessionEndReason::ApplicationForcedDisconnect);
            return;
        }
        if self.push_logout(session_status, text) {
            self.cancel_pending_local_reset();
            self.state.logon_state = LogonState::LogoutSent { sent_at: None };
        }
    }

    /// Arm the reply budget once the queued Logout has been delivered.
    /// Repeated notifications must not extend an outstanding deadline.
    pub(crate) fn mark_logout_written(&mut self) {
        if let LogonState::LogoutSent { sent_at } = &mut self.state.logon_state {
            sent_at.get_or_insert_with(|| self.timer_backend.now());
        }
    }

    /// Push a Logout to admin_output without entering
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

    pub(super) fn on_logout<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        if self.state.local_reset_unconfirmed {
            self.validate(
                header,
                MsgTypeBase::Logout.into(),
                storage,
                Some((msg, handler)),
                HeaderCheck::NO_SEQ,
            )
        } else if self.session_settings.verify_logout {
            const MSG_TYPE: MsgTypeField = MsgTypeBase::Logout.raw_value();
            self.validate(
                header,
                MSG_TYPE,
                storage,
                Some((msg, handler)),
                HeaderCheck::STRICT,
            )
        } else {
            Ok(None)
        }
    }

    pub(super) fn process_logout<S: MessagesStorage>(
        &mut self,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        self.cancel_pending_local_reset();
        self.advance_target(storage)?;
        Ok(match self.state.logon_state {
            LogonState::LogoutSent { .. } => {
                info!("Received logout response");
                self.end_transport(Termination::LocalClose);
                HandlerResult::Handled
            }
            // The peer's request: acknowledge it, then leave the connection
            // to the peer. The Logout initiator is the one who terminates
            // the transport (FIX Session Layer §4.6, Figure 9); the IO loop
            // waits out the close, bounded by `awaiting_peer_close` (Test
            // Cases Scenario 13(b)), and names the reason from what ends the
            // wait.
            _ => {
                info!("Received logout request");
                self.push_logout(
                    Some(SessionStatusBase::SessionLogoutComplete.into()),
                    Some(Cow::Borrowed(fix_str!("Responding"))),
                );
                self.state.logon_state = LogonState::LogoutAcknowledged {
                    sent_at: self.timer_backend.now(),
                };
                HandlerResult::Handled
            }
        })
    }

    /// Logout response not received in time.
    pub(crate) fn on_logout_timeout(&mut self) {
        self.end_timeout(TimeoutKind::LogoutResponse);
    }

    /// The peer did not close the connection after its Logout was
    /// acknowledged. Test Cases Scenario 13(b) has us disconnect and report
    /// an error condition.
    pub(crate) fn on_peer_close_timeout(&mut self) {
        warn!("peer did not close the connection after its Logout was acknowledged");
        self.end_timeout(TimeoutKind::PeerClose);
    }
}
