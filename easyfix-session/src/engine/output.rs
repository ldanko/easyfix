//! Outgoing header preparation, serialization, and pending output.

use std::{borrow::Cow, ops::Range};

use easyfix_core::{
    base_messages::{AdminBase, HeaderBase, MsgTypeBase},
    basic_types::{FixStr, NonZeroSeqNum, SeqNum, UtcTimestamp},
    message::{MsgCat, SessionMessage},
    serializer::SerializeError,
};
use tracing::{error, warn};

use super::{
    ClosingMode, FatalError, LogonState, PendingLocalReset, PendingOutput, SessionEngine, msg_span,
};
use crate::{
    application::{SessionEndReason, SessionHandler, Termination},
    io::sender::OutboundEntry,
    messages_storage::{MessagesStorage, StoreError},
};

/// Result of attempting to prepare the next queued outbound message via
/// [`SessionEngine::prepare_next_outbound`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutboundStep {
    /// No message could be dequeued under the current policy and app budget.
    Empty,
    /// One message was prepared and queued for transport. Flush pending
    /// output, then call [`SessionEngine::mark_admin_written`].
    Prepared,
    /// A non-critical message failed serialization and was reported to
    /// `SessionHandler::on_output_error`; continue draining remaining output.
    SerializeFailed,
    /// Outgoing numbering is exhausted or a critical engine admin message
    /// failed serialization and ended the session. Stop draining.
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdminKind {
    Other,
    Logon,
    Logout,
    ResetProbe,
}

#[derive(Clone, Copy)]
enum OutboundMode {
    /// Engine-generated admin message from the outbound queue.
    Admin,
    /// Live user-staged message (application or user-sent admin).
    UserLive,
    /// Post-loop archiving into storage without queueing wire output.
    UserArchive,
}

enum OutboundOutcome {
    Prepared,
    SerializeFailed(SerializeError),
    Exhausted,
}

/// Encode an optional `Text(58)` on `msg_type`, dropping an empty string with
/// a warning.
//
// FIX fields cannot carry an empty value (`373=4`), and `Text(58)` is optional
// on both `Reject<3>` (FIX Transport §5.5; FIX Session Layer §9.4) and
// `Logout<5>` (FIX Transport §5.7; FIX Session Layer §9.6). Drop an empty
// application-supplied string rather than failing serialization of the message.
pub(super) fn text_field(
    text: Option<Cow<'static, FixStr>>,
    msg_type: MsgTypeBase,
) -> Option<Cow<'static, FixStr>> {
    text.filter(|text| {
        if text.is_empty() {
            warn!(
                ?msg_type,
                "empty Text(58) dropped - a FIX field cannot carry an empty value; pass None"
            );
            false
        } else {
            true
        }
    })
}

impl<M: SessionMessage> SessionEngine<M> {
    /// Read-only view of a transient byte range in the arena.
    pub(crate) fn transient_bytes(&self, range: Range<usize>) -> &[u8] {
        self.transient.slice(range)
    }

    /// Reset the transient arena cursor after all pending output has been
    /// flushed to the transport.
    pub(crate) fn reset_transient_buffer(&mut self) {
        self.transient.reset();
    }

    /// Serialize into the transient arena, rewinding its cursor first when no
    /// pending output entries remain.
    pub(super) fn write_transient<F, E>(&mut self, f: F) -> Result<Range<usize>, E>
    where
        F: FnOnce(&mut [u8]) -> Result<usize, E>,
    {
        if self.output.is_empty() {
            self.transient.reset();
        }
        self.transient.write(f)
    }

