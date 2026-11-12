use std::time::{Duration, Instant};

use easyfix_core::basic_types::Int;
use tokio::time;

use super::{SessionTimers, input_timeout_for};
use crate::io::time::TimerBackend;

#[test]
fn input_timeout_scales_cleanly_without_float_loss_or_overflow() {
    assert_eq!(
        input_timeout_for(Duration::from_secs(1)),
        Duration::from_millis(1200)
    );
    assert_eq!(
        input_timeout_for(Duration::from_secs(30)),
        Duration::from_secs(36)
    );
    assert_eq!(
        input_timeout_for(Duration::from_secs(45)),
        Duration::from_secs(54)
    );
    assert_eq!(input_timeout_for(Duration::MAX), Duration::MAX);
}

#[tokio::test(start_paused = true)]
async fn overflowing_budgets_and_huge_heart_bt_int_leave_deadlines_unarmed() {
    let huge_hb = Duration::from_secs(Int::MAX.unsigned_abs());
    let mut timers = SessionTimers::new(Some(huge_hb), Duration::MAX, TimerBackend::Tokio);
    assert!(timers.logon_deadline().is_none());
    assert!(timers.next_deadline().is_none());
    assert!(!timers.take_expired_logon(timers.now()));

    timers.enter_established(Some(huge_hb));
    assert!(timers.input_deadline().is_none());
    assert!(timers.output_deadline().is_none());
    assert!(timers.next_deadline().is_none());

    timers.on_input_received();
    timers.on_output_written();
    timers.enter_grace_period_at(timers.now());
    assert!(timers.grace_deadline().is_none());

    timers.arm_inbound_recovery(Duration::MAX);
    assert!(timers.inbound_recovery_deadline().is_none());

    timers.begin_reset_probe(Duration::MAX);
    assert!(timers.reset_deadline().is_none());
    timers.enter_reset_sent(Duration::MAX);
    assert!(timers.reset_deadline().is_none());

    timers.enter_logout_sent(false);
    timers.mark_logout_written(Duration::MAX);
    assert!(timers.logout_deadline().is_none());
    // Idempotent even when the first budget overflowed to None: a later call
    // with a finite budget must not overwrite the already-written state.
    timers.mark_logout_written(Duration::from_secs(5));
    assert!(timers.logout_deadline().is_none());

    timers.enter_logout_acknowledged();
    assert!(timers.peer_close_deadline().is_none());
    timers.mark_peer_close_written(Duration::MAX);
    assert!(timers.peer_close_deadline().is_none());
    timers.mark_peer_close_written(Duration::from_secs(5));
    assert!(timers.peer_close_deadline().is_none());
    assert!(timers.next_deadline().is_none());
    assert!(!timers.take_expired_peer_close(timers.now()));
}

