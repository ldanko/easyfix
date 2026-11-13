//! Inbound dispatch, application decisions, and decode failures.

use std::borrow::Cow;

use easyfix_core::{
    base_messages::{AdminBase, HeaderBase, MsgTypeBase, RejectBase},
    basic_types::{FixStr, FixString, Int, MsgTypeField, SeqNum, SessionRejectReasonField, TagNum},
    deserializer::{DeserializeErrorKind, LogoutReason},
    fix_str,
    message::{DeserializeError, SessionMessage},
};
use tracing::{error, info, warn};

use super::{
    FatalError, HandlerResult, InputResult, LogonState, QueuedEntry, SessionEngine, ValidatedAdmin,
    msg_span, output::text_field, validation::InboundEnvelope,
};
use crate::{
    application::{InputAction, InputError, SessionEndReason, SessionHandler},
    messages_storage::MessagesStorage,
};

impl<M: SessionMessage> SessionEngine<M> {
    /// Push a `Reject<3>` to `admin_output`.
    pub(super) fn send_reject(
        &mut self,
        ref_msg_type: Option<Cow<'static, FixStr>>,
        ref_seq_num: SeqNum,
        reason: SessionRejectReasonField,
        ref_tag_id: Option<TagNum>,
        text: Option<Cow<'static, FixStr>>,
    ) {
        info!("Message {ref_seq_num} Rejected: {reason:?} (tag={ref_tag_id:?})");
        self.push_admin(AdminBase::Reject(RejectBase {
            ref_seq_num,
            ref_tag_id: ref_tag_id.map(Int::from),
            ref_msg_type,
            session_reject_reason: Some(reason),
            text: text_field(text, MsgTypeBase::Reject),
        }));
    }

    fn process_reject<S: MessagesStorage>(
        &mut self,
        msg_seq_num: SeqNum,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        if msg_seq_num == storage.next_target_msg_seq_num().get() {
            self.advance_target(storage)?;
        }
        Ok(HandlerResult::Handled)
    }

    /// An inbound frame declares `frame_len` bytes, more than
    /// `max_message_size`. The session answers the way FIX Session Layer
    /// §4.3.6 has a peer answer a size it cannot process: a `Logout<5>`
    /// naming the sizes in `Text(58)`, then a disconnect. `NextNumIn` stays
    /// where it is - the message was never read, so its `MsgSeqNum(34)` is
    /// unknown - and the peer offers the message again on reconnect, where
    /// it meets the same answer until one side changes its limit.
    //
    // The Text does not name `MaxMessageSize(383)`: the limit is enforced
    // whether or not the Logon announced it, and the field is optional - a
    // dictionary may not carry it at all. The phrase echoes the §4.3.6
    // wording instead.
    pub(crate) fn on_oversized_message(&mut self, frame_len: usize) {
        // The shared gate suppresses another Logout in both ending states;
        // the disconnect and unchanged input counter still apply.
        let limit = self.session_settings.max_message_size;
        warn!(
            frame_len,
            %limit,
            "inbound message exceeds max message size, logging out"
        );
        let text = FixString::from_ascii_lossy(
            format!("Message size {frame_len} exceeds maximum message size of {limit}")
                .into_bytes(),
        );
        self.push_logout(None, Some(Cow::Owned(text)));
        self.begin_disconnect(SessionEndReason::MessageTooLarge);
    }

    /// Process the acceptor's already-received opening frame or its decode
    /// error before entering the session loop, without expiring the handshake
    /// timeout against it.
    pub(crate) fn on_first_message<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        first: Result<Box<M>, DeserializeError>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<InputResult<M>, FatalError> {
        self.ensure_healthy()?;
        match first {
            Ok(msg) => {
                self.timers.on_input_received();
                self.dispatch_decoded_input(msg, storage, handler)
            }
            Err(error) => {
                self.dispatch_deserialize_error(error, storage, handler)?;
                Ok(InputResult::Handled)
            }
        }
    }

    /// Process an incoming deserialized message from the wire.
    ///
    /// Runs Stages 2-7 of the inbound validation funnel after expiring
    /// terminating budgets and recording inbound keep-alive activity.
    /// Accepted-message processing is deferred to [`Self::process_admin_input`]
    /// / [`Self::process_app_input`] after the async callback returns.
    pub(crate) fn on_input<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: Box<M>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<InputResult<M>, FatalError> {
        self.ensure_healthy()?;
        if self.expire_terminating_timeouts() {
            return Ok(InputResult::Handled);
        }
        self.timers.on_input_received();
        self.dispatch_decoded_input(msg, storage, handler)
    }

