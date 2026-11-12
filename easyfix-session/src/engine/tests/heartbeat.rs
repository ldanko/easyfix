use std::num::NonZeroU8;

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    fix_str,
};

use super::support::{EngineDriver, TimeoutEvent, assert_msg_type};
use crate::{
    application::{EndContext, SessionEndReason},
    initiator::SessionStart,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, as_admin},
};

// --- Heartbeat ---

#[test]
fn on_heartbeat_normal() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::heartbeat(1, None));
    assert!(out.is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

#[test]
fn on_heartbeat_matching_grace_period() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    // First timeout sends a TestRequest probe.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    let AdminBase::TestRequest(ref tr) = as_admin(&out[0]) else {
        panic!("expected TestRequest");
    };
    let test_req_id = tr.test_req_id.clone().into_owned();

    // Matching Heartbeat clears the outstanding probe.
    let out = driver.step_input(test_helpers::heartbeat(1, Some(test_req_id)));
    assert!(out.is_empty());

    // Next timeout probes again instead of escalating to Logout.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());
}

#[test]
fn on_heartbeat_non_matching_grace_period() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);

    // Heartbeat with a different TestReqID leaves the probe outstanding.
    let out = driver.step_input(test_helpers::heartbeat(
        1,
        Some(fix_str!("WRONG_ID").to_owned()),
    ));
    assert!(out.is_empty());

    // Next timeout escalates to Logout because the probe was never answered.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout))
    );
}

// --- TestRequest ---

#[test]
fn on_test_request_normal() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_input(test_helpers::test_request(1, fix_str!("REQ001")));
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    let AdminBase::Heartbeat(hb) = as_admin(&out[0]) else {
        panic!("expected Heartbeat");
    };
    assert_eq!(hb.test_req_id.as_deref(), Some(fix_str!("REQ001")));
}

#[test]
fn on_input_timeout_first_call_sends_test_request() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Input);

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    let AdminBase::TestRequest(tr) = as_admin(&out[0]) else {
        panic!("expected TestRequest");
    };
    assert!(!tr.test_req_id.is_empty());
    assert!(driver.session_end().is_none());
}

#[test]
fn on_input_timeout_grace_period_exceeded_sends_logout() {
    // Default posture = the spec's letter (FIX Session Layer 4.5.5): a
    // single unanswered TestRequest probe terminates the session with
    // Logout + Text.
    let mut driver = EngineDriver::logged_on(SessionSettings::default());

    // First timeout: sends TestRequest.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());

    // Second timeout: probe unanswered (count=1 >= limit=1), sends Logout.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let AdminBase::Logout(logout) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert!(
        logout.text.is_some(),
        "Logout should contain text explaining the timeout"
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout))
    );
}

#[test]
fn on_input_timeout_extra_probe_when_configured() {
    // Operator-configured leniency: two probes before giving up.
    let mut driver = EngineDriver::logged_on(SessionSettings {
        auto_disconnect_after_no_heartbeat: const { NonZeroU8::new(2).unwrap() },
        ..Default::default()
    });

    // First timeout: sends TestRequest.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());

    // Second timeout: sends another TestRequest (count=2, limit=2, not yet exceeded).
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());

    // Third timeout: grace period exceeded (count=2 >= limit=2), sends Logout.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout))
    );
}

#[test]
fn on_input_timeout_unverified_heartbeat_keeps_session_alive() {
    // Nothing but `process_heartbeat` and `process_logon` shrinks the grace
    // set. A session that skipped it with verification off would escalate to
    // Logout at the next timeout even though the peer had answered - and
    // repeat that after every reconnect.
    let mut driver = EngineDriver::logged_on(SessionSettings {
        verify_test_request_id: false,
        ..Default::default()
    });

    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);

    // The peer answers with an id matching nothing, which is the case this
    // mode exists for.
    let out = driver.step_input(test_helpers::heartbeat(
        1,
        Some(fix_str!("WRONG_ID").to_owned()),
    ));
    assert!(out.is_empty());

    // Next timeout probes again instead of logging out.
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());
}

#[test]
fn on_output_timeout_sends_heartbeat_without_test_req_id() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let out = driver.step_timeout(TimeoutEvent::Output);

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    let AdminBase::Heartbeat(hb) = as_admin(&out[0]) else {
        panic!("expected Heartbeat");
    };
    assert!(hb.test_req_id.is_none());
}

/// Neither keep-alive timer may put a message on the wire before the handshake
/// completes. A `TestRequest<1>` or `Heartbeat<0>` sent while the initiator is
/// still awaiting its Logon response asks a peer to answer for a session that
/// does not exist yet - and if our own `Logon<A>` never reached that peer, the
/// probe arrives as its first message, which puts us straight on its disconnect
/// path (FIX Session Layer Section 4.3.1; Test Cases Scenario 2S). An unanswered Logon
/// is `logon_deadline`'s job.
#[test]
fn keep_alive_timers_are_silent_while_awaiting_the_logon_response() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);

    assert!(
        driver.step_timeout(TimeoutEvent::Input).is_empty(),
        "nothing may follow the Logon request until the peer answers it"
    );
    assert!(
        driver.step_timeout(TimeoutEvent::Output).is_empty(),
        "nothing may follow the Logon request until the peer answers it"
    );
    assert!(driver.session_end().is_none());

    // Once established, the first input timeout still starts a fresh probe
    // rather than escalating - proving nothing was registered pre-logon.
    assert!(
        driver
            .step_input(test_helpers::logon(
                1,
                fix_str!("TARGET"),
                fix_str!("SENDER")
            ))
            .is_empty()
    );
    let out = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.session_end().is_none());
}
