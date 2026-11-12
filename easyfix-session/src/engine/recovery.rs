//! Incoming gap recovery and outgoing retransmission.

#[cfg(test)]
use std::ops::RangeInclusive;
use std::{borrow::Cow, mem, ops::Range};

use easyfix_core::{
    base_messages::{AdminBase, HeaderBase, MsgTypeBase, ResendRequestBase, SequenceResetBase},
    basic_types::{FixString, NonZeroSeqNum, SeqNum, TimePrecision, UtcTimestamp},
    message::{MsgCat, SessionMessage},
};
use tracing::{debug, error, info, warn};

use super::{FatalError, HandlerResult, InputResult, PendingOutput, SessionEngine};
use crate::{
    application::{SessionHandler, TimeoutKind},
    messages_storage::MessagesStorage,
    session_id::SessionId,
};

/// Next action for driving outgoing replay in [`SessionEngine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResendStep {
    /// No active or pending resend work remains.
    Done,
    /// One resend slot was processed synchronously without a storage read.
    Advanced,
    /// Fetch stored message `seq` (with prefetch hint `end`) and pass its
    /// bytes to [`SessionEngine::process_resend_bytes`].
    Fetch {
        seq: NonZeroSeqNum,
        end: NonZeroSeqNum,
    },
}

/// Build the `SequenceReset`-GapFill message serialized by both the
/// runtime transient path and the registration-time size probe
/// ([`validate_gap_fill_fits`]).
fn build_gap_fill<M: SessionMessage>(
    session_id: &SessionId,
    msg_seq_num: SeqNum,
    new_seq_no: SeqNum,
    poss_dup_flag: Option<bool>,
    time_precision: TimePrecision,
) -> Box<M> {
    // TODO: clones SenderCompID/TargetCompID because
    // `SessionMessage::from_admin` requires `HeaderBase<'static>`. Revisit
    // together with the borrowed-message concept - when the trait is
    // parameterized with `'msg`, this can become `Cow::Borrowed` from
    // `session_id` and the clones disappear.
    let header = HeaderBase {
        sender_comp_id: Cow::Owned(session_id.sender_comp_id().to_owned()),
        target_comp_id: Cow::Owned(session_id.target_comp_id().to_owned()),
        msg_seq_num,
        sending_time: UtcTimestamp::now(time_precision),
        poss_dup_flag,
        orig_sending_time: None,
        // Explicit ApplVerID is prohibited on session-level messages
        // (FIX Transport §4.1.3) - a gap-fill SequenceReset never
        // carries tag 1128.
        appl_ver_id: None,
    };
    Box::new(M::from_admin(
        header,
        AdminBase::SequenceReset(SequenceResetBase {
            gap_fill_flag: Some(true),
            new_seq_no,
        }),
    ))
}

/// Validate at registration time that `max_message_size` can hold the
/// largest possible `SequenceReset`-GapFill for this session identity.
///
/// The gap-fill's only variable-length parts are the seq num digit counts
/// (maximal at `SeqNum::MAX - 1` and `SeqNum::MAX`), the optional
/// `PossDupFlag` (included), and
/// `SendingTime`, whose width is fixed by `time_precision`. A successful
/// probe therefore proves every gap-fill the engine can emit fits a
/// `max_message_size` serialization window, which is what lets
/// `write_gap_fill_to_transient` treat serialization failure as unreachable.
/// Keep it a real serialization rather than a size calculation - that is what
/// makes the other failure modes unreachable too.
///
/// That proof holds only while `time_precision` is the value the session
/// will actually run with - pass it from the same `SessionSettings`. The
/// error is one-sided: a probe wider than the runtime merely overestimates,
/// but a narrower one (`Millis` probing for a `Nanos` session: six bytes)
/// under-measures and the unreachability claim goes with it.
///
/// On failure returns the approximate number of bytes required (measured
/// with a wider BodyLength placeholder, so it may overcount by a few
/// bytes).
pub(crate) fn validate_gap_fill_fits<M: SessionMessage>(
    session_id: &SessionId,
    max_message_size: usize,
    time_precision: TimePrecision,
) -> Result<(), usize> {
    let gap_fill = build_gap_fill::<M>(
        session_id,
        SeqNum::MAX - 1,
        SeqNum::MAX,
        Some(true),
        time_precision,
    );
    let mut buf = vec![0u8; max_message_size];
    if gap_fill.serialize(&mut buf).is_ok() {
        return Ok(());
    }
    // Measure in a roomier buffer only to report how much is needed.
    let mut buf = vec![0u8; max_message_size + 4096];
    let required = gap_fill.serialize(&mut buf).unwrap_or(buf.len());
    Err(required)
}