    /// Validate and route a decoded inbound message through Stages 2-7 without
    /// touching keep-alive timers (shared by [`Self::on_input`] and queued
    /// [`QueuedEntry::Deferred`] re-dispatch).
    pub(super) fn dispatch_decoded_input<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: Box<M>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<InputResult<M>, FatalError> {
        let msg_type = msg.msg_type();
        let seq_num;
        let span;
        let entered;
        let validated = {
            let header = msg.header();
            seq_num = header.msg_seq_num;
            span = msg_span("in", msg_type, seq_num);
            entered = span.enter();
            let admin = msg.try_as_admin();
            let env = InboundEnvelope::from_decoded(msg_type, &header, admin.as_ref());

            // Stages 2-5: Session-state gate, CompID, SeqPolicy/PossDup, SendingTime.
            if let Some(outcome) = self.validate_envelope(&env, storage, Some(&*msg), handler)? {
                Err(outcome)
            } else {
                // Stage 6: Admin body semantics.
                self.validate_decoded_body(&msg, &header, admin, storage, handler)?
            }
        };

        // Stage 7: Callback handoff or synchronous refusal tail.
        Ok(match validated {
            Ok(admin) => {
                drop(entered);
                InputResult::Deliver {
                    msg,
                    seq_num,
                    msg_type,
                    admin,
                    span,
                }
            }
            Err(result) => {
                self.apply_validation_outcome(msg, seq_num, result, storage);
                self.finish_input_step(storage)?;
                InputResult::Handled
            }
        })
    }

