use std::{assert_matches, borrow::Cow};

use easyfix_core::{
    base_messages::{AdminBase, LogoutBase, MsgTypeBase, SessionStatusBase},
    basic_types::{FixStr, FixString},
    fix_str,
    message::SessionMessage,
    serializer::SerializeError,
};
use easyfix_test_messages::Message;
use rstest::rstest;
use tokio::time::{Duration, advance};

use super::{resend_support::assert_resend_request, support::assert_msg_type};
use crate::{
    application::{EndContext, SessionEndReason, Termination, TimeoutKind},
    engine::{InputResult, LogonState},
    initiator::SessionStart,
    messages_storage::MessagesStorage,
    test_helpers,
    test_helpers::{EngineBuilder, accept_input, as_admin, drain_all_admin, take_admin},
};

#[test]
fn send_logout_produces_logout_in_admin_output() {
    let (mut engine, _store) = EngineBuilder::new().logged_on().build();
    engine.send_logout(None, None);
    let msg = take_admin(&mut engine);
    assert_msg_type(&msg, MsgTypeBase::Logout);
}

#[test]
fn send_logout_with_text() {
    let (mut engine, _store) = EngineBuilder::new().logged_on().build();
    let text = FixString::from_ascii_lossy(b"Goodbye".to_vec());
    engine.send_logout(None, Some(Cow::Owned(text)));
    let msg = take_admin(&mut engine);
    let AdminBase::Logout(logout) = as_admin(&msg) else {
        panic!("expected Logout");
    };
    assert_eq!(logout.text.as_deref(), Some(fix_str!("Goodbye")));
}

/// The same on `Logout<5>`, where losing the message costs more: Test Cases
/// Scenario 1S(d) makes the Logout the mandatory half of the escalation after
/// an invalid Logon, while the preceding Reject is optional.
#[rstest]
fn send_logout_omits_empty_text(
    #[values(Cow::Borrowed(fix_str!("")), Cow::Owned(FixString::default()))] text: Cow<
        'static,
        FixStr,
    >,
) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    engine.send_logout(None, Some(text));
    let mut msg = take_admin(&mut engine);
    let AdminBase::Logout(logout) = as_admin(&msg) else {
        panic!("expected Logout");
    };
    assert_eq!(logout.text, None, "empty Text(58) must be omitted");

    engine.fill_header(&mut msg, &mut storage).unwrap();
    let bytes = test_helpers::serialize_message(&msg);
    assert!(
        !bytes.windows(4).any(|w| w == b"\x0158="),
        "no Text(58) field may reach the wire: {:?}",
        String::from_utf8_lossy(&bytes)
    );
}

// --- Logout ---

/// An unsolicited peer `Logout<5>` is acknowledged, and then the connection
/// is the peer's to close: the engine leaves the loop without a disconnect
/// decision and reports a deadline for that close instead (FIX Session Layer
/// Section 4.6, Figure 9; Test Cases Scenario 13(b)). App traffic is over.
#[test]
fn on_logout_request() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    let msg = test_helpers::logout(1);
    let before = engine.timer_backend().now();
    let result = accept_input(&mut engine, msg, &mut storage);
    let after = engine.timer_backend().now();
    assert_matches!(result, InputResult::Handled);
    assert!(!engine.should_disconnect());
    assert!(engine.should_leave_loop());
    assert!(!engine.is_logged_on());
    assert_eq!(storage.next_target_msg_seq_num().get(), 2);

    let deadline = engine
        .awaiting_peer_close()
        .expect("the wait for the peer's close must be bounded");
    let budget = engine.session_settings().auto_disconnect_after_no_logout;
    assert!(deadline >= before + budget);
    assert!(deadline <= after + budget);

    // Logout acknowledgement in admin_output.
    let logout_msg = take_admin(&mut engine);
    assert_msg_type(&logout_msg, MsgTypeBase::Logout);
    let AdminBase::Logout(ref lo) = as_admin(&logout_msg) else {
        panic!("expected Logout");
    };
    assert_eq!(
        lo.session_status,
        Some(SessionStatusBase::SessionLogoutComplete.into())
    );
}

