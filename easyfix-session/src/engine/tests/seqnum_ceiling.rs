use std::{assert_matches, num::NonZeroU8};

use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase, SessionRejectReasonBase},
    basic_types::{SeqNum, TimePrecision, UtcTimestamp},
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use rstest::rstest;

use super::support::{EngineDriver, TimeoutEvent, assert_msg_type};
use crate::{
    application::{EndContext, InputAction, SessionEndReason},
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::MessagesStorage,
    settings::SessionSettings,
    test_helpers::{self, as_admin, nz_seq, timestamp_offset_secs},
};

#[derive(Clone, Copy, Debug)]
enum CeilingState {
    Idle,
    LogonSent,
    Established,
}

#[test]
fn last_usable_seq_num_is_accepted_and_exhausts_incoming_numbering() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();

    let out = driver.step_input(test_helpers::heartbeat(SeqNum::MAX - 1, None));

    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        SeqNum::MAX
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

// Test Cases Scenarios 10(b) and 11(a): apply NewSeqNo when valid. Ending
// at MAX is the engine's limit policy, after the protocol update is applied.
#[rstest]
#[case(5, true)]
#[case(99, false)]
fn sequence_reset_to_max_applies_then_exhausts_incoming_numbering(
    #[case] seq_num: u32,
    #[case] gap_fill: bool,
) {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();

    let out = driver.step_input(test_helpers::sequence_reset(seq_num, SeqNum::MAX, gap_fill));

    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        SeqNum::MAX
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

// Test Cases Scenario 10(a): fill the preceding gap before applying NewSeqNo.
#[test]
fn gap_fill_to_max_above_gap_does_not_exhaust_incoming_numbering() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();

    let out = driver.step_input(test_helpers::sequence_reset(10, SeqNum::MAX, true));

    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
    assert!(driver.session_end().is_none());
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);
}

// Test Cases Scenario 10(c): ignore a duplicate even when NewSeqNo is MAX.
#[test]
fn duplicate_gap_fill_to_max_does_not_exhaust_incoming_numbering() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let mut msg = test_helpers::sequence_reset(3, SeqNum::MAX, true);
    msg.set_poss_dup_flag(Some(true));
    msg.set_orig_sending_time(Some(timestamp_offset_secs(-10)));

    let out = driver.step_input(msg);

    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
    assert!(driver.session_end().is_none());
    assert!(out.is_empty());
}

/// Whatever the state, exhausted incoming numbering ends the session with
/// exactly one `Logout<5>`. An accepted opening `Logon<A>` at `SeqNum::MAX - 1`
/// consumes the last usable incoming number and still gets a farewell `Logout<5>`
/// naming the exhaustion, without draining pre-staged application messages
/// ahead of an unfinished opening (FIX Session Layer §4.3.10).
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
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    if matches!(state, CeilingState::LogonSent) {
        let _ = driver.open_initiator(SessionStart::Resume);
    }

    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    let out = match state {
        CeilingState::Idle | CeilingState::LogonSent => driver.step_input(test_helpers::logon(
            SeqNum::MAX - 1,
            fix_str!("TARGET"),
            fix_str!("SENDER"),
        )),
        CeilingState::Established => {
            driver.step_input(test_helpers::heartbeat(SeqNum::MAX - 1, None))
        }
    };

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted)),
        "{state:?}"
    );
    assert_eq!(driver.handler().app_out_count(), 0, "{state:?}");
    let logouts: Vec<_> = out
        .iter()
        .filter(|msg| SessionMessage::msg_type(*msg) == MsgTypeBase::Logout)
        .collect();
    assert_eq!(logouts.len(), 1, "exactly one Logout ({state:?})");
}

#[rstest]
fn rejected_logon_at_last_usable_number_sends_no_second_logout(
    #[values(false, true)] initiator: bool,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }
    driver.handler_mut().push_admin_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: None,
        tag: None,
    });

    let out = driver.step_input(test_helpers::logon(
        SeqNum::MAX - 1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));

    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        SeqNum::MAX
    );
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
}