    /// Copy raw bytes into the transient arena and queue a
    /// [`PendingOutput::Transient`] entry. Used by `flush_output` unit tests.
    #[cfg(test)]
    pub(crate) fn push_transient_bytes(&mut self, bytes: &[u8]) {
        let Ok(range) = self.write_transient::<_, !>(|buf| {
            buf[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        });
        self.output.push_back(PendingOutput::Transient(range));
    }

    /// Push a pending output entry directly. Used by tests to set up
    /// PendingOutput entries for flush_output testing.
    #[cfg(test)]
    pub(crate) fn push_pending(&mut self, pending: PendingOutput) {
        self.output.push_back(pending);
    }

    /// Pop the next pending output entry, coalescing immediately following
    /// contiguous [`PendingOutput::Transient`] ranges into a single slice.
    pub(crate) fn take_pending(&mut self) -> Result<Option<PendingOutput>, FatalError> {
        self.ensure_healthy()?;
        let Some(mut entry) = self.output.pop_front() else {
            return Ok(None);
        };
        if let PendingOutput::Transient(ref mut range) = entry {
            while let Some(PendingOutput::Transient(next)) = self.output.front() {
                if range.end == next.start {
                    range.end = next.end;
                    self.output.pop_front();
                } else {
                    break;
                }
            }
        }
        Ok(Some(entry))
    }

    /// Build an admin message and push to the back of the outbound queue.
    pub(super) fn push_admin(&mut self, admin: AdminBase<'static>) {
        self.outbound
            .push_admin(Box::new(M::from_admin(HeaderBase::default(), admin)));
    }

    /// Build an admin message and push to the front of the outbound queue.
    pub(super) fn push_admin_front(&mut self, admin: AdminBase<'static>) {
        self.outbound
            .push_admin_front(Box::new(M::from_admin(HeaderBase::default(), admin)));
    }

    fn classify_admin(&self, msg: &M) -> AdminKind {
        match msg.try_as_admin() {
            Some(AdminBase::Logon(_)) => AdminKind::Logon,
            Some(AdminBase::Logout(_)) => AdminKind::Logout,
            Some(AdminBase::TestRequest(tr))
                if matches!(
                    &self.state.pending_local_reset,
                    Some(PendingLocalReset::AwaitingProbe(id)) if tr.test_req_id.as_ref() == &**id
                ) =>
            {
                AdminKind::ResetProbe
            }
            _ => AdminKind::Other,
        }
    }

    /// Once an engine `Logout<5>` is dequeued, stop draining any subsequent
    /// staged application messages (FIX Transport §5.7).
    fn close_app_drain_after_logout(&mut self) {
        if let Some(closing) = &mut self.state.closing
            && closing.mode == ClosingMode::DrainAppThenAdmin
        {
            closing.mode = ClosingMode::FlushAdmin;
        }
        match &mut self.state.logon_state {
            LogonState::LogoutSent { drain_app } | LogonState::LogoutAcknowledged { drain_app } => {
                *drain_app = false;
            }
            _ => {}
        }
    }

    /// Pop the next queued outbound entry permitted by [`Self::outbound_policy`]
    /// and `app_budget`, stamp its header, invoke its outbound callback,
    /// serialize/store it, commit the sender sequence number on success, and
    /// queue its [`PendingOutput`].
    pub(crate) fn prepare_next_outbound<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        storage: &mut S,
        handler: &mut H,
        app_budget: &mut usize,
    ) -> Result<OutboundStep, FatalError> {
        self.ensure_healthy()?;
        let policy = self.outbound_policy();
        let Some(entry) = self.outbound.pop_next(policy, *app_budget) else {
            return Ok(OutboundStep::Empty);
        };
        self.state.in_flight_logout = false;
        match entry {
            OutboundEntry::Admin(msg) => {
                let kind = self.classify_admin(&msg);
                if kind == AdminKind::Logout {
                    self.close_app_drain_after_logout();
                }
                match self.prepare_outbound(msg, OutboundMode::Admin, storage, handler)? {
                    OutboundOutcome::Prepared => {
                        self.state.in_flight_logout = kind == AdminKind::Logout;
                        Ok(OutboundStep::Prepared)
                    }
                    OutboundOutcome::SerializeFailed(error) => {
                        if kind == AdminKind::Other {
                            return Ok(OutboundStep::SerializeFailed);
                        }
                        if kind == AdminKind::ResetProbe {
                            self.state.pending_local_reset = None;
                            self.timers.disarm_protocol();
                        }
                        self.outbound.clear_admin();
                        self.end_transport(Termination::SerializeError(error));
                        if kind == AdminKind::Logon
                            && let Some(closing) = &mut self.state.closing
                            && closing.mode != ClosingMode::FatalStorage
                        {
                            closing.mode = ClosingMode::LogonAborted;
                        }
                        Ok(OutboundStep::Stopped)
                    }
                    OutboundOutcome::Exhausted => {
                        self.outbound.clear_admin();
                        Ok(OutboundStep::Stopped)
                    }
                }
            }
            OutboundEntry::App { msg, .. } => {
                *app_budget = app_budget.saturating_sub(1);
                match self.prepare_outbound(msg, OutboundMode::UserLive, storage, handler)? {
                    OutboundOutcome::Prepared => Ok(OutboundStep::Prepared),
                    OutboundOutcome::SerializeFailed(_) => Ok(OutboundStep::SerializeFailed),
                    OutboundOutcome::Exhausted => {
                        self.outbound.clear_admin();
                        Ok(OutboundStep::Stopped)
                    }
                }
            }
        }
    }

