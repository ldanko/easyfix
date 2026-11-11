use std::{assert_matches, num::NonZeroU8};

use easyfix_core::{
    base_messages::{MsgTypeBase, SessionRejectReasonBase},
    basic_types::{SeqNum, TimePrecision, UtcTimestamp},
    message::HeaderAccess,
};
use rstest::rstest;

use super::support::{
    EngineDriver, TimeoutEvent, assert_gap_fill, assert_msg_type, expect_logon, expect_logout,
    inbound_logon, inbound_logon_with,
};
use crate::{
    application::{InputAction, SessionEndReason},
    initiator::SessionStart,
    settings::SessionSettings,
    test_helpers::{self, timestamp_offset_secs},
};

#[derive(Clone, Copy, Debug)]
enum CeilingState {
    Idle,
    LogonSent,
    Established,
}

// Test Cases Scenarios 10(b) and 11(a): apply NewSeqNo when valid. Ending
// at MAX is the engine's limit policy, after the protocol update is applied.
#[rstest]
#[case(5, true)]
#[case(99, false)]
fn sequence_reset_to_max_applies_then_exhausts_incoming_numbering(
    #[case] seq_num: SeqNum,
    #[case] gap_fill: bool,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);

    let out = driver.step_input(test_helpers::sequence_reset(seq_num, SeqNum::MAX, gap_fill));

    assert_eq!(driver.next_target(), SeqNum::MAX);
    driver.assert_closing(SessionEndReason::SeqNumExhausted);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

// Scenarios 10(a) and 10(c): above-gap or duplicate GapFill to MAX is not
// applied and must not exhaust incoming numbering.
#[rstest]
#[case::above_gap(10, false)]
#[case::duplicate(3, true)]
fn non_applied_gap_fill_to_max_does_not_exhaust_incoming_numbering(
    #[case] seq_num: SeqNum,
    #[case] duplicate: bool,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(5);
    let mut msg = test_helpers::sequence_reset(seq_num, SeqNum::MAX, true);
    if duplicate {
        msg.set_poss_dup_flag(Some(true));
        msg.set_orig_sending_time(Some(timestamp_offset_secs(-10)));
    }

    let out = driver.step_input(msg);

    assert_eq!(driver.next_target(), 5);
    assert!(driver.session_end().is_none());
    if duplicate {
        assert!(out.is_empty());
    } else {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::ResendRequest);
    }
}

/// Consuming `SeqNum::MAX - 1` advances `NextNumIn` to `MAX` and ends the
/// session with exactly one `Logout<5>` in every state, without draining
/// pre-staged application messages ahead of an unfinished opening (§4.3.10).
#[rstest]
fn exhausted_incoming_numbering_ends_the_session_with_one_logout_in_every_state(
    #[values(CeilingState::Idle, CeilingState::LogonSent, CeilingState::Established)]
    state: CeilingState,
) {
    let mut driver = match state {
        CeilingState::Established => EngineDriver::logged_on(SessionSettings::default()),
        CeilingState::Idle | CeilingState::LogonSent => {
            EngineDriver::new(SessionSettings::default())
        }
    };
    driver.set_next_target(SeqNum::MAX - 1);
    if matches!(state, CeilingState::LogonSent) {
        let _ = driver.open_initiator(SessionStart::Resume);
    }

    driver.stage_app_order();
    let out = match state {
        CeilingState::Idle | CeilingState::LogonSent => {
            driver.step_input(inbound_logon(SeqNum::MAX - 1))
        }
        CeilingState::Established => {
            driver.step_input(test_helpers::heartbeat(SeqNum::MAX - 1, None))
        }
    };

    assert_eq!(driver.next_target(), SeqNum::MAX, "{state:?}");
    driver.assert_closing(SessionEndReason::SeqNumExhausted);
    match state {
        CeilingState::Idle => {
            assert_eq!(driver.handler().app_out_count(), 0, "{state:?}");
            assert_eq!(out.len(), 2);
            assert_msg_type(&out[0], MsgTypeBase::Logon);
            assert_msg_type(&out[1], MsgTypeBase::Logout);
        }
        CeilingState::LogonSent => {
            assert_eq!(driver.handler().app_out_count(), 0, "{state:?}");
            assert_eq!(out.len(), 1);
            assert_msg_type(&out[0], MsgTypeBase::Logout);
        }
        CeilingState::Established => {
            assert_eq!(driver.handler().app_out_count(), 1, "{state:?}");
            assert_eq!(out.len(), 2);
            assert_eq!(out[0].msg_seq_num(), 1);
            assert_msg_type(&out[1], MsgTypeBase::Logout);
            assert_eq!(out[1].msg_seq_num(), 2);
        }
    }
}