#[test]
fn exhausted_incoming_numbering_sends_no_second_logout() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    // A Logout is already on its way out.
    let logout_out = driver.step_control(ControlMsg::Logout {
        session_status: None,
        text: None,
        disconnect: false,
    });
    assert_eq!(logout_out.len(), 1);
    assert_msg_type(&logout_out[0], MsgTypeBase::Logout);

    // Consuming MAX - 1 while already in LogoutSent disconnects with no second Logout.
    let out = driver.step_input(test_helpers::heartbeat(SeqNum::MAX - 1, None));
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
    assert!(
        out.is_empty(),
        "LogoutSent must not produce a second Logout"
    );
}

#[test]
fn exhausted_incoming_numbering_leaves_an_already_decided_disconnect_alone() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    driver
        .handler_mut()
        .push_app_action(InputAction::Disconnect);

    let out = driver.step_input(test_helpers::new_order_single(SeqNum::MAX - 1));

    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        SeqNum::MAX
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    assert!(out.is_empty());
}

/// A persisted MAX counter prevents resuming exhausted numbering in both
/// pre-established roles (`Idle` and `LogonSent`).
#[rstest]
fn reconnect_on_exhausted_incoming_numbering_logs_out(#[values(false, true)] initiator: bool) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }

    let out = driver.step_input(test_helpers::logon(
        SeqNum::MAX,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
    assert_eq!(out.len(), 1);
    let AdminBase::Logout(logout) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    let text = logout.text.expect("Logout carries Text(58)");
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
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();
    let logon = test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        Some(true),
        None,
    );

    let out = driver.step_input(logon);

    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 2);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_matches!(as_admin(&out[0]), AdminBase::Logon(logon) if logon.reset_seq_num_flag == Some(true));
}

#[test]
fn exhausted_incoming_numbering_refuses_duplicates() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();

    let mut msg = test_helpers::heartbeat(SeqNum::MAX, None);
    msg.set_sending_time(UtcTimestamp::now(TimePrecision::Nanos));
    msg.set_poss_dup_flag(Some(true));
    msg.set_orig_sending_time(Some(timestamp_offset_secs(-10)));

    let out = driver.step_input(msg);

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

#[test]
fn logon_ack_advertises_max_after_last_usable_incoming_number() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();

    let logon = test_helpers::logon_with_options(
        SeqNum::MAX - 1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        None,
        Some(1),
    );
    let out = driver.step_input(logon);

    assert_eq!(out.len(), 2);
    let AdminBase::Logon(logon_ack) = as_admin(&out[0]) else {
        panic!("expected Logon ACK");
    };
    assert_eq!(logon_ack.next_expected_msg_seq_num, Some(SeqNum::MAX));
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
}

#[test]
fn logon_request_omits_tag_789_when_incoming_numbering_is_exhausted() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();

    let out = driver.open_initiator(SessionStart::Resume);

    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.next_expected_msg_seq_num, None);
}

#[test]
fn outbound_send_stamps_last_usable_number_then_ends_the_session() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX - 2))
        .unwrap();

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), SeqNum::MAX - 2);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        SeqNum::MAX - 1
    );
    assert!(driver.session_end().is_none());

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        SeqNum::MAX
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
}

#[test]
fn outbound_send_refuses_a_pre_numbered_message_once_outgoing_numbering_is_exhausted() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();

    let mut msg = test_helpers::heartbeat_with_empty_header();
    msg.set_msg_seq_num(42);
    let out = driver.step_send(msg);

    assert!(out.is_empty());
    assert_eq!(driver.handler().admin_out_count(), 0);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        SeqNum::MAX
    );
}

#[test]
fn outbound_send_refuses_pre_numbered_max_with_unexhausted_counter() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    let mut msg = test_helpers::heartbeat_with_empty_header();
    msg.set_msg_seq_num(SeqNum::MAX);

    let out = driver.step_send(msg);

    assert!(out.is_empty());
    assert_eq!(driver.handler().admin_out_count(), 0);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 1);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
}

#[test]
fn outbound_send_refuses_to_stamp_once_outgoing_numbering_is_exhausted() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();

    let out = driver.step_send(test_helpers::heartbeat_with_empty_header());

    assert!(out.is_empty());
    assert_eq!(driver.handler().admin_out_count(), 0);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        SeqNum::MAX
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );
}

#[test]
fn resend_gap_fill_for_last_usable_number_announces_max() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        persist_messages: false,
        ..Default::default()
    });
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX))
        .unwrap();

    let out = driver.step_input(test_helpers::resend_request(
        1,
        SeqNum::MAX - 1,
        SeqNum::MAX - 1,
    ));

    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_matches!(as_admin(&out[0]), AdminBase::SequenceReset(sr)
        if sr.gap_fill_flag == Some(true) && sr.new_seq_no == SeqNum::MAX);
    assert!(driver.session_end().is_none());
}