impl<M: SessionMessage> SessionEngine<M> {
    // FIX Session Layer 4.5.2 recommends detecting endless garbled replay.
    // Measure sequence progress: traffic beyond the gap, even a fresh request
    // for a wider range, must not extend the wait for the missing message.
    pub(super) fn track_inbound_recovery(&mut self, next_expected: SeqNum) {
        if self
            .state
            .resend_range
            .as_ref()
            .is_none_or(|range| next_expected > *range.end())
        {
            self.state.inbound_recovery_target = None;
            self.timers.disarm_inbound_recovery();
        } else if self
            .state
            .inbound_recovery_target
            .is_none_or(|prev| next_expected > prev)
        {
            self.state.inbound_recovery_target = Some(next_expected);
            self.timers
                .arm_inbound_recovery(self.session_settings.inbound_recovery_timeout);
        }
    }

    pub(super) fn on_inbound_recovery_timeout(&mut self) {
        if self.should_leave_loop() {
            return;
        }
        if let Some(expected) = self.state.inbound_recovery_target.take() {
            self.timers.disarm_inbound_recovery();
            warn!(
                expected,
                "Inbound recovery made no progress before its deadline"
            );
            let text = FixString::from_ascii_lossy(
                format!("Inbound recovery timeout, expecting MsgSeqNum {expected}").into_bytes(),
            );
            self.push_logout(None, Some(Cow::Owned(text)));
            self.end_timeout(TimeoutKind::InboundRecovery);
        }
    }

    #[cfg(test)]
    pub(super) fn check_inbound_recovery_timeout(&mut self) {
        let now = self.timers.now();
        if !self.should_leave_loop() && self.timers.take_expired_inbound_recovery(now) {
            self.on_inbound_recovery_timeout();
        }
    }

    pub(super) fn inbound_recovery_finished<S: MessagesStorage>(&self, storage: &S) -> bool {
        self.state
            .resend_range
            .as_ref()
            .is_none_or(|range| storage.next_target_msg_seq_num().get() > *range.end())
    }

    // Completing one range may expose another gap among messages already
    // parked. Request it now: the peer need not send any further fresh input.
    pub(super) fn request_next_queued_gap(&mut self, storage: &impl MessagesStorage) {
        if !self.should_leave_loop()
            && self.inbound_recovery_finished(storage)
            && let Some(seq) = self.lowest_queued_seq_num()
            && seq > storage.next_target_msg_seq_num().get()
        {
            self.request_resend(seq, storage);
        }
    }

    /// Whether an outgoing replay range is currently active.
    pub(crate) fn has_active_resend(&self) -> bool {
        self.state.active_resend.is_some()
    }

    /// Whether an outgoing replay range is active or queued.
    pub(crate) fn has_resend_work(&self) -> bool {
        self.state.active_resend.is_some() || !self.pending_resends.is_empty()
    }

    /// Promote the next non-empty queued resend range into `active_resend` if
    /// no range is currently active.
    pub(crate) fn activate_pending_resend(&mut self) {
        let _ = self.current_resend_slot();
    }

    /// Enqueue a resend range directly for IO-layer replay unit tests.
    #[cfg(test)]
    pub(crate) fn queue_resend(&mut self, range: RangeInclusive<SeqNum>) {
        self.pending_resends.push_back(range);
    }

    /// Whether `seq_num` is parked in the out-of-order queue.
    ///
    /// Passed the next expected target, this answers whether
    /// [`Self::next_queued_message`] would return `Some` - which is how the IO
    /// loop decides the queue can still make progress and keeps iterating
    /// rather than blocking on the event select mid-drain. Note it is a
    /// question about one sequence number, not "is the queue non-empty":
    /// messages parked beyond a still-open gap are not processable, and
    /// treating them as work would spin the loop.
    pub(crate) fn has_queued_message(&self, seq_num: SeqNum) -> bool {
        self.state.queue.contains_key(&seq_num)
    }

    /// Push a ResendRequest<2> to admin_output.
    pub(super) fn send_resend_request(&mut self, begin_seq_no: SeqNum, end_seq_no: SeqNum) {
        self.push_admin(AdminBase::ResendRequest(ResendRequestBase {
            begin_seq_no,
            end_seq_no,
        }));
    }