/// Rejecting an opening `Logon<A>` at `SeqNum::MAX - 1` (either via
/// `InputAction::Reject` or via missing `OrigSendingTime(122)` on `PossDup=Y`)
/// consumes the last incoming number while emitting `Reject<3>` + a single
/// `Logout<5>` and preserving the primary close reason.
#[rstest]
#[case::app_reject(true, SessionEndReason::ApplicationForcedDisconnect)]
#[case::missing_orig_time(false, SessionEndReason::InvalidLogonState)]
fn rejected_or_malformed_logon_at_last_usable_number_sends_single_logout(
    #[values(false, true)] initiator: bool,
    #[case] app_reject: bool,
    #[case] expected_reason: SessionEndReason,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.set_next_target(SeqNum::MAX - 1);
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }
    let mut logon = inbound_logon(SeqNum::MAX - 1);
    if app_reject {
        driver.handler_mut().push_admin_action(InputAction::Reject {
            reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
            text: None,
            tag: None,
        });
    } else {
        logon.set_poss_dup_flag(Some(true));
    }

    let out = driver.step_input(logon);

    assert_eq!(driver.next_target(), SeqNum::MAX);
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    driver.assert_closing(expected_reason);
}

#[test]
fn exhausted_incoming_numbering_sends_no_second_logout() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(SeqNum::MAX - 1);
    let logout_out = driver.step_logout(false);
    assert_eq!(logout_out.len(), 1);
    assert_msg_type(&logout_out[0], MsgTypeBase::Logout);

    // Consuming MAX - 1 while already in LogoutSent disconnects with no second Logout.
    assert!(
        driver
            .step_input(test_helpers::heartbeat(SeqNum::MAX - 1, None))
            .is_empty()
    );
    driver.assert_closing(SessionEndReason::SeqNumExhausted);
}

#[test]
fn exhausted_incoming_numbering_leaves_an_already_decided_disconnect_alone() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(SeqNum::MAX - 1);
    driver
        .handler_mut()
        .push_app_action(InputAction::Disconnect);

    assert!(
        driver
            .step_input(test_helpers::new_order_single(SeqNum::MAX - 1))
            .is_empty()
    );
    assert_eq!(driver.next_target(), SeqNum::MAX);
    driver.assert_closing(SessionEndReason::ApplicationForcedDisconnect);
}

/// A persisted MAX counter prevents resuming exhausted numbering in both
/// pre-established roles (`Idle` and `LogonSent`).
#[rstest]
fn reconnect_on_exhausted_incoming_numbering_logs_out(#[values(false, true)] initiator: bool) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.set_next_target(SeqNum::MAX);
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }

    let out = driver.step_input(inbound_logon(SeqNum::MAX));

    driver.assert_closing(SessionEndReason::SeqNumExhausted);
    assert_eq!(out.len(), 1);
    let text = expect_logout(&out[0])
        .text
        .expect("Logout carries Text(58)");
    assert!(
        !text.as_utf8().contains(&SeqNum::MAX.to_string()),
        "the counter still reads MAX, so quoting it says nothing: {text}"
    );
}

#[test]
fn permitted_logon_reset_reopens_exhausted_counters() {
    let mut driver = EngineDriver::new(SessionSettings {
        accept_reset_on_connect: true,
        ..Default::default()
    });
    driver.set_next_sender(SeqNum::MAX);
    driver.set_next_target(SeqNum::MAX);

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));

    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 2);
    assert_eq!(driver.next_sender(), 2);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_eq!(expect_logon(&out[0]).reset_seq_num_flag, Some(true));
}

#[test]
fn exhausted_incoming_numbering_refuses_duplicates() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_target(SeqNum::MAX);

    let mut msg = test_helpers::heartbeat(SeqNum::MAX, None);
    msg.set_sending_time(UtcTimestamp::now(TimePrecision::Nanos));
    msg.set_poss_dup_flag(Some(true));
    msg.set_orig_sending_time(Some(timestamp_offset_secs(-10)));

    let out = driver.step_input(msg);

    driver.assert_closing(SessionEndReason::SeqNumExhausted);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

#[test]
fn logon_ack_advertises_max_after_last_usable_incoming_number() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    driver.set_next_target(SeqNum::MAX - 1);

    let out = driver.step_input(inbound_logon_with(SeqNum::MAX - 1, 30, None, Some(1)));

    assert_eq!(out.len(), 2);
    assert_eq!(
        expect_logon(&out[0]).next_expected_msg_seq_num,
        Some(SeqNum::MAX)
    );
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    driver.assert_closing(SessionEndReason::SeqNumExhausted);
}