/// The wait for the peer's close ran out: Scenario 13(b) has the session
/// disconnect and report an error condition, preserving the Logout context.
#[test]
fn on_peer_close_timeout_preserves_remote_logout_context() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    accept_input(&mut engine, test_helpers::logout(1), &mut storage);

    engine.on_peer_close_timeout();

    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::RemoteLogout)
    );
    assert_matches!(
        engine.session_end().unwrap().termination,
        Termination::Timeout(TimeoutKind::PeerClose)
    );
}

/// A local logout request while the peer's Logout is already acknowledged
/// has nothing to add: a second Logout would only consume a sequence number.
#[test]
fn on_control_logout_while_awaiting_peer_close_is_ignored() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    accept_input(&mut engine, test_helpers::logout(1), &mut storage);
    drain_all_admin(&mut engine);

    engine.on_control_logout(None, None, false);

    assert!(engine.take_admin_output().is_none());
    assert!(engine.awaiting_peer_close().is_some());
    assert!(engine.logout_deadline().is_none());
}

/// With `verify_logout` (the default) a peer Logout is a message like any
/// other: one ahead of `NextNumIn` is parked behind a `ResendRequest<2>` and
/// answered only once the gap closes (FIX Session Layer Section 4.6.3).
#[test]
fn on_logout_verified_parks_an_out_of_sequence_logout() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();

    let result = accept_input(&mut engine, test_helpers::logout(50), &mut storage);

    assert_matches!(result, InputResult::Handled);
    assert_resend_request(&mut engine, 1, 49);
    assert!(
        engine.take_admin_output().is_none(),
        "no acknowledgement yet"
    );
    assert!(engine.awaiting_peer_close().is_none());
    assert_eq!(engine.queued_count(), 1);
}

/// `verify_logout = false` skips the header checks on a peer Logout: the
/// same out-of-sequence Logout, from the wrong CompID even, is acknowledged
/// on the spot - no `ResendRequest<2>`, no `Reject<3>`, no parking.
#[test]
fn on_logout_unverified_acknowledges_whatever_arrives() {
    let (mut engine, mut storage) = EngineBuilder::new()
        .verify_logout(false)
        .logged_on()
        .build();
    let logout = Box::new(Message::from_admin(
        test_helpers::header(50, fix_str!("WRONG"), fix_str!("SENDER")),
        AdminBase::Logout(LogoutBase {
            session_status: None,
            text: None,
        }),
    ));

    let result = accept_input(&mut engine, logout, &mut storage);

    assert_matches!(result, InputResult::Handled);
    let ack = take_admin(&mut engine);
    assert_msg_type(&ack, MsgTypeBase::Logout);
    assert!(
        engine.take_admin_output().is_none(),
        "nothing but the acknowledgement"
    );
    assert!(engine.awaiting_peer_close().is_some());
    assert_eq!(engine.queued_count(), 0);
}

#[test]
fn on_logout_response() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    // Simulate having sent Logout first
    engine.send_logout(None, None);
    let _ = take_admin(&mut engine); // drain the outgoing Logout

    let msg = test_helpers::logout(1);
    let result = accept_input(&mut engine, msg, &mut storage);
    assert_matches!(result, InputResult::Handled);
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::LocalLogout)
    );
    assert!(engine.should_disconnect());

    // No new Logout in admin_output (we already sent one)
    assert!(engine.take_admin_output().is_none());
}

/// Same as [`logon_deadline_is_unarmed_when_the_budget_overflows_the_clock`],
/// for the Logout budget.
#[test]
fn logout_deadline_is_unarmed_when_the_budget_overflows_the_clock() {
    let (mut engine, _store) = EngineBuilder::new()
        .logged_on()
        .auto_disconnect_after_no_logout(Duration::MAX)
        .build();
    engine.on_control_logout(None, None, false);
    // The Logout went out, so the engine is in the state that arms the
    // deadline whenever the budget is representable.
    assert_msg_type(&take_admin(&mut engine), MsgTypeBase::Logout);
    engine.mark_logout_written();
    assert!(engine.logout_deadline().is_none());
}

#[test]
fn on_logout_timeout_sets_disconnect_no_messages() {
    let (mut engine, _store) = EngineBuilder::new().logged_on().build();
    assert!(!engine.should_disconnect());

    engine.on_logout_timeout();

    assert!(engine.should_disconnect());
    assert!(engine.take_admin_output().is_none());
}