/// The one message that can use up the incoming numbering before the session
/// is established: a peer `Logout<5>` at `SeqNum::MAX - 1`, which `LogonSent`
/// admits. The Logout response is staged by the handler, so the peer is
/// answered rather than dropped on - the `Established` guard on the
/// exhaustion reaction never gets to suppress anything.
#[test]
fn peer_logout_at_last_usable_number_before_establishment_is_still_answered() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    let _ = driver.open_initiator(SessionStart::Resume);

    let out = driver.step_input(test_helpers::logout(SeqNum::MAX - 1));

    assert!(driver.deadline(TimeoutEvent::PeerClose).is_some());
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        SeqNum::MAX
    );
    // Exactly one answering Logout, no second Logout, and no bare drop.
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    assert!(driver.session_end().is_none());
}

/// Scenario 1S(d) / 1B(d): a `Logon<A>` missing `OrigSendingTime(122)` on a
/// `PossDupFlag=Y` header draws `Reject<3>` + `Logout<5>` and disconnects with
/// `InvalidLogonState`. When that Reject also consumes the last incoming
/// number (`SeqNum::MAX - 1`), the ceiling check must not emit a second
/// `Logout<5>` or overwrite the Logon refusal reason.
#[rstest]
fn malformed_logon_that_exhausts_the_numbering_still_gets_a_logout(
    #[values(false, true)] initiator: bool,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }

    let mut logon = test_helpers::logon(SeqNum::MAX - 1, fix_str!("TARGET"), fix_str!("SENDER"));
    logon.set_poss_dup_flag(Some(true));

    let out = driver.step_input(logon);
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        SeqNum::MAX,
        "the Reject consumed the last incoming sequence number"
    );

    assert_eq!(
        out.len(),
        2,
        "Scenario 1S(d) / 1B(d) mandates one Logout after the Reject"
    );
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
}

/// Exhausting the numbering while stamping a farewell the session had already
/// decided to send is a consequence of the teardown, not its cause. Reporting
/// `SeqNumExhausted` would displace the reason that actually ended the session.
#[test]
fn exhaustion_while_stamping_a_farewell_does_not_displace_the_real_reason() {
    let mut driver = EngineDriver::logged_on(SessionSettings {
        auto_disconnect_after_no_heartbeat: const { NonZeroU8::new(1).unwrap() },
        ..Default::default()
    });
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX - 2))
        .unwrap();

    // First timeout sends TestRequest at MAX - 2; second timeout sends Logout at MAX - 1.
    let probe = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(probe.len(), 1);
    assert_msg_type(&probe[0], MsgTypeBase::TestRequest);
    assert_eq!(probe[0].msg_seq_num(), SeqNum::MAX - 2);

    let farewell = driver.step_timeout(TimeoutEvent::Input);
    assert_eq!(farewell.len(), 1);
    assert_msg_type(&farewell[0], MsgTypeBase::Logout);
    assert_eq!(farewell[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        SeqNum::MAX
    );

    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::HeartbeatTimeout)),
        "the heartbeat timeout ended this session, not the ceiling"
    );
}

/// The mirror image: the numbering runs out first, and only then does a peer
/// `Logout<5>` arrive. The exhaustion stands as the reason. It is also the
/// truthful one - our answering Logout cannot be numbered, so no logout
/// exchange takes place.
#[test]
fn a_peer_logout_after_exhaustion_does_not_displace_the_real_reason() {
    let mut driver = EngineDriver::logged_on(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(SeqNum::MAX - 1))
        .unwrap();

    // Stamping an ordinary Heartbeat consumes the last sequence number.
    let hb = driver.step_timeout(TimeoutEvent::Output);
    assert_eq!(hb.len(), 1);
    assert_eq!(hb[0].msg_seq_num(), SeqNum::MAX - 1);
    assert_eq!(
        driver.storage().next_sender_msg_seq_num().get(),
        SeqNum::MAX
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted))
    );

    let out = driver.step_input(test_helpers::logout(1));
    assert!(
        out.is_empty(),
        "no sequence number remains for an answering Logout"
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::SeqNumExhausted)),
        "the ceiling ended this session before the peer's Logout was seen"
    );
}