    /// Stage 6: Validate administrative body semantics after Stages 2-5 pass.
    fn validate_decoded_body<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        admin: Option<AdminBase<'_>>,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Result<Option<ValidatedAdmin>, HandlerResult>, FatalError> {
        Ok(match admin {
            Some(AdminBase::Heartbeat(hb)) => Ok(Some(ValidatedAdmin::Heartbeat {
                test_req_id: hb.test_req_id.map(Cow::into_owned),
            })),
            Some(AdminBase::TestRequest(tr)) => Ok(Some(ValidatedAdmin::TestRequest {
                test_req_id: tr.test_req_id.into_owned(),
            })),
            Some(AdminBase::ResendRequest(rr)) => {
                match self.validate_resend_request(msg, header, rr, storage, handler)? {
                    Some(outcome) => Err(outcome),
                    None => Ok(Some(ValidatedAdmin::ResendRequest(rr))),
                }
            }
            Some(AdminBase::Reject(_)) => Ok(Some(ValidatedAdmin::Reject)),
            Some(AdminBase::SequenceReset(sr)) => {
                match self.validate_sequence_reset(msg, header, sr, storage, handler) {
                    Some(outcome) => Err(outcome),
                    None => Ok(Some(ValidatedAdmin::SequenceReset(sr))),
                }
            }
            Some(AdminBase::Logout(_)) => Ok(Some(ValidatedAdmin::Logout)),
            Some(AdminBase::Logon(logon)) => {
                match self.validate_logon(msg, header, &logon, storage, handler)? {
                    Ok(confirms_local_reset) => Ok(Some(ValidatedAdmin::Logon {
                        logon,
                        confirms_local_reset,
                    })),
                    Err(outcome) => Err(outcome),
                }
            }
            None => Ok(None),
        })
    }

    /// Run the matching `process_X` post-callback handler for a validated admin
    /// message once `on_admin_msg_in` returns [`InputAction::Accept`].
    fn dispatch_process<S: MessagesStorage>(
        &mut self,
        msg_seq_num: SeqNum,
        admin: ValidatedAdmin,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        match admin {
            ValidatedAdmin::Heartbeat { test_req_id } => {
                self.process_heartbeat(test_req_id.as_deref(), storage)
            }
            ValidatedAdmin::TestRequest { test_req_id } => {
                self.process_test_request(test_req_id, storage)
            }
            ValidatedAdmin::ResendRequest(rr) => {
                self.process_resend_request(msg_seq_num, rr, storage)
            }
            ValidatedAdmin::Reject => self.process_reject(msg_seq_num, storage),
            ValidatedAdmin::SequenceReset(sr) => self.process_sequence_reset(sr, storage),
            ValidatedAdmin::Logout => self.process_logout(storage),
            ValidatedAdmin::Logon { logon, .. } => self.process_logon(msg_seq_num, logon, storage),
        }
    }

    /// Finish pre-callback validation processing with ownership of `msg`.
    fn apply_validation_outcome<S: MessagesStorage>(
        &mut self,
        msg: Box<M>,
        seq_num: SeqNum,
        result: HandlerResult,
        storage: &mut S,
    ) {
        match result {
            HandlerResult::Handled => {}
            HandlerResult::EnqueueDeferred => {
                self.enqueue_entry(seq_num, QueuedEntry::Deferred(msg), storage);
            }
            HandlerResult::EnqueueProcessed => {
                drop(msg);
                self.enqueue_entry(seq_num, QueuedEntry::AlreadyProcessed, storage);
            }
            HandlerResult::Disconnect(reason) => {
                self.begin_disconnect(reason);
            }
        }
    }

    /// Park an out-of-order queue entry and request the preceding sequence gap.
    fn enqueue_entry<S: MessagesStorage>(
        &mut self,
        seq: SeqNum,
        entry: QueuedEntry<M>,
        storage: &mut S,
    ) {
        if let Some(limit) = self.session_settings.max_inbound_queued_messages
            && self.state.queue.len() >= limit.get()
            && !self.state.queue.contains_key(&seq)
        {
            let limit = limit.get();
            let expected = storage.next_target_msg_seq_num().get();
            warn!(
                limit,
                expected,
                received = seq,
                "inbound recovery queue limit exceeded, logging out"
            );
            let text = FixString::from_ascii_lossy(
                format!("Inbound queue limit {limit} exceeded, expecting MsgSeqNum {expected}")
                    .into_bytes(),
            );
            self.push_logout(None, Some(Cow::Owned(text)));
            self.begin_disconnect(SessionEndReason::InboundQueueLimitExceeded);
            return;
        }
        self.state.queue.insert(seq, entry);
        self.request_resend(seq, storage);
    }

    /// Feed back the application's response to an inbound admin message.
    ///
    /// Called by the IO loop after `on_admin_msg_in` returns. On
    /// [`InputAction::Accept`] the engine runs the protocol logic associated
    /// with `admin` via [`Self::dispatch_process`]; for the other variants the
    /// engine emits a `Reject<3>` / `Logout<5>` or latches disconnect without
    /// invoking `process_X`.
    pub(crate) fn process_admin_input<S: MessagesStorage>(
        &mut self,
        msg: Box<M>,
        ref_seq_num: SeqNum,
        ref_msg_type: MsgTypeField,
        admin: ValidatedAdmin,
        action: InputAction,
        storage: &mut S,
    ) -> Result<(), FatalError> {
        drop(msg);
        self.ensure_healthy()?;

        let confirms_local_reset = matches!(
            &admin,
            ValidatedAdmin::Logon {
                confirms_local_reset: true,
                ..
            }
        );
        if confirms_local_reset {
            self.confirm_local_reset_state();
        }
        self.handle_input_action(
            action,
            ref_seq_num,
            ref_msg_type,
            confirms_local_reset,
            storage,
            move |this, storage| {
                match this.dispatch_process(ref_seq_num, admin, storage)? {
                    HandlerResult::Handled => {}
                    HandlerResult::EnqueueProcessed => {
                        this.enqueue_entry(ref_seq_num, QueuedEntry::AlreadyProcessed, storage);
                    }
                    HandlerResult::EnqueueDeferred => {
                        debug_assert!(
                            false,
                            "post-callback admin handler must not defer an unparsed message"
                        );
                    }
                    HandlerResult::Disconnect(reason) => this.begin_disconnect(reason),
                }
                Ok(())
            },
        )?;
        self.finish_input_step(storage)
    }

    /// Feed back the application's response to an inbound app message.
    ///
    /// Called by the IO loop after `on_app_msg_in` returns. App messages
    /// have no engine-level protocol logic beyond advancing the target
    /// sequence number on accept; `ref_seq_num` and `ref_msg_type` come from
    /// [`InputResult::Deliver`] so the Reject branch still has them after the
    /// callback consumes `msg`.
    pub(crate) fn process_app_input<S: MessagesStorage>(
        &mut self,
        ref_seq_num: SeqNum,
        ref_msg_type: MsgTypeField,
        action: InputAction,
        storage: &mut S,
    ) -> Result<(), FatalError> {
        self.ensure_healthy()?;

        self.handle_input_action(
            action,
            ref_seq_num,
            ref_msg_type,
            false,
            storage,
            |this, storage| this.advance_target(storage),
        )?;
        self.finish_input_step(storage)
    }

    /// Branch on the application's [`InputAction`] response.
    fn handle_input_action<S, F>(
        &mut self,
        action: InputAction,
        ref_seq_num: SeqNum,
        ref_msg_type: MsgTypeField,
        confirms_local_reset: bool,
        storage: &mut S,
        on_accept: F,
    ) -> Result<(), FatalError>
    where
        S: MessagesStorage,
        F: FnOnce(&mut Self, &mut S) -> Result<(), FatalError>,
    {
        // Preserving the counter keeps unauthenticated attempts from locking
        // out the real peer when an opening Logon is refused with Logout or
        // Disconnect. Reject<3> still consumes NextNumIn because RefSeqNum(45)
        // names the number on the wire (FIX Session Layer §4.5.4).
        let preserve_logon_seq_num = self.session_settings.preserve_seq_num_on_logon_refusal
            && ref_msg_type == MsgTypeBase::Logon
            && matches!(self.state.logon_state, LogonState::Idle);

        match action {
            InputAction::Accept => on_accept(self, storage)?,
            InputAction::Reject { reason, text, tag } => {
                self.consume_seq_num(ref_msg_type, ref_seq_num, storage)?;
                if ref_msg_type == MsgTypeBase::Logon {
                    self.send_reject(
                        Some(Cow::Owned(ref_msg_type.as_fix_str().to_owned())),
                        ref_seq_num,
                        reason,
                        tag,
                        text.clone(),
                    );
                    let logout_text = if confirms_local_reset {
                        // The peer proved it reset to 34=1, 141=Y, so end the
                        // incomplete exchange now with reset_unconfirmed = false.
                        Some(Cow::Borrowed(fix_str!(
                            "Reset Logon acknowledgement rejected by application"
                        )))
                    } else {
                        // Scenario 1S(d) / 1B(d): a refused Logon ends with a
                        // Logout carrying Text(58).
                        text.filter(|t| !t.is_empty())
                            .or(Some(Cow::Borrowed(fix_str!(
                                "Logon rejected by application"
                            ))))
                    };
                    self.push_logout(None, logout_text);
                    self.begin_disconnect(SessionEndReason::ApplicationForcedDisconnect);
                } else {
                    self.send_reject(
                        Some(Cow::Owned(ref_msg_type.as_fix_str().to_owned())),
                        ref_seq_num,
                        reason,
                        tag,
                        text,
                    );
                }
            }
            InputAction::Logout {
                session_status,
                text,
                disconnect,
            } => {
                // Refusing a session-initiating Logon has no established
                // session to close gracefully; our Logout<5> is the refusal
                // response itself (FIX Session Layer §4.3.10).
                let disconnect = disconnect
                    || (ref_msg_type == MsgTypeBase::Logon
                        && matches!(
                            self.state.logon_state,
                            LogonState::Idle | LogonState::LogonSent
                        ));
                if !disconnect || !preserve_logon_seq_num {
                    self.consume_seq_num(ref_msg_type, ref_seq_num, storage)?;
                }
                if disconnect {
                    self.disconnect_with_logout(session_status, text);
                } else {
                    self.send_logout(session_status, text);
                }
            }
            InputAction::Disconnect => {
                if !preserve_logon_seq_num {
                    self.consume_seq_num(ref_msg_type, ref_seq_num, storage)?;
                }
                self.begin_disconnect(SessionEndReason::ApplicationForcedDisconnect);
            }
        }
        Ok(())
    }

    /// Process a deserialization error through the unified 7-stage funnel,
    /// notifying `handler.on_input_error` unless a Stage 2-5 session-state or
    /// recovered-header verdict supersedes the body error.
    pub(crate) fn on_deserialize_error<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        error: DeserializeError,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<(), FatalError> {
        self.ensure_healthy()?;
        if self.expire_terminating_timeouts() {
            return Ok(());
        }
        self.dispatch_deserialize_error(error, storage, handler)
    }

    fn dispatch_deserialize_error<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        error: DeserializeError,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<(), FatalError> {
        // Stage 1 (Framing / Envelope): a garbled message must be disregarded
        // (FIX Session Layer §4.5.2) and must NOT reset inbound keep-alive
        // detection (§4.5.1). Well-framed messages (Reject / Logout) reset it.
        if !matches!(error.kind, DeserializeErrorKind::Garbled(_)) {
            self.timers.on_input_received();
        }

        let text: Cow<'static, FixStr> =
            Cow::Owned(FixString::from_ascii_lossy(error.to_string().into_bytes()));
        error!(deserialize_error = %text);

        match &error.kind {
            DeserializeErrorKind::Garbled(reason) => {
                error!("Garbled message: {reason}");
            }
            DeserializeErrorKind::Logout(reason) => {
                // Both causes are well-formed messages the spec answers with a
                // Logout(35=5) + disconnect: missing MsgSeqNum (§4.5.3) and a
                // recognized-but-wrong BeginString (Scenario 2(i)). The
                // acceptor's first-Logon BeginString mismatch is handled
                // separately (silent drop, §4.6.4) before reaching here.
                let (text, disconnect_reason) = match reason {
                    LogoutReason::MsgSeqNumMissing => (
                        fix_str!("MsgSeqNum(34) not found"),
                        SessionEndReason::MsgSeqNumNotFound,
                    ),
                    LogoutReason::BeginStringMismatch => (
                        fix_str!("Invalid BeginString(8)"),
                        SessionEndReason::InvalidBeginString,
                    ),
                };
                self.push_logout(None, Some(Cow::Borrowed(text)));
                self.begin_disconnect(disconnect_reason);
            }
            DeserializeErrorKind::Reject {
                msg_type,
                seq_num,
                tag,
                reason,
            } => {
                let env = InboundEnvelope::from_reject_error(
                    msg_type.as_deref(),
                    error.header.as_deref(),
                );

                // Stages 2-5: Session-state gate and recovered-header verdicts
                // take precedence over body-level decode errors without
                // invoking `on_input_error` (FIX Session Layer §4.8.1/§4.8.2;
                // Scenario 2).
                if let Some(outcome) = self.validate_envelope(&env, storage, None, handler)? {
                    match outcome {
                        HandlerResult::Handled => {}
                        // The unparseable message cannot be queued; request its
                        // replacement along with the gap (§4.8.2 Figure 12).
                        HandlerResult::EnqueueDeferred | HandlerResult::EnqueueProcessed => {
                            self.request_resend_through(*seq_num, storage);
                        }
                        HandlerResult::Disconnect(reason) => self.begin_disconnect(reason),
                    }
                    return self.finish_input_step(storage);
                }

                // Stage 6: Body-level Reject, sequence consumption, and
                // pre-established Logon / unconfirmed-reset Logout escalation.
                let validated_type = env.msg_type.filter(|_| env.header.is_some());
                if let Some(parsed_type) = validated_type {
                    self.consume_seq_num(parsed_type, *seq_num, storage)?;
                }

                self.send_reject(
                    msg_type.clone().map(Cow::Owned),
                    *seq_num,
                    *reason,
                    *tag,
                    Some(text.clone()),
                );

                // Without a validated header, retain the conservative rule:
                // advance only an expected number, after staging the Reject.
                if validated_type.is_none() && *seq_num == storage.next_target_msg_seq_num().get() {
                    self.advance_target(storage)?;
                }
                if validated_type.and_then(MsgTypeBase::from_field)
                    == Some(MsgTypeBase::ResendRequest)
                    && *seq_num > storage.next_target_msg_seq_num().get()
                {
                    self.enqueue_entry(*seq_num, QueuedEntry::AlreadyProcessed, storage);
                }

                // Invalid Logon during establishment: Reject, then Logout
                // naming the error and disconnect (Test Cases Scenarios
                // 1S(d), 1B(d)). A failed response to our reset is terminal
                // as well.
                if self.state.local_reset_unconfirmed
                    || (env.msg_type.and_then(MsgTypeBase::from_field) == Some(MsgTypeBase::Logon)
                        && matches!(
                            self.state.logon_state,
                            LogonState::Idle | LogonState::LogonSent
                        ))
                {
                    self.push_logout(None, Some(text));
                    self.begin_disconnect(SessionEndReason::InvalidLogonState);
                }
            }
        }

        // Stage 7: Deserialization error callback and dispatch tail.
        handler.on_input_error(InputError::Deserialize(&error));
        self.finish_input_step(storage)
    }
}