    /// Seal the outbound queue, archive remaining application-staged messages
    /// into storage when history is enabled and archiving is allowed, and
    /// discard any remainder. No application callback is awaited.
    pub(crate) fn finish_outbound<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        storage: &mut S,
        handler: &mut H,
    ) {
        self.outbound.close();
        let mut dropped = 0usize;
        if self.can_archive_on_end() {
            while let Some(msg) = self.outbound.pop_next_app() {
                match self.prepare_outbound(msg, OutboundMode::UserArchive, storage, handler) {
                    Ok(OutboundOutcome::Prepared | OutboundOutcome::SerializeFailed(_)) => {}
                    Ok(OutboundOutcome::Exhausted) | Err(_) => {
                        dropped += 1;
                        break;
                    }
                }
            }
        }
        dropped += self.outbound.app_len();
        self.outbound.clear();
        if dropped > 0 {
            warn!(dropped, "discarding unsent messages at session end");
        }
    }

    /// Atomic synchronous outbound step: check outgoing numbering ceiling,
    /// stamp header fields in memory, invoke `on_*_msg_out`, serialize/store,
    /// and commit `next_sender` only after serialization succeeds
    /// (FIX Session Layer §4.1).
    fn prepare_outbound<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        mut msg: Box<M>,
        mode: OutboundMode,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<OutboundOutcome, FatalError> {
        self.ensure_healthy()?;

        // MAX is reserved for the exhausted counter, never a fresh message.
        // Gate pre-numbered messages too, before they can overwrite storage.
        let seq = storage.next_sender_msg_seq_num();
        let Some(next) = seq
            .checked_add(1)
            .filter(|_| msg.msg_seq_num() < SeqNum::MAX)
        else {
            match mode {
                OutboundMode::Admin => error!(
                    msg_type = %msg.msg_type(),
                    "Outgoing sequence numbers exhausted, dropping admin message and \
                     everything queued behind it",
                ),
                OutboundMode::UserLive | OutboundMode::UserArchive => error!(
                    msg_type = %msg.msg_type(),
                    "Outgoing sequence numbers exhausted, dropping staged message",
                ),
            }
            self.begin_silent_disconnect(SessionEndReason::SeqNumExhausted);
            return Ok(OutboundOutcome::Exhausted);
        };

        if msg.sender_comp_id().is_empty() {
            msg.set_sender_comp_id(self.session_id.sender_comp_id().to_owned());
        }
        if msg.target_comp_id().is_empty() {
            msg.set_target_comp_id(self.session_id.target_comp_id().to_owned());
        }

        // Stamp locally without mutating storage yet - the counter advances
        // only once serialization succeeds.
        let (seq_num, stamped_seq) = match NonZeroSeqNum::new(msg.msg_seq_num()) {
            Some(preset) => (preset, false),
            None => {
                msg.set_msg_seq_num(seq.get());
                (seq, true)
            }
        };
        let stamped_time = if msg.sending_time() == UtcTimestamp::MIN_UTC {
            msg.set_sending_time(UtcTimestamp::now(self.session_settings.time_precision));
            true
        } else {
            false
        };

        let _span = msg_span("out", msg.msg_type(), msg.msg_seq_num()).entered();

        match mode {
            OutboundMode::Admin => handler.on_admin_msg_out(&mut msg),
            OutboundMode::UserLive | OutboundMode::UserArchive => match msg.msg_cat() {
                MsgCat::Admin => handler.on_admin_msg_out(&mut msg),
                MsgCat::App => handler.on_app_msg_out(&mut msg),
            },
        }

        let pending = match self.serialize_outbound(&msg, seq_num, mode, storage) {
            Ok(pending) => pending,
            Err(StoreError::Backend(fatal)) => return Err(fatal),
            Err(StoreError::Serialize(error)) => {
                return Ok(self.handle_serialize_error(
                    msg,
                    error,
                    stamped_seq.then_some(seq_num),
                    stamped_time,
                    handler,
                ));
            }
        };

        if stamped_seq {
            storage.set_next_sender_msg_seq_num(next).map_err(|error| {
                error!(%seq, %next, "Failed to advance outgoing sequence number");
                self.fail_storage("set_next_sender_msg_seq_num", &error)
            })?;
            if next.get() == SeqNum::MAX {
                error!("Outgoing sequence numbers exhausted; a sequence number reset is required");
                self.begin_silent_disconnect(SessionEndReason::SeqNumExhausted);
            }
        }

        if let Some(pending) = pending {
            self.output.push_back(pending);
        }

        Ok(OutboundOutcome::Prepared)
    }

    fn serialize_outbound<S: MessagesStorage>(
        &mut self,
        msg: &M,
        seq_num: NonZeroSeqNum,
        mode: OutboundMode,
        storage: &mut S,
    ) -> Result<Option<PendingOutput>, StoreError<FatalError>> {
        if self.session_settings.persist_messages || matches!(mode, OutboundMode::UserArchive) {
            match storage.store(seq_num, |buf| msg.serialize(buf)) {
                Ok(()) => Ok(matches!(mode, OutboundMode::Admin | OutboundMode::UserLive)
                    .then_some(PendingOutput::Stored(seq_num))),
                Err(StoreError::Backend(error)) => {
                    error!(%seq_num, "Failed to store outgoing message");
                    Err(StoreError::Backend(self.fail_storage("store", &error)))
                }
                Err(StoreError::Serialize(error)) => Err(StoreError::Serialize(error)),
            }
        } else {
            let range = self
                .write_transient(|buf| msg.serialize(buf))
                .map_err(StoreError::Serialize)?;
            Ok(Some(PendingOutput::Transient(range)))
        }
    }

    fn handle_serialize_error<H: SessionHandler<M>>(
        &mut self,
        mut msg: Box<M>,
        error: SerializeError,
        stamped_seq: Option<NonZeroSeqNum>,
        stamped_time: bool,
        handler: &mut H,
    ) -> OutboundOutcome {
        if let Some(seq) = stamped_seq
            && msg.msg_seq_num() == seq.get()
        {
            msg.set_msg_seq_num(0);
        }
        if stamped_time {
            msg.set_sending_time(UtcTimestamp::MIN_UTC);
        }
        handler.on_output_error(msg, &error);
        OutboundOutcome::SerializeFailed(error)
    }
}
