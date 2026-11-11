//! Synchronous session timer state and deadline calculation.
//!
//! Owns all protocol and keep-alive deadlines as plain [`Instant`]s on the
//! configured [`TimerBackend`] clock, with no async futures or timer handles.

use std::time::{Duration, Instant};

use crate::io::time::TimerBackend;

/// Mutually exclusive one-shot protocol wait (`Logon`, `Reset`, `Logout`, or
/// post-`Logout` peer close).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProtocolTimer {
    /// No handshake, reset, logout, or peer-close wait is active.
    Unarmed,
    /// `LogoutSent` or `LogoutAcknowledged`: awaiting transport flush of our
    /// `Logout<5>` before arming its response or peer-close budget.
    AwaitingWrite,
    /// Armed one-shot deadline (`None` when the budget overflows [`Instant`],
    /// representing an unlimited wait).
    Armed(Option<Instant>),
}

/// Compute `1.2 * interval` without floating-point conversion or overflow.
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
    protocol: ProtocolTimer,
    inbound_recovery: Option<Instant>,
    inbound_idle: Option<Instant>,
    outbound_idle: Option<Instant>,
    prev_sends_held: bool,
    sends_released_at: Option<Instant>,
}

impl SessionTimers {
    /// Construct initial pre-logon timer state with the handshake budget armed
    /// and keep-alive disarmed until establishment or `LogoutSent`.
    pub(super) fn new(
        heartbeat_interval: Option<Duration>,
        logon_budget: Duration,
        time: TimerBackend,
    ) -> Self {
        let now = time.now();
        let heartbeat_interval = heartbeat_interval.filter(|d| !d.is_zero());
        Self {
            time,
            heartbeat_interval,
            input_timeout: heartbeat_interval.map(input_timeout_for),
            protocol: ProtocolTimer::Armed(deadline_after(now, logon_budget)),
            inbound_recovery: None,
            inbound_idle: None,
            outbound_idle: None,
            prev_sends_held: false,
            sends_released_at: None,
        }
    }

    pub(super) fn now(&self) -> Instant {
        self.time.now()
    }

    pub(super) fn protocol_deadline(&self) -> Option<Instant> {
        match self.protocol {
            ProtocolTimer::Armed(at) => at,
            ProtocolTimer::Unarmed | ProtocolTimer::AwaitingWrite => None,
        }
    }

    /// Earliest armed finite deadline across all session timers.
    pub(super) fn next_deadline(&self) -> Option<Instant> {
        [
            self.protocol_deadline(),
            self.inbound_recovery,
            self.inbound_idle,
            self.outbound_idle,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Apply negotiated `heartbeat_interval`, disarm any handshake or reset
    /// budget, and arm fresh keep-alive deadlines from `now`.
    pub(super) fn enter_established(&mut self, heartbeat_interval: Option<Duration>) {
        let now = self.time.now();
        self.heartbeat_interval = heartbeat_interval.filter(|d| !d.is_zero());
        self.input_timeout = self.heartbeat_interval.map(input_timeout_for);
        self.protocol = ProtocolTimer::Unarmed;
        self.inbound_idle = self.input_timeout.and_then(|d| deadline_after(now, d));
        self.outbound_idle = self.heartbeat_interval.and_then(|d| deadline_after(now, d));
    }

    /// Enter `LogoutSent`: await `Logout<5>` write before arming its response
    /// budget, and when `arm_keep_alive` is true arm missing keep-alive slots
    /// without extending running ones.
    pub(super) fn enter_logout_sent(&mut self, arm_keep_alive: bool) {
        let now = self.time.now();
        self.protocol = ProtocolTimer::AwaitingWrite;
        if !arm_keep_alive {
            return;
        }
        if self.inbound_idle.is_none() {
            self.inbound_idle = self.input_timeout.and_then(|d| deadline_after(now, d));
        }
        if self.outbound_idle.is_none() {
            self.outbound_idle = self.heartbeat_interval.and_then(|d| deadline_after(now, d));
        }
    }

    /// Enter `LogoutAcknowledged`: disarm keep-alive and recovery timers and
    /// await our `Logout<5>` acknowledgement write.
    pub(super) fn enter_logout_acknowledged(&mut self) {
        self.protocol = ProtocolTimer::AwaitingWrite;
        self.inbound_recovery = None;
        self.hold_all_keep_alive();
    }

    /// Arm the `Logout` response or peer-close budget idempotently once written.
    pub(super) fn mark_protocol_written(&mut self, budget: Duration) {
        if self.protocol == ProtocolTimer::AwaitingWrite {
            self.protocol = ProtocolTimer::Armed(deadline_after(self.time.now(), budget));
        }
    }

    /// Arm the reset preparation budget and hold inbound keep-alive while
    /// leaving outbound heartbeats active on the old numbering.
    pub(super) fn begin_reset_probe(&mut self, budget: Duration) {
        self.protocol = ProtocolTimer::Armed(deadline_after(self.time.now(), budget));
        self.inbound_idle = None;
    }

    pub(super) fn hold_all_keep_alive(&mut self) {
        self.inbound_idle = None;
        self.outbound_idle = None;
    }

    /// Enter `ResetSent`: keep keep-alive and recovery disarmed and start the
    /// reset `Logon` acknowledgement budget.
    pub(super) fn enter_reset_sent(&mut self, ack_budget: Duration) {
        self.protocol = ProtocolTimer::Armed(deadline_after(self.time.now(), ack_budget));
        self.inbound_recovery = None;
        self.hold_all_keep_alive();
    }

    pub(super) fn disarm_protocol(&mut self) {
        self.protocol = ProtocolTimer::Unarmed;
    }

    pub(super) fn arm_inbound_recovery(&mut self, budget: Duration) {
        self.inbound_recovery = deadline_after(self.time.now(), budget);
    }

    pub(super) fn disarm_inbound_recovery(&mut self) {
        self.inbound_recovery = None;
    }

    pub(super) fn rearm_inbound_idle(&mut self) {
        self.rearm_inbound_idle_at(self.time.now());
    }

    pub(super) fn rearm_inbound_idle_at(&mut self, now: Instant) {
        self.inbound_idle = self.input_timeout.and_then(|d| deadline_after(now, d));
    }

    pub(super) fn rearm_outbound_idle(&mut self) {
        let now = self.time.now();
        self.outbound_idle = self.heartbeat_interval.and_then(|d| deadline_after(now, d));
    }

    /// Update held-sends state and report whether the post-release
    /// `max_outbound_lag` grace window is active.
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

    pub(super) fn take_expired_protocol(&mut self, now: Instant) -> bool {
        let expired = matches!(self.protocol, ProtocolTimer::Armed(Some(at)) if now >= at);
        if expired {
            self.protocol = ProtocolTimer::Unarmed;
        }
        expired
    }

    pub(super) fn take_expired_inbound_recovery(&mut self, now: Instant) -> bool {
        self.inbound_recovery.take_if(|at| now >= *at).is_some()
    }

    pub(super) fn take_expired_inbound_idle(&mut self, now: Instant) -> bool {
        let expired = self.inbound_idle.is_some_and(|at| now >= at);
        if expired {
            self.rearm_inbound_idle_at(now);
        }
        expired
    }

    pub(super) fn take_expired_outbound_idle(&mut self, now: Instant) -> bool {
        let expired = self.outbound_idle.is_some_and(|at| now >= at);
        if expired {
            self.outbound_idle = self.heartbeat_interval.and_then(|d| deadline_after(now, d));
        }
        expired
    }
}