#[tokio::test(start_paused = true)]
async fn on_control_logout_arms_deadline_only_after_write() {
    let (mut engine, _store) = EngineBuilder::new().logged_on().build();
    assert!(engine.logout_deadline().is_none());

    engine.on_control_logout(
        Some(SessionStatusBase::SessionLogoutComplete.into()),
        Some(Cow::Borrowed(fix_str!("Shutting down"))),
        false,
    );

    // Logout in admin_output
    let msg = take_admin(&mut engine);
    assert_msg_type(&msg, MsgTypeBase::Logout);
    let AdminBase::Logout(logout) = as_admin(&msg) else {
        panic!("expected Logout");
    };
    assert_eq!(logout.text.as_deref(), Some(fix_str!("Shutting down")));

    let budget = engine.session_settings().auto_disconnect_after_no_logout;
    advance(budget * 2).await;
    assert!(engine.logout_deadline().is_none());
    let sent_at = engine.timer_backend().now();
    engine.mark_logout_written();
    assert_eq!(engine.logout_deadline(), sent_at.checked_add(budget));
}

#[test]
fn on_control_disconnect_sets_disconnect_no_messages() {
    let (mut engine, _store) = EngineBuilder::new().logged_on().build();
    assert!(!engine.should_disconnect());

    engine.on_control_disconnect();

    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    assert!(engine.take_admin_output().is_none());
    assert!(!engine.drains_app_sends_before_disconnect());
}

#[rstest]
fn accepts_app_sends_is_disabled_after_send_logout_from_any_state(
    #[values(
        LogonState::Idle,
        LogonState::LogonSent,
        LogonState::Established,
        LogonState::ResetProbe
    )]
    state: LogonState,
) {
    let builder = EngineBuilder::new();
    let (mut engine, mut storage) =
        if matches!(state, LogonState::Established | LogonState::ResetProbe) {
            builder.logged_on().build()
        } else {
            builder.build()
        };
    match state {
        LogonState::LogonSent => {
            engine
                .send_logon_request(&mut storage, SessionStart::Resume)
                .unwrap();
            drain_all_admin(&mut engine);
        }
        LogonState::ResetProbe => {
            engine.request_running_session_reset(true, &storage);
            drain_all_admin(&mut engine);
        }
        _ => {}
    }

    engine.on_control_logout(None, None, false);
    assert!(!engine.accepts_app_sends());
    assert!(!engine.drains_app_sends_before_disconnect());
}

#[test]
fn drains_app_sends_before_disconnect_only_for_fresh_established_logout() {
    // Fresh disconnecting Logout in Established allows pre-Logout app drain.
    let (mut engine, _store) = EngineBuilder::new().logged_on().build();
    engine.on_control_logout(None, None, true);
    assert!(engine.drains_app_sends_before_disconnect());

    // Any subsequent transport / serialize failure clears the drain flag.
    engine.end_logout_serialize_error(SerializeError::EmptyValue);
    assert!(!engine.drains_app_sends_before_disconnect());
    assert!(!engine.has_admin_output());

    // Disconnecting Logout after already entering LogoutSent does not drain.
    let (mut engine, _store) = EngineBuilder::new().logged_on().build();
    engine.on_control_logout(None, None, false);
    engine.on_control_logout(None, None, true);
    assert!(!engine.drains_app_sends_before_disconnect());

    // Pre-Logon disconnecting Logout does not drain.
    let (mut engine, mut storage) = EngineBuilder::new().build();
    engine
        .send_logon_request(&mut storage, SessionStart::Resume)
        .unwrap();
    drain_all_admin(&mut engine);
    engine.on_control_logout(None, None, true);
    assert!(!engine.drains_app_sends_before_disconnect());

    // HeartbeatTimeout does not drain.
    let (mut engine, _store) = EngineBuilder::new().logged_on().build();
    engine.on_input_timeout();
    engine.on_input_timeout();
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout))
    );
    assert!(!engine.drains_app_sends_before_disconnect());

    // ResetPreparationAborted from Established does not drain.
    let (mut engine, storage) = EngineBuilder::new().logged_on().build();
    engine.request_running_session_reset(false, &storage);
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ResetPreparationAborted
        ))
    );
    assert!(!engine.drains_app_sends_before_disconnect());
}