#[test]
fn logon_request_omits_tag_789_when_incoming_numbering_is_exhausted() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    driver.set_next_target(SeqNum::MAX);

    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_eq!(expect_logon(&out[0]).next_expected_msg_seq_num, None);
}

#[test]
fn outbound_send_stamps_last_usable_number_then_ends_the_session() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_sender(SeqNum::MAX - 2);

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), SeqNum::MAX - 2);
    assert_eq!(driver.next_sender(), SeqNum::MAX - 1);
    assert!(driver.session_end().is_none());

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_eq!(driver.next_sender(), SeqNum::MAX);
    driver.assert_closing(SessionEndReason::SeqNumExhausted);
}

#[rstest]
#[case::exhausted_unstamped(SeqNum::MAX, None)]
#[case::exhausted_prenumbered(SeqNum::MAX, Some(42))]
#[case::unexhausted_prenumbered_max(1, Some(SeqNum::MAX))]
fn outbound_send_refuses_when_numbering_exhausted_or_max(
    #[case] initial_sender: SeqNum,
    #[case] preset_seq: Option<SeqNum>,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_sender(initial_sender);
    let mut msg = test_helpers::heartbeat_with_empty_header();
    if let Some(seq) = preset_seq {
        msg.set_msg_seq_num(seq);
    }

    assert!(driver.step_send(msg).is_empty());
    assert_eq!(driver.handler().admin_out_count(), 0);
    assert_eq!(driver.next_sender(), initial_sender);
    driver.assert_closing(SessionEndReason::SeqNumExhausted);
}

#[test]
fn resend_gap_fill_for_last_usable_number_announces_max() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        persist_messages: false,
        ..Default::default()
    });
    driver.set_next_sender(SeqNum::MAX);

    let out = driver.step_input(test_helpers::resend_request(
        1,
        SeqNum::MAX - 1,
        SeqNum::MAX - 1,
    ));

    assert_eq!(out.len(), 1);
    assert_gap_fill(&out[0], SeqNum::MAX - 1, SeqNum::MAX);
    assert!(driver.session_end().is_none());
}

/// A peer `Logout<5>` at `SeqNum::MAX - 1` in `LogonSent` is still answered
/// with one `Logout<5>` and waits for peer close.
#[test]
fn peer_logout_at_last_usable_number_before_establishment_is_still_answered() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.set_next_target(SeqNum::MAX - 1);
    let _ = driver.open_initiator(SessionStart::Resume);

    let out = driver.step_input(test_helpers::logout(SeqNum::MAX - 1));

    assert_matches!(driver.peer_close_wait(), Some(Some(_)));
    assert_eq!(driver.next_target(), SeqNum::MAX);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.session_end().is_none());
}

/// Exhausting the numbering while stamping a farewell does not displace the
/// reason that actually ended the session.
#[test]
fn exhaustion_while_stamping_a_farewell_does_not_displace_the_real_reason() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        auto_disconnect_after_no_heartbeat: const { NonZeroU8::new(1).unwrap() },
        ..Default::default()
    });
    driver.set_next_sender(SeqNum::MAX - 2);

    let probe = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(probe.len(), 1);
    assert_msg_type(&probe[0], MsgTypeBase::TestRequest);
    assert_eq!(probe[0].msg_seq_num(), SeqNum::MAX - 2);

    let farewell = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(farewell.len(), 1);
    assert_msg_type(&farewell[0], MsgTypeBase::Logout);
    assert_eq!(farewell[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_eq!(driver.next_sender(), SeqNum::MAX);
    driver.assert_closing(SessionEndReason::HeartbeatTimeout);
}

/// Mirror image: if numbering runs out first, a later peer `Logout<5>` cannot
/// displace `SeqNumExhausted` and produces no unnumberable answering `Logout`.
#[test]
fn a_peer_logout_after_exhaustion_does_not_displace_the_real_reason() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver.set_next_sender(SeqNum::MAX - 1);

    let hb = driver.step_timeout(TimeoutEvent::Output);
    assert_eq!(hb.len(), 1);
    assert_eq!(hb[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_eq!(driver.next_sender(), SeqNum::MAX);
    driver.assert_closing(SessionEndReason::SeqNumExhausted);

    assert!(driver.step_input(test_helpers::logout(1)).is_empty());
    driver.assert_closing(SessionEndReason::SeqNumExhausted);
}
