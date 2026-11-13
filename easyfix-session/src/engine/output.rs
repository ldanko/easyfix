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
    AdminOutputKind, FatalError, LogonState, PendingLocalReset, PendingOutput, SessionEngine,
    msg_span,
};
use crate::{
    application::{SessionEndReason, SessionHandler},
    messages_storage::{MessagesStorage, StoreError},
};

/// Result of attempting to prepare the next queued engine admin message via
/// [`SessionEngine::prepare_next_admin`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdminStep {
    /// No admin message was queued.
    Empty,
    /// One admin message was prepared (queued for transport or handed to the
    /// handler under `manages_admin_output`). Flush pending output, then call
    /// [`SessionEngine::mark_admin_written`].
    Prepared,
    /// A non-critical admin message failed serialization and was reported to
    /// `SessionHandler::on_output_error`; continue draining remaining admin
    /// output.
    SerializeFailed,
    /// Outgoing numbering is exhausted or a critical admin message failed
    /// serialization and ended the session. Stop draining.
    Stopped,
}

#[derive(Clone, Copy)]
enum OutboundMode {
    /// Engine-generated admin message from `admin_output`.
    Admin,
    /// Live user-staged message (application or user-sent admin).
    UserLive,
    /// Post-loop archiving into storage without queueing wire output.
    UserArchive,
}

enum OutboundOutcome {
    Prepared,
    SerializeFailed,
    EndedBySerializeError,
    Exhausted,
}

/// Encode an optional `Text(58)` on `msg_type`, dropping an empty string with
/// a warning.
//
// A FIX field must carry a value - Session Layer reserves
// `SessionRejectReason(373) = 4, Tag specified without a value` for a peer that
// sends one anyway - so an empty `Text` has no legal encoding and the
// serializer refuses it (`SerializeError::EmptyValue`). Omitting the field is
// therefore the only way to say "no text", and `Text(58)` is optional on both
// `Reject<3>` and `Logout<5>` (FIX Transport §5.5). Without this an empty
// string would fail serialization and cost the whole message, not just the
// field.
//
// Dropping it is a repair, not a normalization: every engine-internal caller
// supplies a real diagnostic, so an empty string can only have come from an
// `InputAction` and is an application bug. Hence the warning, and hence no
// `debug_assert` - the message is worth sending without its `Text` (for
// `Logout` it is the mandatory half of the Scenario 1S(d) escalation), and
// killing the session over a lost diagnostic field would cost more than the
// bug does. `msg_type` is a parameter because `push_admin` runs outside the
// `msg` span, so the log has no other way to say which message lost the field.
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

    pub(crate) fn has_admin_output(&self) -> bool {
        !self.admin_output.is_empty()
    }

    /// Build an admin message and push to admin_output.
    pub(super) fn push_admin(&mut self, admin: AdminBase<'static>) {
        self.admin_output
            .push_back(Box::new(M::from_admin(HeaderBase::default(), admin)));
    }

    fn classify_admin(&self, msg: &M) -> AdminOutputKind {
        match msg.try_as_admin() {
            Some(AdminBase::Logon(_)) => AdminOutputKind::Logon,
            Some(AdminBase::Logout(_)) => AdminOutputKind::Logout,
            Some(AdminBase::TestRequest(tr))
                if matches!(
                    &self.state.pending_local_reset,
                    Some(PendingLocalReset::AwaitingProbe(id)) if tr.test_req_id.as_ref() == &**id
                ) =>
            {
                AdminOutputKind::ResetProbe
            }
            _ => AdminOutputKind::Other,
        }
    }

    /// Whether non-closing admin output must wait for active or pending
    /// outgoing replay to finish first (FIX Session Layer §4.8.8), while
    /// preserving the acceptor's opening `Logon<A>` acknowledgement ahead of
    /// any implicit replay via tag 789 (§4.4.1).
    fn holds_admin_for_resend(&self) -> bool {
        self.loop_exit().is_none()
            && self.state.logon_state != LogonState::LogonAccepted
            && self.has_resend_work()
    }

    /// Pop the next queued engine admin message, stamp its header, invoke
    /// `on_admin_msg_out`, serialize/store it (unless `manages_admin_output`),
    /// commit the sender sequence number on success, and queue its
    /// [`PendingOutput`].
    pub(crate) fn prepare_next_admin<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<AdminStep, FatalError> {
        self.ensure_healthy()?;
        if self.holds_admin_for_resend() {
            return Ok(AdminStep::Empty);
        }
        let Some(msg) = self.admin_output.pop_front() else {
            return Ok(AdminStep::Empty);
        };
        self.state.in_flight_admin = self.classify_admin(&msg);
        match self.prepare_outbound(msg, OutboundMode::Admin, storage, handler)? {
            OutboundOutcome::Prepared => Ok(AdminStep::Prepared),
            OutboundOutcome::SerializeFailed => Ok(AdminStep::SerializeFailed),
            OutboundOutcome::EndedBySerializeError => Ok(AdminStep::Stopped),
            OutboundOutcome::Exhausted => {
                self.state.in_flight_admin = AdminOutputKind::Other;
                self.admin_output.clear();
                Ok(AdminStep::Stopped)
            }
        }
    }

    /// Stamp a user-staged message, invoke its outbound callback, serialize
    /// it (into storage when history is enabled, or the transient arena),
    /// commit the sender sequence number on success, and queue its
    /// [`PendingOutput`] for live transmission.
    ///
    /// Returns `Ok(false)` when outgoing numbering is exhausted before the
    /// callback or serialization runs. Serialization errors are reported to
    /// `handler.on_output_error` and return `Ok(true)`. Storage failures are
    /// fatal.
    pub(crate) fn prepare_user_send<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: Box<M>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<bool, FatalError> {
        match self.prepare_outbound(msg, OutboundMode::UserLive, storage, handler)? {
            OutboundOutcome::Prepared
            | OutboundOutcome::SerializeFailed
            | OutboundOutcome::EndedBySerializeError => Ok(true),
            OutboundOutcome::Exhausted => Ok(false),
        }
    }

    /// Stamp, run the outbound callback, serialize into storage, and commit
    /// the sender sequence number for a staged message at session end without
    /// queueing live wire output.
    ///
    /// Returns `Ok(false)` when outgoing numbering is exhausted.
    pub(crate) fn archive_user_send<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: Box<M>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<bool, FatalError> {
        match self.prepare_outbound(msg, OutboundMode::UserArchive, storage, handler)? {
            OutboundOutcome::Prepared
            | OutboundOutcome::SerializeFailed
            | OutboundOutcome::EndedBySerializeError => Ok(true),
            OutboundOutcome::Exhausted => Ok(false),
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
            self.begin_disconnect(SessionEndReason::SeqNumExhausted);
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
                    mode,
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
                self.begin_disconnect(SessionEndReason::SeqNumExhausted);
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
        if matches!(mode, OutboundMode::Admin) && self.session_settings.manages_admin_output {
            return Ok(None);
        }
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
        mode: OutboundMode,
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
        if matches!(mode, OutboundMode::Admin) && self.on_admin_serialize_error(error) {
            OutboundOutcome::EndedBySerializeError
        } else {
            OutboundOutcome::SerializeFailed
        }
    }
}
