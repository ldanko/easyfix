//! Synchronous session timer state and deadline calculation.
//!
//! Owns all protocol and keep-alive deadlines as plain [`Instant`]s on the
//! configured [`TimerBackend`] clock, with no async futures or timer handles.

use std::time::{Duration, Instant};

use crate::io::time::TimerBackend;

#[cfg(test)]
mod tests;

/// Keep-alive suppression during pre-logon, running-session reset, or
/// peer-close wait.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum KeepAliveHold {
    /// Keep-alive input/grace and output timers are active whenever
    /// `heartbeat_interval` is `Some`.
    #[default]
    None,
    /// Running-reset barrier (`AwaitingProbe`): hold keep-alive input/grace
    /// probes while keeping regular outbound Heartbeats active.
    InputOnly,
    /// Pre-logon, satisfied reset barrier (`ProbeSatisfied`), `ResetSent`, or
    /// `LogoutAcknowledged`: hold all keep-alive timers.
    All,
}

/// Compute the inbound silence threshold (`1.2 * interval`) without
/// floating-point conversion or arithmetic overflow.
fn input_timeout_for(interval: Duration) -> Duration {
    interval.saturating_add(interval / 5)
}

fn deadline_after(now: Instant, budget: Duration) -> Option<Instant> {
    now.checked_add(budget)
}

pub(super) struct SessionTimers {
    time: TimerBackend,
    heartbeat_interval: Option<Duration>,
    input_timeout: Option<Duration>,
    keep_alive_hold: KeepAliveHold,
    in_grace: bool,
    logout_written: bool,
    peer_close_written: bool,
    logon: Option<Instant>,
    logout: Option<Instant>,
    peer_close: Option<Instant>,
    reset: Option<Instant>,
    inbound_recovery: Option<Instant>,
    input: Option<Instant>,
    grace: Option<Instant>,
    output: Option<Instant>,
    prev_sends_held: bool,
    sends_released_at: Option<Instant>,
}

impl SessionTimers {
    /// Construct initial pre-logon timer state with `logon` seeded from
    /// `logon_budget` and keep-alive held until establishment or `LogoutSent`.
    pub(super) fn new(
        heartbeat_interval: Option<Duration>,
        logon_budget: Duration,
        time: TimerBackend,
    ) -> Self {
        let now = time.now();
        let heartbeat_interval = heartbeat_interval.filter(|d| !d.is_zero());
        let input_timeout = heartbeat_interval.map(input_timeout_for);
        Self {
            time,
            heartbeat_interval,
            input_timeout,
            keep_alive_hold: KeepAliveHold::All,
            in_grace: false,
            logout_written: false,
            peer_close_written: false,
            logon: deadline_after(now, logon_budget),
            logout: None,
            peer_close: None,
            reset: None,
            inbound_recovery: None,
            input: None,
            grace: None,
            output: None,
            prev_sends_held: false,
            sends_released_at: None,
        }
    }

    pub(super) fn now(&self) -> Instant {
        self.time.now()
    }

    /// Earliest armed finite deadline across all session timers.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        [
            self.logon,
            self.logout,
            self.peer_close,
            self.reset,
            self.inbound_recovery,
            self.input,
            self.grace,
            self.output,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Apply the negotiated `heartbeat_interval`, disarm `logon` and `reset`,
    /// clear any outstanding `grace` deadline, and arm fresh `input` and
    /// `output` keep-alive deadlines from `now`.
    pub(super) fn enter_established(&mut self, heartbeat_interval: Option<Duration>) {
        let now = self.time.now();
        self.heartbeat_interval = heartbeat_interval.filter(|d| !d.is_zero());
        self.input_timeout = self.heartbeat_interval.map(input_timeout_for);
        self.keep_alive_hold = KeepAliveHold::None;
        self.in_grace = false;
        self.logon = None;
        self.reset = None;
        self.grace = None;
        self.input = self.input_timeout.and_then(|d| deadline_after(now, d));
        self.output = self.heartbeat_interval.and_then(|d| deadline_after(now, d));
    }

    /// Transition to `LogoutSent`: disarm `logon` and `reset` and ensure
    /// keep-alive is armed without extending already-running deadlines.
    pub(super) fn enter_logout_sent(&mut self, has_grace_probes: bool) {
        let now = self.time.now();
        self.logon = None;
        self.reset = None;
        self.restore_keep_alive_at(now, has_grace_probes);
    }

    /// Arm the `Logout` response deadline idempotently once our `Logout<5>` has
    /// been written. Subsequent admin flushes do not extend an existing budget.
    pub(super) fn mark_logout_written(&mut self, budget: Duration) {
        if !self.logout_written {
            self.logout_written = true;
            self.logout = deadline_after(self.time.now(), budget);
        }
    }