    /// Lowest sequence number in the out-of-order queue.
    fn lowest_queued_seq_num(&self) -> Option<SeqNum> {
        self.state.queue.first_key_value().map(|(&k, _)| k)
    }

    /// Drop parked out-of-order messages the incoming counter has jumped
    /// over. Call after every jump of `NextNumIn` that is not a plain
    /// increment.
    fn discard_queued_below(&mut self, next_target: SeqNum) {
        // The queue is drained only at exactly `NextNumIn`, and the counter
        // never goes down, so an entry below it can never be dispatched
        // again - it would only pin memory and defeat the clamp in
        // `request_resend`, which reads the lowest key in the queue.
        //
        // Reaching this with a non-empty cut means the peer's SequenceReset
        // skipped over numbers it had already transmitted, and those
        // messages are lost to the application. The spec still mandates
        // honouring the jump (Session Test Cases Scenario 10b / 11a), so
        // reporting it is the only lever left.
        let kept = self.state.queue.split_off(&next_target);
        let discarded = mem::replace(&mut self.state.queue, kept);
        if let (Some((&first, _)), Some((&last, _))) =
            (discarded.first_key_value(), discarded.last_key_value())
        {
            error!(
                count = discarded.len(),
                first,
                last,
                next_target,
                "Discarding parked out-of-order messages skipped over by the \
                 peer's SequenceReset; they were received but will never be \
                 processed"
            );
        }
    }

    /// Drop every piece of in-flight recovery state. Call wherever the
    /// sequence counters are renumbered on a live connection.
    pub(super) fn discard_recovery_state(&mut self) {
        // A reset starts "a new set of sequence numbers" on both sides
        // (Session Layer 4.4.2), so anything naming the old numbering is
        // meaningless afterwards: any active or pending resend ranges (the
        // store they came from is cleared together with the counters -
        // draining them would put gap-fills stamped with discarded numbers on
        // the wire), the gap-fill accumulating over such a range, the range we
        // asked the peer for (kept, it would only suppress requests for
        // new-numbering gaps that happen to fall inside it), and the messages
        // parked behind a gap the reset closed by fiat.
        self.state.active_resend = None;
        self.pending_resends.clear();
        self.gap_fill_range = None;
        self.state.resend_range = None;
        self.state.inbound_recovery_target = None;
        self.timers.disarm_inbound_recovery();

        // Parked messages were received and are now lost to the application.
        // The peer was supposed to close its gaps before resetting (4.4.2
        // suggests a TestRequest/Heartbeat round trip for exactly that), so
        // a non-empty cut is the peer's doing and worth reporting, as in
        // `discard_queued_below`.
        let discarded = mem::take(&mut self.state.queue);
        if let (Some((&first, _)), Some((&last, _))) =
            (discarded.first_key_value(), discarded.last_key_value())
        {
            error!(
                count = discarded.len(),
                first,
                last,
                "Discarding parked out-of-order messages on sequence reset; they \
                 were received but will never be processed"
            );
        }
    }

    /// Build and push a ResendRequest for a detected sequence gap.
    /// Updates `resend_range` on state. Suppresses if redundant.
    ///
    /// The requested range is clamped to the lowest parked message -
    /// everything from there on already sits in the out-of-order queue
    /// (park-and-request, Session Layer 4.8.2 second strategy).
    pub(super) fn request_resend(
        &mut self,
        too_high_msg_seq_num: SeqNum,
        storage: &impl MessagesStorage,
    ) {
        let mut end_seq_no = too_high_msg_seq_num.saturating_sub(1);
        if let Some(queued_lowest) = self.lowest_queued_seq_num()
            && queued_lowest > storage.next_target_msg_seq_num().get()
        {
            let new_end = queued_lowest.saturating_sub(1);
            if new_end < end_seq_no {
                end_seq_no = new_end;
            }
        }
        self.request_resend_impl(too_high_msg_seq_num, end_seq_no, storage)
    }

    /// [`Self::request_resend`] for an unparseable too-high message: it
    /// cannot be parked in the out-of-order queue, so the requested range
    /// extends THROUGH its seq num (drop-and-request, FIX Session Layer
    /// 4.8.2 Figure 12) and the peer redelivers it in sequence. No clamp
    /// to parked messages - a redundantly redelivered parked seq num is
    /// discarded as a PossDup duplicate.
    pub(super) fn request_resend_through(
        &mut self,
        failed_seq_num: SeqNum,
        storage: &impl MessagesStorage,
    ) {
        self.request_resend_impl(failed_seq_num, failed_seq_num, storage)
    }