#[tokio::test(start_paused = true)]
async fn enter_established_refreshes_negotiated_heartbeat_interval() {
    let mut timers = SessionTimers::new(
        Some(Duration::from_secs(60)),
        Duration::from_secs(10),
        TimerBackend::Tokio,
    );
    let t0 = timers.now();
    assert_eq!(timers.logon_deadline(), Some(t0 + Duration::from_secs(10)));
    assert!(timers.input_deadline().is_none());
    assert!(timers.output_deadline().is_none());

    // Pre-logon activity does not arm keep-alive timers.
    timers.on_input_received();
    timers.on_output_written();
    assert!(timers.input_deadline().is_none());
    assert!(timers.output_deadline().is_none());

    time::advance(Duration::from_secs(3)).await;
    let t1 = timers.now();
    timers.enter_established(Some(Duration::from_secs(5)));
    assert!(timers.logon_deadline().is_none());
    assert_eq!(timers.output_deadline(), Some(t1 + Duration::from_secs(5)));
    assert_eq!(timers.input_deadline(), Some(t1 + Duration::from_secs(6)));
    assert_eq!(timers.next_deadline(), Some(t1 + Duration::from_secs(5)));

    // Negotiated HeartBtInt=0 (None or Duration::ZERO) disables keep-alive.
    timers.enter_established(None);
    assert!(timers.input_deadline().is_none());
    assert!(timers.output_deadline().is_none());
    assert!(timers.next_deadline().is_none());

    timers.enter_established(Some(Duration::ZERO));
    assert!(timers.input_deadline().is_none());
    assert!(timers.output_deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn grace_deadline_ignores_ordinary_input_and_restores_input_when_cleared() {
    let mut timers = SessionTimers::new(
        Some(Duration::from_secs(10)),
        Duration::from_secs(10),
        TimerBackend::Tokio,
    );
    timers.enter_established(Some(Duration::from_secs(10)));
    let start = timers.now();

    time::advance(Duration::from_secs(12)).await;
    let probe_at = timers.now();
    assert!(timers.take_expired_input_or_grace(probe_at));
    timers.enter_grace_period_at(probe_at);
    let expected_grace = start + Duration::from_secs(24);
    assert!(timers.input_deadline().is_none());
    assert_eq!(timers.grace_deadline(), Some(expected_grace));

    // Non-matching inbound traffic must not extend the grace deadline.
    time::advance(Duration::from_secs(5)).await;
    timers.on_input_received();
    assert!(timers.input_deadline().is_none());
    assert_eq!(timers.grace_deadline(), Some(expected_grace));

    // Answering the probe switches back to `input` anchored at `now`.
    let answered_at = timers.now();
    timers.exit_grace_period();
    assert!(timers.grace_deadline().is_none());
    assert_eq!(
        timers.input_deadline(),
        Some(answered_at + Duration::from_secs(12))
    );
}

#[tokio::test(start_paused = true)]
async fn simultaneous_input_and_output_expiry_delivers_both_and_rearms_strictly_ahead() {
    let mut timers = SessionTimers::new(
        Some(Duration::from_secs(30)),
        Duration::from_secs(10),
        TimerBackend::Tokio,
    );
    timers.enter_established(Some(Duration::from_secs(30)));

    // Jump past both output (30s) and input (36s) at once, plus an extra 5s
    // processing delay so periodic rearm from `now` is observable.
    time::advance(Duration::from_secs(41)).await;
    let now = timers.now();

    assert!(timers.take_expired_input_or_grace(now));
    assert!(timers.take_expired_output(now));
    assert_eq!(
        timers.output_deadline(),
        Some(now + Duration::from_secs(30))
    );
    assert_eq!(timers.input_deadline(), Some(now + Duration::from_secs(36)));
    assert_eq!(timers.next_deadline(), Some(now + Duration::from_secs(30)));
    assert!(timers.next_deadline().unwrap() > now);
}

#[tokio::test(start_paused = true)]
async fn zero_duration_one_shot_budgets_disarm_on_expiry_without_hot_looping() {
    let mut timers = SessionTimers::new(None, Duration::ZERO, TimerBackend::Tokio);
    let now = timers.now();
    assert_eq!(timers.next_deadline(), Some(now));
    assert!(timers.take_expired_logon(now));
    assert!(timers.next_deadline().is_none());

    timers.enter_established(None);
    timers.arm_inbound_recovery(Duration::ZERO);
    assert_eq!(timers.next_deadline(), Some(now));
    assert!(timers.take_expired_inbound_recovery(now));
    assert!(timers.next_deadline().is_none());

    timers.begin_reset_probe(Duration::ZERO);
    assert_eq!(timers.next_deadline(), Some(now));
    assert!(timers.take_expired_reset(now));
    assert!(timers.next_deadline().is_none());

    timers.enter_logout_sent(false);
    timers.mark_logout_written(Duration::ZERO);
    assert_eq!(timers.next_deadline(), Some(now));
    assert!(timers.take_expired_logout(now));
    assert!(timers.next_deadline().is_none());

    timers.enter_logout_acknowledged();
    assert!(timers.next_deadline().is_none());
    timers.mark_peer_close_written(Duration::ZERO);
    assert_eq!(timers.next_deadline(), Some(now));
    assert!(timers.take_expired_peer_close(now));
    assert!(timers.next_deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn reset_phases_hold_keep_alive_and_restore_on_cancel() {
    let mut timers = SessionTimers::new(
        Some(Duration::from_secs(1)),
        Duration::from_secs(10),
        TimerBackend::Tokio,
    );
    timers.enter_established(Some(Duration::from_secs(1)));

    // Probe barrier holds input/grace while leaving output active.
    timers.begin_reset_probe(Duration::from_secs(30));
    assert!(timers.input_deadline().is_none());
    assert!(timers.output_deadline().is_some());
    timers.on_input_received();
    assert!(timers.input_deadline().is_none());

    // ProbeSatisfied holds output too, and writes do not rearm it.
    timers.hold_all_keep_alive();
    assert!(timers.output_deadline().is_none());
    timers.on_output_written();
    assert!(timers.output_deadline().is_none());

    // Cancelling while still Established restores keep-alive.
    timers.cancel_reset_probe(true, false);
    assert!(timers.reset_deadline().is_none());
    assert!(timers.input_deadline().is_some());
    assert!(timers.output_deadline().is_some());

    // ResetSent keeps short heartbeat timers completely disarmed.
    timers.begin_reset_probe(Duration::from_secs(30));
    timers.enter_reset_sent(Duration::from_secs(10));
    let reset_at = timers.now() + Duration::from_secs(10);
    assert_eq!(timers.next_deadline(), Some(reset_at));
    assert!(timers.input_deadline().is_none());
    assert!(timers.output_deadline().is_none());
}

#[tokio::test(start_paused = true)]
async fn busywait_and_tokio_clocks_stay_independent() {
    time::advance(Duration::from_secs(3600)).await;
    let wall_before = Instant::now();
    let busywait = SessionTimers::new(
        Some(Duration::from_secs(30)),
        Duration::from_secs(60),
        TimerBackend::Busywait,
    );
    let logon_anchor = busywait
        .logon_deadline()
        .unwrap()
        .checked_sub(Duration::from_secs(60))
        .unwrap();
    assert!(logon_anchor >= wall_before && logon_anchor <= Instant::now());

    let tokio_now = TimerBackend::Tokio.now();
    let tokio_timers = SessionTimers::new(
        Some(Duration::from_secs(30)),
        Duration::from_secs(60),
        TimerBackend::Tokio,
    );
    assert_eq!(
        tokio_timers.logon_deadline(),
        Some(tokio_now + Duration::from_secs(60))
    );
}

#[tokio::test(start_paused = true)]
async fn send_grace_grants_one_lag_window_after_held_sends_resume() {
    let mut timers = SessionTimers::new(None, Duration::from_secs(10), TimerBackend::Tokio);
    let lag = Some(Duration::from_secs(5));

    // Not held initially -> no grace window.
    assert!(!timers.in_send_grace(false, lag));

    // Held during recovery/reset -> grace is false while still held.
    assert!(!timers.in_send_grace(true, lag));
    time::advance(Duration::from_secs(20)).await;
    assert!(!timers.in_send_grace(true, lag));

    // Resuming sends opens one `max_outbound_lag` grace window from `now`.
    assert!(timers.in_send_grace(false, lag));
    time::advance(Duration::from_secs(4)).await;
    assert!(timers.in_send_grace(false, lag));

    // Once `max_outbound_lag` elapses, grace ends.
    time::advance(Duration::from_secs(1)).await;
    assert!(!timers.in_send_grace(false, lag));

    // Disabled lag cap never reports grace.
    assert!(!timers.in_send_grace(true, None));
    assert!(!timers.in_send_grace(false, None));
}