    /// Transition to `LogoutAcknowledged`: disarm keep-alive, `logon`, `logout`,
    /// `reset`, and `inbound_recovery`. The `peer_close` budget stays unarmed
    /// until the `Logout<5>` acknowledgement has been written via
    /// [`Self::mark_peer_close_written`].
    pub(super) fn enter_logout_acknowledged(&mut self) {
        self.keep_alive_hold = KeepAliveHold::All;
        self.in_grace = false;
        self.logon = None;
        self.logout = None;
        self.logout_written = false;
        self.peer_close = None;
        self.peer_close_written = false;
        self.reset = None;
        self.inbound_recovery = None;
        self.input = None;
        self.grace = None;
        self.output = None;
    }

    /// Arm the peer-close deadline idempotently once our `Logout<5>`
    /// acknowledgement has been written (Test Cases Scenario 13(b)).
    pub(super) fn mark_peer_close_written(&mut self, budget: Duration) {
        if !self.peer_close_written {
            self.peer_close_written = true;
            self.peer_close = deadline_after(self.time.now(), budget);
        }
    }

    /// Start a running-session reset `TestRequest` barrier: arm `reset` with
    /// `budget` and hold keep-alive `input`/`grace` while leaving `output`
    /// active on the old numbering.
    pub(super) fn begin_reset_probe(&mut self, budget: Duration) {
        let now = self.time.now();
        self.reset = deadline_after(now, budget);
        self.keep_alive_hold = KeepAliveHold::InputOnly;
        self.input = None;
        self.grace = None;
    }

    /// Hold `output` in addition to `input`/`grace` once the reset probe is
    /// satisfied while waiting for old-epoch work to drain.
    pub(super) fn hold_all_keep_alive(&mut self) {
        self.keep_alive_hold = KeepAliveHold::All;
        self.input = None;
        self.grace = None;
        self.output = None;
    }

    /// Transition from `ProbeSatisfied` to `ResetSent`: keep all keep-alive and
    /// recovery timers disarmed and start the reset `Logon` acknowledgement
    /// budget from `now`.
    pub(super) fn enter_reset_sent(&mut self, ack_budget: Duration) {
        let now = self.time.now();
        self.keep_alive_hold = KeepAliveHold::All;
        self.in_grace = false;
        self.input = None;
        self.grace = None;
        self.output = None;
        self.inbound_recovery = None;
        self.reset = deadline_after(now, ack_budget);
    }

    /// Cancel a pending running-session reset barrier, restoring keep-alive
    /// when remaining in an active established session.
    pub(super) fn cancel_reset_probe(&mut self, restore_keep_alive: bool, has_grace_probes: bool) {
        self.reset = None;
        if restore_keep_alive {
            let now = self.time.now();
            self.restore_keep_alive_at(now, has_grace_probes);
        }
    }

    /// Arm or refresh the inbound gap-recovery progress deadline from `now`.
    pub(super) fn arm_inbound_recovery(&mut self, budget: Duration) {
        self.inbound_recovery = deadline_after(self.time.now(), budget);
    }

    /// Clear the inbound gap-recovery progress deadline.
    pub(super) fn disarm_inbound_recovery(&mut self) {
        self.inbound_recovery = None;
    }

    /// Restart inbound-idle detection after non-garbled input. Leaves an
    /// active `TestRequest` grace deadline untouched.
    pub(super) fn on_input_received(&mut self) {
        if self.keep_alive_hold == KeepAliveHold::None && !self.in_grace {
            let now = self.time.now();
            self.input = self.input_timeout.and_then(|d| deadline_after(now, d));
        }
    }

    /// Restart outbound-idle detection after bytes are written to the transport.
    pub(super) fn on_output_written(&mut self) {
        if matches!(
            self.keep_alive_hold,
            KeepAliveHold::None | KeepAliveHold::InputOnly
        ) {
            let now = self.time.now();
            self.output = self.heartbeat_interval.and_then(|d| deadline_after(now, d));
        }
    }

    /// Switch keep-alive from `input` to `grace` (or rearm `grace` for an
    /// additional probe) anchored at `now`.
    pub(super) fn enter_grace_period_at(&mut self, now: Instant) {
        self.in_grace = true;
        self.input = None;
        if self.keep_alive_hold == KeepAliveHold::None {
            self.grace = self.input_timeout.and_then(|d| deadline_after(now, d));
        }
    }