    fn request_resend_impl(
        &mut self,
        too_high_msg_seq_num: SeqNum,
        end_seq_no: SeqNum,
        storage: &impl MessagesStorage,
    ) {
        let begin_seq_no = storage.next_target_msg_seq_num().get();

        if begin_seq_no > end_seq_no {
            return;
        }

        // A recorded range whose end NextNumIn has already passed is fully
        // recovered - drop it so it cannot suppress requests for later
        // gaps (a stale range would otherwise suppress forever, since seq
        // nums only grow).
        if let Some(range) = &self.state.resend_range
            && begin_seq_no > *range.end()
        {
            self.state.resend_range = None;
            self.state.inbound_recovery_target = None;
            self.timers.disarm_inbound_recovery();
        }

        // Suppress only a request fully covered by the still-outstanding
        // one - the peer is already resending that range.
        if let Some(ref range) = self.state.resend_range
            && !self.session_settings.send_redundant_resend_requests
            && begin_seq_no >= *range.start()
            && end_seq_no <= *range.end()
        {
            warn!(
                begin = *range.start(),
                end = *range.end(),
                too_high = too_high_msg_seq_num,
                "ResendRequest already sent, suppressing"
            );
            return;
        }

        self.send_resend_request(begin_seq_no, end_seq_no);
        // A redundant, shorter request must not erase the still-missing tail
        // of an earlier drop-and-request range whose messages were not queued.
        let outstanding_end = self
            .state
            .resend_range
            .as_ref()
            .map_or(end_seq_no, |range| end_seq_no.max(*range.end()));
        self.state.resend_range = Some(begin_seq_no..=outstanding_end);
        self.track_inbound_recovery(begin_seq_no);
    }

    pub(super) fn on_resend_request<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        resend_request: ResendRequestBase,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        self.validate_resend_request(msg, header, resend_request, storage, handler)
    }

    pub(super) fn process_resend_request<S: MessagesStorage>(
        &mut self,
        msg_seq_num: SeqNum,
        resend_request: ResendRequestBase,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        let begin_seq_no = resend_request.begin_seq_no;
        let end_seq_no = resend_request.end_seq_no;

        // Normalize end_seq_no: 0 means "everything after begin"; an end
        // at or beyond our next sender seq num is clamped. Both become
        // next_sender-1.
        let next_sender = storage.next_sender_msg_seq_num().get();
        let adjusted_end = if end_seq_no == 0 || end_seq_no >= next_sender {
            next_sender - 1
        } else {
            end_seq_no
        };

        // A begin at or above our sender counter asks for messages we never
        // sent. The value is well-formed, and a peer that outlived our
        // storage produces it legitimately, so it is not a Reject - but
        // the resulting range is empty and the peer gets nothing back.
        // Say so, or the condition passes unrecorded on both sides.
        if begin_seq_no >= next_sender {
            warn!(
                "ResendRequest BeginSeqNo<7> {begin_seq_no} at or above next sender \
                 seq num {next_sender} - nothing to retransmit"
            );
        }

        info!("Received ResendRequest FROM: {begin_seq_no} TO: {adjusted_end}");
        if begin_seq_no <= adjusted_end {
            self.pending_resends.push_back(begin_seq_no..=adjusted_end);
        }

        // Manual too-high check - `validate_resend_request` skipped it during
        // the validation phase. `apply_processing_outcome` handles enqueue
        // and ResendRequest
        // for the gap.
        let next_target = storage.next_target_msg_seq_num().get();
        if msg_seq_num > next_target {
            return Ok(HandlerResult::Enqueue);
        }

        if next_target == msg_seq_num {
            self.advance_target(storage)?;
        }

        Ok(HandlerResult::Handled)
    }

    pub(super) fn on_sequence_reset<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        msg: &M,
        header: &HeaderBase<'_>,
        sequence_reset: SequenceResetBase,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<HandlerResult>, FatalError> {
        self.validate_sequence_reset(msg, header, sequence_reset, storage, handler)
    }

    pub(super) fn process_sequence_reset<S: MessagesStorage>(
        &mut self,
        sequence_reset: SequenceResetBase,
        storage: &mut S,
    ) -> Result<HandlerResult, FatalError> {
        let new_seq_no = sequence_reset.new_seq_no;
        let next_target = storage.next_target_msg_seq_num().get();

        if let Some(raised_target) =
            NonZeroSeqNum::new(new_seq_no).filter(|n| n.get() > next_target)
        {
            info!("Set next target MsgSeqNo to {raised_target}");
            storage
                .set_next_target_msg_seq_num(raised_target)
                .map_err(|error| {
                    error!(%raised_target, "Failed to raise incoming sequence number");
                    self.fail_storage("set_next_target_msg_seq_num", &error)
                })?;
            self.discard_queued_below(raised_target.get());
            self.track_inbound_recovery(raised_target.get());
        } else {
            // Reset (123=N) with NewSeqNo == NextNumIn: accept, warning only.
            warn!("SequenceReset-Reset with NewSeqNo({new_seq_no}) == NextNumIn; accepting");
        }

        Ok(HandlerResult::Handled)
    }

    /// Should this message be gap-filled during resend? Returns true
    /// for admin messages except Reject.
    fn resend_as_gap_fill(&self, msg: &M) -> bool {
        msg.msg_cat() == MsgCat::Admin && msg.msg_type() != MsgTypeBase::Reject
    }

    /// Accumulate a seq num into the current gap-fill range.
    fn accumulate_resend_gap(&mut self, seq_num: SeqNum) {
        match &mut self.gap_fill_range {
            Some((_begin, end)) => *end = seq_num,
            None => self.gap_fill_range = Some((seq_num, seq_num)),
        }
    }

    /// Whether skipped messages await a gap-fill response.
    pub(super) fn has_accumulated_resend_gap(&self) -> bool {
        self.gap_fill_range.is_some()
    }

    /// Serialize a `SequenceReset`-GapFill into the transient arena.
    fn write_gap_fill_to_transient(
        &mut self,
        msg_seq_num: SeqNum,
        new_seq_no: SeqNum,
        poss_dup_flag: Option<bool>,
    ) -> Result<Range<usize>, FatalError> {
        let gap_fill = build_gap_fill::<M>(
            &self.session_id,
            msg_seq_num,
            new_seq_no,
            poss_dup_flag,
            self.session_settings.time_precision,
        );
        self.write_transient(|buf| gap_fill.serialize(buf))
            .map_err(|error| {
                error!(
                    msg_seq_num,
                    new_seq_no, "Failed to serialize resend gap fill"
                );
                self.fail_storage("gap_fill_serialize", &error)
            })
    }

    /// Flush any accumulated gap-fill range as a SequenceReset-GapFill
    /// written to the transient arena and pushed as `PendingOutput::Transient`.
    /// No-op if no gap is accumulating. Serialization failure is fatal.
    fn flush_resend_gap(&mut self) -> Result<(), FatalError> {
        self.ensure_healthy()?;
        let Some((begin, end)) = self.gap_fill_range.take() else {
            return Ok(());
        };

        // Ranges end at next_sender - 1, at most MAX - 1. MAX is a valid
        // NewSeqNo for skipping the final usable message, never a MsgSeqNum
        // allocated by this engine.
        let new_seq_no = end + 1;
        debug!("Resending messages from {begin} to {end} as gap fill (NewSeqNo={new_seq_no})");

        let range = self.write_gap_fill_to_transient(begin, new_seq_no, Some(true))?;
        self.output.push_back(PendingOutput::Transient(range));
        Ok(())
    }

    /// Ensure `active_resend` holds a non-empty range, promoting from
    /// `pending_resends` as needed, and return its current `(seq_num, end)`.
    fn current_resend_slot(&mut self) -> Option<(SeqNum, SeqNum)> {
        loop {
            if let Some(range) = &self.state.active_resend {
                let start = *range.start();
                let end = *range.end();
                if start <= end {
                    return Some((start, end));
                }
                self.state.active_resend = None;
            }
            self.state.active_resend = Some(self.pending_resends.pop_front()?);
        }
    }

    /// Advance `active_resend` past `seq_num`, flushing any trailing
    /// accumulated gap-fill when the active range finishes.
    fn advance_resend_cursor(
        &mut self,
        seq_num: SeqNum,
        range_end: SeqNum,
    ) -> Result<(), FatalError> {
        if seq_num < range_end {
            self.state.active_resend = Some((seq_num + 1)..=range_end);
        } else {
            self.state.active_resend = None;
            if self.gap_fill_range.is_some() {
                self.flush_resend_gap()?;
            }
        }
        Ok(())
    }

    /// Prepare the next outgoing resend slot.
    ///
    /// Automatically promotes queued ranges from `pending_resends`. When
    /// history is disabled (`!persist_messages`), accumulates the gap, advances
    /// the cursor, flushes any trailing gap-fill at range end, and returns
    /// [`ResendStep::Advanced`] without touching storage.
    pub(crate) fn next_resend_step(&mut self) -> Result<ResendStep, FatalError> {
        self.ensure_healthy()?;
        if self.expire_terminating_timeouts() {
            return Ok(ResendStep::Done);
        }
        let Some((seq_num, range_end)) = self.current_resend_slot() else {
            return Ok(ResendStep::Done);
        };

        if !self.session_settings.persist_messages {
            self.accumulate_resend_gap(seq_num);
            self.advance_resend_cursor(seq_num, range_end)?;
            return Ok(ResendStep::Advanced);
        }

        let (Some(seq), Some(end)) = (NonZeroSeqNum::new(seq_num), NonZeroSeqNum::new(range_end))
        else {
            return Err(self.fail_storage("replay range", &"zero sequence number"));
        };
        Ok(ResendStep::Fetch { seq, end })
    }

    /// Complete a [`ResendStep::Fetch`] with the stored message bytes.
    ///
    /// Decodes the stored message once, applies gap-fill policy, flushes any
    /// preceding accumulated gap-fill and serializes the PossDup retransmission
    /// into the transient arena in the same step when resending, advances the
    /// resend cursor, and flushes any trailing gap-fill if the active range
    /// just completed. Decoding or serialization failure is fatal; the stored
    /// bytes remain unchanged.
    pub(crate) fn process_resend_bytes<H: SessionHandler<M>>(
        &mut self,
        msg_bytes: &[u8],
        handler: &mut H,
    ) -> Result<(), FatalError> {
        self.ensure_healthy()?;
        let Some(range) = &self.state.active_resend else {
            return Ok(());
        };
        let seq_num = *range.start();
        let range_end = *range.end();

        let mut msg = M::from_bytes(msg_bytes).map_err(|error| {
            error!(%error, seq_num, operation = "decode replay", "failed to decode stored message");
            self.fail_storage("decode replay", &error)
        })?;

        if self.resend_as_gap_fill(&msg) || handler.should_gap_fill(&msg) {
            self.accumulate_resend_gap(seq_num);
        } else {
            if self.gap_fill_range.is_some() {
                self.flush_resend_gap()?;
            }
            msg.set_orig_sending_time(Some(msg.sending_time()));
            msg.set_sending_time(UtcTimestamp::now(self.session_settings.time_precision));
            msg.set_poss_dup_flag(Some(true));
            let range = self
                .write_transient(|buf| msg.serialize(buf))
                .map_err(|error| {
                    error!(
                        seq_num,
                        %error,
                        "Failed to serialize stored message for resend"
                    );
                    self.fail_storage("replay_serialize", &error)
                })?;
            self.output.push_back(PendingOutput::Transient(range));
        }

        self.advance_resend_cursor(seq_num, range_end)
    }

    /// Take the next queued out-of-order message after gap recovery.
    /// Returns None when the queue is empty or the next message's
    /// seq num hasn't been reached yet.
    pub(crate) fn next_queued_message<S: MessagesStorage, H: SessionHandler<M>>(
        &mut self,
        storage: &mut S,
        handler: &mut H,
    ) -> Result<Option<InputResult<M>>, FatalError> {
        self.ensure_healthy()?;
        if self.expire_terminating_timeouts() {
            return Ok(None);
        }

        let next_target = storage.next_target_msg_seq_num().get();
        let Some(msg) = self.state.queue.remove(&next_target) else {
            return Ok(None);
        };

        // Logon and ResendRequest were processed or deliberately ignored at
        // initial receipt (a replayed reset Logon) - just consume the number.
        let msg_type = msg.msg_type();
        if msg_type == MsgTypeBase::Logon || msg_type == MsgTypeBase::ResendRequest {
            self.advance_target(storage)?;
            self.finish_input_step(storage);
            return Ok(Some(InputResult::Handled));
        }

        // All other messages: re-dispatch through on_input.
        Ok(Some(self.on_input(msg, storage, handler)?))
    }
}