    /// Switch keep-alive back from `grace` to `input` once all outstanding
    /// `TestRequest` probes have been answered.
    pub(super) fn exit_grace_period(&mut self) {
        self.in_grace = false;
        self.grace = None;
        if self.keep_alive_hold == KeepAliveHold::None {
            let now = self.time.now();
            self.input = self.input_timeout.and_then(|d| deadline_after(now, d));
        }
    }

    /// Update the held-sends state and report whether the post-release lag-cap
    /// grace window (`max_outbound_lag`) is currently active.
    pub(super) fn in_send_grace(
        &mut self,
        sends_held: bool,
        max_outbound_lag: Option<Duration>,
    ) -> bool {
        let now = self.time.now();
        if self.prev_sends_held && !sends_held {
            self.sends_released_at = Some(now);
        }
        self.prev_sends_held = sends_held;
        !sends_held
            && max_outbound_lag
                .zip(self.sends_released_at)
                .is_some_and(|(max, released_at)| now.saturating_duration_since(released_at) < max)
    }

    pub(super) fn take_expired_logon(&mut self, now: Instant) -> bool {
        Self::take_if_expired(&mut self.logon, now)
    }

    pub(super) fn take_expired_logout(&mut self, now: Instant) -> bool {
        Self::take_if_expired(&mut self.logout, now)
    }

    pub(super) fn take_expired_peer_close(&mut self, now: Instant) -> bool {
        Self::take_if_expired(&mut self.peer_close, now)
    }

    pub(super) fn take_expired_reset(&mut self, now: Instant) -> bool {
        Self::take_if_expired(&mut self.reset, now)
    }

    pub(super) fn take_expired_inbound_recovery(&mut self, now: Instant) -> bool {
        Self::take_if_expired(&mut self.inbound_recovery, now)
    }

    pub(super) fn take_expired_input_or_grace(&mut self, now: Instant) -> bool {
        let expired =
            self.input.is_some_and(|at| now >= at) || self.grace.is_some_and(|at| now >= at);
        if expired {
            if self.in_grace {
                self.input = None;
                self.grace = self.input_timeout.and_then(|d| deadline_after(now, d));
            } else {
                self.grace = None;
                self.input = self.input_timeout.and_then(|d| deadline_after(now, d));
            }
        }
        expired
    }

    pub(super) fn take_expired_output(&mut self, now: Instant) -> bool {
        if self.output.is_some_and(|at| now >= at) {
            self.output = self.heartbeat_interval.and_then(|d| deadline_after(now, d));
            true
        } else {
            false
        }
    }

    fn restore_keep_alive_at(&mut self, now: Instant, has_grace_probes: bool) {
        self.keep_alive_hold = KeepAliveHold::None;
        self.in_grace = has_grace_probes;
        if has_grace_probes {
            self.input = None;
            if self.grace.is_none() {
                self.grace = self.input_timeout.and_then(|d| deadline_after(now, d));
            }
        } else {
            self.grace = None;
            if self.input.is_none() {
                self.input = self.input_timeout.and_then(|d| deadline_after(now, d));
            }
        }
        if self.output.is_none() {
            self.output = self.heartbeat_interval.and_then(|d| deadline_after(now, d));
        }
    }

    fn take_if_expired(slot: &mut Option<Instant>, now: Instant) -> bool {
        if slot.is_some_and(|at| now >= at) {
            *slot = None;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(in crate::engine) fn logon_deadline(&self) -> Option<Instant> {
        self.logon
    }

    #[cfg(test)]
    pub(in crate::engine) fn logout_deadline(&self) -> Option<Instant> {
        self.logout
    }

    #[cfg(test)]
    pub(in crate::engine) fn peer_close_deadline(&self) -> Option<Instant> {
        self.peer_close
    }

    #[cfg(test)]
    pub(in crate::engine) fn reset_deadline(&self) -> Option<Instant> {
        self.reset
    }

    #[cfg(test)]
    pub(in crate::engine) fn inbound_recovery_deadline(&self) -> Option<Instant> {
        self.inbound_recovery
    }

    #[cfg(test)]
    pub(in crate::engine) fn input_deadline(&self) -> Option<Instant> {
        self.input
    }

    #[cfg(test)]
    pub(in crate::engine) fn grace_deadline(&self) -> Option<Instant> {
        self.grace
    }

    #[cfg(test)]
    pub(in crate::engine) fn active_input_deadline(&self) -> Option<Instant> {
        self.grace.or(self.input)
    }

    #[cfg(test)]
    pub(in crate::engine) fn output_deadline(&self) -> Option<Instant> {
        self.output
    }
}
