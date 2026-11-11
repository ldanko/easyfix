use std::{assert_matches, borrow::Cow, io, num::NonZeroU16};

use easyfix_core::{
    base_messages::{EncryptMethodBase, MsgTypeBase, SessionRejectReasonBase, SessionStatusBase},
    basic_types::{ApplVerId, FixStr, Int, SeqNum},
    deserializer::raw_message,
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;
use tokio::time::{self, Duration};

use super::support::{
    EngineDriver, TimeoutEvent, assert_gap_fill, assert_logout_text, assert_msg_type,
    assert_reject, assert_resend_request, assert_single_resend_request, expect_logon,
    expect_logout, inbound_logon, inbound_logon_with,
};
use crate::{
    application::{
        EndContext, InputAction, IoOperation, SessionEndReason, Termination, ValidationError,
    },
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::{InMemoryStorage, MessagesStorage},
    settings::SessionSettings,
    test_helpers::{self, nz_len, nz_seq},
};

#[derive(Clone, Copy, Debug)]
enum OpeningRole {
    Acceptor,
    InitiatorResume,
    InitiatorReset,
}

#[track_caller]
fn seed_history_heartbeat() -> (InMemoryStorage, Vec<u8>) {
    let mut seed = EngineDriver::logged_on(SessionSettings::default());
    let out = seed.step_timeout(TimeoutEvent::Output);
    assert_eq!(out.len(), 1);
    let history = seed.last_raw_wire()[0].clone();
    (seed.into_storage(), history)
}

#[track_caller]
fn seed_sent_orders(count: usize) -> InMemoryStorage {
    let mut seed = EngineDriver::logged_on(SessionSettings::default());
    for _ in 0..count {
        assert_eq!(seed.send_app_order().len(), 1);
    }
    seed.into_storage()
}

fn step_raw_bytes(driver: &mut EngineDriver, bytes: &[u8]) -> Vec<Message> {
    match Message::from_raw_message(raw_message(bytes).unwrap().1) {
        Ok(msg) => driver.step_input(msg),
        Err(error) => driver.step_deserialize_error(error),
    }
}

#[test]
fn send_logon_request_produces_logon_and_sets_logon_sent() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    assert!(driver.send_app_order().is_empty());
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    // Still awaiting peer's Logon response, so app sends remain held.
    assert!(driver.send_app_order().is_empty());
}

#[rstest]
fn unsupported_encrypt_method_logs_out_before_application_input(
    #[values(false, true)] initiator: bool,
    #[values("1", "2", "3", "4", "5", "6")] method: &'static str,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }
    let bytes = test_helpers::logon_bytes_with_encrypt_method(1, method, false);
    let msg = Message::from_raw_message(raw_message(&bytes).unwrap().1).unwrap();
    let out = driver.step_input(msg);

    driver.assert_validation_error(1, ValidationError::UnsupportedEncryptMethod);
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(driver.next_target(), 2);
    assert_eq!(out.len(), 1);
    let expected = format!("Unsupported EncryptMethod(98) value {method}; only 0 is supported");
    assert_eq!(
        expect_logout(&out[0]).text.as_deref().map(FixStr::as_utf8),
        Some(expected.as_str())
    );
}

#[rstest]
#[case("99", SessionRejectReasonBase::ValueIsIncorrect)]
#[case("-1", SessionRejectReasonBase::ValueIsIncorrect)]
#[case("9223372036854775808", SessionRejectReasonBase::ValueIsIncorrect)]
#[case("abc", SessionRejectReasonBase::IncorrectDataFormatForValue)]
#[case("", SessionRejectReasonBase::TagSpecifiedWithoutAValue)]
#[case("0|98=0", SessionRejectReasonBase::TagAppearsMoreThanOnce)]
fn invalid_encrypt_method_keeps_parser_reasons(
    #[case] method: &'static str,
    #[case] expected: SessionRejectReasonBase,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let bytes = test_helpers::logon_bytes_with_encrypt_method(1, method, false);
    let error = Message::from_raw_message(raw_message(&bytes).unwrap().1).unwrap_err();
    let out = driver.step_deserialize_error(error);

    assert_eq!(out.len(), 2);
    let reject = assert_reject(&out[0], 1, Some(98), expected);
    assert_eq!(reject.ref_msg_type.as_deref(), Some(fix_str!("A")));
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(driver.next_target(), 2);
}

#[rstest]
fn invalid_encrypt_method_does_not_override_header_verdict(
    #[values("1", "99")] method: &'static str,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.set_next_target(5);
    let bytes = test_helpers::logon_bytes_with_encrypt_method(1, method, false);
    let out = step_raw_bytes(&mut driver, &bytes);

    driver.assert_closing(SessionEndReason::MsgSeqNumTooLow);
    assert_eq!(driver.next_target(), 5);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

#[rstest]
#[tokio::test]
async fn unsupported_encrypt_method_reset_preserves_history(
    #[values(false, true)] running: bool,
    #[values("1", "99")] method: &'static str,
) {
    let (mut storage, history) = seed_history_heartbeat();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();

    let settings = SessionSettings {
        accept_reset_on_connect: true,
        accept_reset_in_session: true,
        ..Default::default()
    };
    let mut driver = if running {
        EngineDriver::logged_on_with_storage(settings, storage)
    } else {
        EngineDriver::with_storage(settings, storage)
    };

    let bytes = test_helpers::logon_bytes_with_encrypt_method(1, method, true);
    let out = step_raw_bytes(&mut driver, &bytes);
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .unwrap(),
        history.as_slice()
    );
    if running && method == "99" {
        // A failed body cannot establish ResetSeqNumFlag=Y; logon-state gate wins.
        assert_eq!(driver.next_sender(), 40);
        assert_eq!(driver.next_target(), 1);
        assert!(out.is_empty());
        return;
    }
    assert_eq!(driver.next_target(), 2);
    if method == "99" {
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg_seq_num(), 40);
        assert_reject(
            &out[0],
            1,
            Some(98),
            SessionRejectReasonBase::ValueIsIncorrect,
        );
        assert_eq!(out[1].msg_seq_num(), 41);
        assert_msg_type(&out[1], MsgTypeBase::Logout);
        assert_eq!(driver.next_sender(), 42);
    } else {
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg_seq_num(), 40);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
        assert_eq!(driver.next_sender(), 41);
    }
}

#[rstest]
fn unsupported_encrypt_method_respects_reset_acknowledgement_boundary(
    #[values("1", "99")] method: &'static str,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Reset);

    let bytes = test_helpers::logon_bytes_with_encrypt_method(1, method, true);
    let out = step_raw_bytes(&mut driver, &bytes);
    // Only a decoded, valid acknowledgement confirms the previous reset.
    let confirmed = method == "1";
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, !confirmed);
    assert_eq!(driver.next_target(), 2);
    if !confirmed {
        assert_eq!(out.len(), 2);
        assert_reject(
            &out[0],
            1,
            Some(98),
            SessionRejectReasonBase::ValueIsIncorrect,
        );
        assert_msg_type(&out[1], MsgTypeBase::Logout);
    } else {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
    }
}

#[rstest]
#[case(0, ValidationError::InvalidHeartBtInt, true)]
#[case(40, ValidationError::InvalidNextExpectedMsgSeqNum { next_sender: 2 }, false)]
fn reset_ack_validation_preserves_error_precedence_across_confirmation(
    #[case] next_expected: SeqNum,
    #[case] expected: ValidationError,
    #[case] confirmed: bool,
) {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    let _ = driver.open_initiator(SessionStart::Reset);
    // Both fields are invalid. A too-high 789 prevents confirmation;
    // zero is a body error, so the earlier heartbeat check wins after it.
    let out = driver.step_input(inbound_logon_with(1, -1, Some(true), Some(next_expected)));

    driver.assert_validation_error(1, expected);
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing_reset(SessionEndReason::InvalidLogonState, !confirmed);
    assert_eq!(driver.next_target(), if confirmed { 2 } else { 1 });
    if confirmed {
        assert_eq!(out.len(), 2);
        assert_msg_type(&out[0], MsgTypeBase::Reject);
        assert_msg_type(&out[1], MsgTypeBase::Logout);
    } else {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
    }
}

/// Outgoing `Logon<A>` carries configured `DefaultApplVerID(1137)` (defaulting
/// to wire-compatible `1137=9` for FIX50SP2) and mandatory `EncryptMethod(98)=0`.
#[rstest]
#[case::initiator_default(true, None, ApplVerId::Fix50Sp2, b"9")]
#[case::initiator_custom(true, Some(ApplVerId::Fix50), ApplVerId::Fix50, b"7")]
#[case::acceptor_custom(false, Some(ApplVerId::Fix50), ApplVerId::Fix50, b"7")]
fn outgoing_logon_advertises_configured_default_appl_ver_id(
    #[case] initiator: bool,
    #[case] override_ver: Option<ApplVerId>,
    #[case] expected: ApplVerId,
    #[case] expected_wire: &'static [u8],
) {
    let mut settings = SessionSettings::default();
    if let Some(ver) = override_ver {
        settings.sender_default_appl_ver_id = ver;
    }
    let mut driver = EngineDriver::new(settings);
    let out = if initiator {
        driver.open_initiator(SessionStart::Resume)
    } else {
        driver.step_input(inbound_logon(1))
    };
    assert_eq!(out.len(), 1);
    let logon = expect_logon(&out[0]);
    assert_eq!(logon.default_appl_ver_id, Some(expected));
    assert_eq!(logon.default_appl_ver_id.unwrap().as_bytes(), expected_wire);
    assert_eq!(logon.heart_bt_int, 30);
    assert!(logon.reset_seq_num_flag.is_none());
    assert_eq!(logon.encrypt_method, EncryptMethodBase::None);
}

#[test]
fn acceptor_logon_response_echoes_reset_flag_and_next_expected_seq_num() {
    let mut driver = EngineDriver::new(SessionSettings {
        accept_reset_on_connect: true,
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), Some(1)));
    assert_eq!(out.len(), 1);
    let logon = expect_logon(&out[0]);
    assert_eq!(logon.reset_seq_num_flag, Some(true));
    assert_eq!(logon.next_expected_msg_seq_num, Some(2));
}

#[rstest]
#[case::acceptor(false)]
#[case::initiator(true)]
fn opening_logon_establishes_session(#[case] initiator: bool) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    if initiator {
        let opening = driver.open_initiator(SessionStart::Resume);
        assert_eq!(opening.len(), 1);
        assert_msg_type(&opening[0], MsgTypeBase::Logon);
    }
    let out = driver.step_input(inbound_logon(1));
    if initiator {
        assert!(out.is_empty());
    } else {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logon);
    }
    assert!(driver.session_end().is_none());
    // Established: application sends now flow.
    assert_eq!(driver.send_app_order().len(), 1);
}

/// The session never judges the peer's `MaxMessageSize(383)` (whether huge or
/// omitted) - tag 383 states the *sender's* receive capacity.
#[rstest]
fn on_logon_accepts_any_or_absent_peer_max_message_size(
    #[values(None, Some(u16::MAX))] peer_max: Option<u16>,
) {
    let mut driver = EngineDriver::new(SessionSettings {
        max_message_size: const { nz_len(4096) },
        ..Default::default()
    });
    let msg = match peer_max {
        Some(limit) => test_helpers::logon_with_max_message_size(
            1,
            fix_str!("TARGET"),
            fix_str!("SENDER"),
            limit,
        ),
        None => inbound_logon(1),
    };
    let out = driver.step_input(msg);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert!(driver.session_end().is_none());
}

/// Both initiator and acceptor advertise their own `MaxMessageSize(383)`
/// (FIX Session Layer Section 4.3.6).
#[rstest]
#[case::initiator(true, 8192)]
#[case::acceptor(false, 4096)]
fn outgoing_logon_advertises_max_message_size(#[case] initiator: bool, #[case] limit: u16) {
    let mut driver = EngineDriver::new(SessionSettings {
        max_message_size: nz_len(limit),
        ..Default::default()
    });
    let out = if initiator {
        driver.open_initiator(SessionStart::Resume)
    } else {
        driver.step_input(inbound_logon(1))
    };
    assert_eq!(out.len(), 1);
    assert_eq!(expect_logon(&out[0]).max_message_size, Some(limit));
}

/// Initiator proposes its configured `HeartBtInt` (or `0` when heartbeats are
/// disabled; FIX Transport Section 5.1).
#[rstest]
#[case::configured(NonZeroU16::new(30), 30, Some(Duration::from_secs(30)))]
#[case::disabled(None, 0, None)]
fn send_logon_request_proposes_configured_heart_bt_int(
    #[case] configured: Option<NonZeroU16>,
    #[case] expected_wire: Int,
    #[case] expected_interval: Option<Duration>,
) {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: configured,
        ..Default::default()
    });
    assert_eq!(driver.heartbeat_interval(), expected_interval);

    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_eq!(expect_logon(&out[0]).heart_bt_int, expected_wire);
    assert_eq!(driver.heartbeat_interval(), expected_interval);
}

/// The acceptor adopts and echoes the *initiator's* `HeartBtInt` (including `0`,
/// which disables regular heartbeats and parks deadlines), ignoring its own
/// configured `heartbeat_interval` setting.
#[rstest]
#[case::nonzero(45, Some(Duration::from_secs(45)))]
#[case::disabled_zero(0, None)]
fn on_logon_acceptor_adopts_and_echoes_initiator_heart_bt_int(
    #[case] offered: Int,
    #[case] expected_interval: Option<Duration>,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.step_input(inbound_logon_with(1, offered, None, None));

    assert!(driver.session_end().is_none());
    assert_eq!(driver.heartbeat_interval(), expected_interval);
    if expected_interval.is_none() {
        assert!(driver.next_deadline().is_none());
    }
    assert_eq!(out.len(), 1);
    assert_eq!(expect_logon(&out[0]).heart_bt_int, offered);
}

/// A negative `HeartBtInt(108)` draws `Reject(ValueIsIncorrect, tag 108)` +
/// `Logout("Invalid HeartBtInt(108)")` + disconnect, consumes the expected
/// sequence number, and preserves storage history (Scenarios 1S(d), 14(e)).
#[tokio::test]
async fn on_logon_acceptor_negative_heart_bt_int_rejects_and_preserves_history() {
    let (mut storage, history) = seed_history_heartbeat();
    storage.set_next_sender_msg_seq_num(nz_seq(5000)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(5000)).unwrap();

    let mut driver = EngineDriver::with_storage(SessionSettings::default(), storage);
    let out = driver.step_input(inbound_logon_with(5000, -1, None, None));

    driver.assert_validation_error(5000, ValidationError::InvalidHeartBtInt);
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].msg_seq_num(), 5000);
    assert_reject(
        &out[0],
        5000,
        Some(108),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert_eq!(out[1].msg_seq_num(), 5001);
    assert_logout_text(&out[1], fix_str!("Invalid HeartBtInt(108)"));
    assert_eq!(driver.next_sender(), 5002);
    assert_eq!(driver.next_target(), 5001);
    assert_eq!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .unwrap(),
        history.as_slice()
    );
}

/// Scenario 1S(d) + 2(k): an opening `Logon<A>` with a CompID mismatch draws
/// `Reject(CompIdProblem)` + `Logout` carrying the same `Text(58)`, consumes
/// `NextNumIn`, and disconnects.
#[test]
fn on_logon_bad_comp_id_rejects_increments_and_logs_out_with_text() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("WRONG"),
        fix_str!("SENDER"),
    ));

    driver.assert_closing(SessionEndReason::InvalidCompId);
    assert_eq!(driver.next_target(), 2);
    assert_eq!(out.len(), 2);
    let reject = assert_reject(&out[0], 1, Some(49), SessionRejectReasonBase::CompIdProblem);
    let reject_text = reject.text.expect("Reject must carry Text");
    assert_logout_text(&out[1], &reject_text);
}

/// Scenario 1B(d) / Section 4.3.4: an initiator refuses a Logon ACK that does
/// not echo its proposed `HeartBtInt` with Logout + disconnect, keeping its own
/// proposed interval intact.
#[test]
fn on_logon_initiator_refuses_an_ack_that_does_not_echo_its_heart_bt_int() {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: NonZeroU16::new(30),
        ..Default::default()
    });
    let _ = driver.open_initiator(SessionStart::Resume);

    let out = driver.step_input(inbound_logon_with(1, 5, None, None));
    driver.assert_validation_error(1, ValidationError::HeartBtIntMismatch { expected: 30 });
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(out.len(), 1);
    assert_logout_text(
        &out[0],
        fix_str!("HeartBtInt(108) not echoed: expected 30, got 5"),
    );
    assert_eq!(driver.next_target(), 1);
    assert_eq!(driver.heartbeat_interval(), Some(Duration::from_secs(30)));
}

#[rstest]
#[case::acceptor(false)]
#[case::initiator(true)]
fn on_logon_too_high_seq_triggers_resend_and_drains_parked_logon(#[case] initiator: bool) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }

    let out = driver.step_input(inbound_logon(5));
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), 1);

    if initiator {
        assert_single_resend_request(&out, 1, 4);
    } else {
        assert_eq!(out.len(), 2);
        assert_msg_type(&out[0], MsgTypeBase::Logon);
        assert_resend_request(&out[1], 1, 4);
    }

    // Filling 1..=4 drains the parked Logon at seq 5 so NextNumIn advances to 6.
    for seq in 1..=4 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert_eq!(driver.next_target(), 6);
}

/// A Logon whose `MsgSeqNum` is too low (no reset, no PossDup) is a fatal
/// desync - Logout + disconnect, no Logon ACK.
#[test]
fn on_logon_too_low_logs_out_and_disconnects() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.set_next_target(5);

    let out = driver.step_input(inbound_logon(1));
    driver.assert_closing(SessionEndReason::MsgSeqNumTooLow);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

#[rstest]
#[case::expected_sequence(0, false)]
#[case::above_sequence(3, false)]
#[case::reset(0, true)]
#[tokio::test]
async fn refused_logons_can_preserve_incoming_sequence_and_history(
    #[values(None, Some(false), Some(true))] logout_disconnect: Option<bool>,
    #[values(1, 40)] next_target: SeqNum,
    #[case] seq_offset: SeqNum,
    #[case] reset: bool,
) {
    let send_logout = logout_disconnect.is_some();
    let seq_num = if reset { 1 } else { next_target + seq_offset };
    let (mut storage, history) = seed_history_heartbeat();
    storage.set_next_sender_msg_seq_num(nz_seq(20)).unwrap();
    storage
        .set_next_target_msg_seq_num(nz_seq(next_target))
        .unwrap();

    for attempt in 1..=3 {
        let mut driver = EngineDriver::with_storage(
            SessionSettings {
                accept_reset_on_connect: true,
                preserve_seq_num_on_logon_refusal: true,
                ..Default::default()
            },
            storage,
        );
        let action = match logout_disconnect {
            Some(disconnect) => InputAction::Logout {
                session_status: None,
                text: Some(Cow::Borrowed(fix_str!("Logon refused"))),
                disconnect,
            },
            None => InputAction::Disconnect,
        };
        driver.handler_mut().push_admin_action(action);

        let out = driver.step_input(inbound_logon_with(seq_num, 30, Some(reset), None));
        driver.assert_closing(SessionEndReason::ApplicationForcedDisconnect);
        assert!(driver.next_deadline().is_none());
        if send_logout {
            assert_eq!(out.len(), 1);
            assert_msg_type(&out[0], MsgTypeBase::Logout);
            assert_eq!(out[0].header.msg_seq_num, 20 + attempt - 1);
        } else {
            assert!(out.is_empty());
        }
        storage = driver.into_storage();
        assert_eq!(storage.next_target_msg_seq_num().get(), next_target);
        assert_eq!(
            storage.next_sender_msg_seq_num().get(),
            if send_logout { 20 + attempt } else { 20 }
        );
        assert_eq!(
            storage.fetch(nz_seq(1), nz_seq(1)).await.unwrap(),
            history.as_slice()
        );
    }

    let mut driver = EngineDriver::with_storage(SessionSettings::default(), storage);
    let out = driver.step_input(inbound_logon(next_target));
    assert!(driver.session_end().is_none());
    assert_eq!(driver.next_target(), next_target + 1);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_eq!(out[0].header.msg_seq_num, if send_logout { 23 } else { 20 });
}

#[rstest]
#[case::expected_sequence(0, false)]
#[case::above_sequence(3, false)]
#[case::reset(0, true)]
fn logon_refusal_consumes_only_the_expected_incoming_sequence_by_default(
    #[values(1, 40)] next_target: SeqNum,
    #[case] seq_offset: SeqNum,
    #[case] reset: bool,
    #[values(
        InputAction::Disconnect,
        InputAction::Logout {
            session_status: None,
            text: None,
            disconnect: true,
        },
        InputAction::Logout {
            session_status: None,
            text: None,
            disconnect: false,
        },
        InputAction::Reject {
            reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
            text: None,
            tag: None,
        },
    )]
    action: InputAction,
) {
    let seq_num = if reset { 1 } else { next_target + seq_offset };

    let mut driver = EngineDriver::new(SessionSettings {
        accept_reset_on_connect: true,
        ..Default::default()
    });
    driver.set_next_target(next_target);
    driver.handler_mut().push_admin_action(action);

    let _ = driver.step_input(inbound_logon_with(seq_num, 30, Some(reset), None));
    assert_eq!(
        driver.next_target(),
        if seq_num == next_target {
            next_target + 1
        } else {
            next_target
        }
    );
    driver.assert_closing(SessionEndReason::ApplicationForcedDisconnect);
    assert!(driver.send_app_order().is_empty());
}

#[rstest]
#[case::no_text(None, None)]
#[case::empty_text(Some(fix_str!("")), None)]
#[case::custom_text(Some(fix_str!("Bad credentials")), Some(fix_str!("Bad credentials")))]
fn rejected_logon_consumes_sequence_regardless_of_preserve_policy(
    #[values(false, true)] preserve: bool,
    #[values(false, true)] initiator: bool,
    #[case] reject_text: Option<&'static FixStr>,
    #[case] expected_reject_text: Option<&'static FixStr>,
) {
    let mut driver = EngineDriver::new(SessionSettings {
        preserve_seq_num_on_logon_refusal: preserve,
        ..Default::default()
    });
    if initiator {
        assert_eq!(driver.open_initiator(SessionStart::Resume).len(), 1);
    }
    driver.handler_mut().push_admin_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: reject_text.map(Cow::Borrowed),
        tag: Some(554),
    });

    let out = driver.step_input(inbound_logon(1));
    assert_eq!(driver.next_target(), 2);
    driver.assert_closing(SessionEndReason::ApplicationForcedDisconnect);
    assert_eq!(out.len(), 2);
    let first_seq = if initiator { 2 } else { 1 };
    assert_eq!(driver.next_sender(), first_seq + 2);
    assert_eq!(out[0].msg_seq_num(), first_seq);
    let reject = assert_reject(
        &out[0],
        1,
        Some(554),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert_eq!(reject.ref_msg_type.as_deref(), Some(fix_str!("A")));
    assert_eq!(reject.text.as_deref(), expected_reject_text);

    let expected_logout_text =
        expected_reject_text.unwrap_or(fix_str!("Logon rejected by application"));
    assert_eq!(out[1].msg_seq_num(), first_seq + 1);
    let logout = assert_logout_text(&out[1], expected_logout_text);
    assert!(logout.session_status.is_none());
}

#[rstest]
#[case::reject(0)]
#[case::logout_disconnect(1)]
#[case::logout_no_disconnect(2)]
#[case::disconnect(3)]
fn opening_logon_refusal_closes_immediately_and_holds_staged_app(
    #[values(
        OpeningRole::Acceptor,
        OpeningRole::InitiatorResume,
        OpeningRole::InitiatorReset
    )]
    role: OpeningRole,
    #[case] mode: u8,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    match role {
        OpeningRole::Acceptor => {}
        OpeningRole::InitiatorResume => {
            assert_eq!(driver.open_initiator(SessionStart::Resume).len(), 1);
        }
        OpeningRole::InitiatorReset => {
            assert_eq!(driver.open_initiator(SessionStart::Reset).len(), 1);
        }
    }
    driver.stage_app_order();
    let action = match mode {
        0 => InputAction::Reject {
            reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
            text: Some(Cow::Borrowed(fix_str!("Not authorized"))),
            tag: None,
        },
        1 | 2 => InputAction::Logout {
            session_status: Some(SessionStatusBase::SessionLogoutComplete.into()),
            text: Some(Cow::Borrowed(fix_str!("Session refused"))),
            disconnect: mode == 1,
        },
        _ => InputAction::Disconnect,
    };
    driver.handler_mut().push_admin_action(action);

    let reset_start = matches!(role, OpeningRole::InitiatorReset);
    let out = driver.step_input(inbound_logon_with(1, 30, reset_start.then_some(true), None));

    driver.assert_closing_reset(SessionEndReason::ApplicationForcedDisconnect, false);
    assert!(driver.next_deadline().is_none());
    assert_eq!(driver.handler().app_out_count(), 0);
    assert_eq!(driver.next_target(), 2);

    let first_seq = if matches!(role, OpeningRole::Acceptor) {
        1
    } else {
        2
    };
    match mode {
        0 => {
            assert_eq!(out.len(), 2);
            assert_eq!(out[0].msg_seq_num(), first_seq);
            assert_msg_type(&out[0], MsgTypeBase::Reject);
            assert_eq!(out[1].msg_seq_num(), first_seq + 1);
            let expected_logout = if reset_start {
                fix_str!("Reset Logon acknowledgement rejected by application")
            } else {
                fix_str!("Not authorized")
            };
            assert_logout_text(&out[1], expected_logout);
        }
        1 | 2 => {
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].msg_seq_num(), first_seq);
            let logout = assert_logout_text(&out[0], fix_str!("Session refused"));
            assert_eq!(
                logout.session_status,
                Some(SessionStatusBase::SessionLogoutComplete.into())
            );
        }
        _ => assert!(out.is_empty()),
    }
}

#[rstest]
#[case::default_text(None, fix_str!("Logon rejected by application"))]
#[case::custom_text(Some(fix_str!("Reset policy violation")), fix_str!("Reset policy violation"))]
#[tokio::test]
async fn rejected_peer_reset_logon_in_established_closes_without_resetting_storage(
    #[values(1, 9)] next_target: SeqNum,
    #[case] text: Option<&'static FixStr>,
    #[case] expected_logout: &'static FixStr,
) {
    let (mut storage, history) = seed_history_heartbeat();
    storage.set_next_sender_msg_seq_num(nz_seq(5)).unwrap();
    storage
        .set_next_target_msg_seq_num(nz_seq(next_target))
        .unwrap();

    let mut driver = EngineDriver::logged_on_with_storage(
        SessionSettings {
            accept_reset_in_session: true,
            ..Default::default()
        },
        storage,
    );
    driver.stage_app_order();
    driver.handler_mut().push_admin_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: text.map(Cow::Borrowed),
        tag: Some(141),
    });

    let out = driver.step_input(inbound_logon_with(1, 30, Some(true), None));

    driver.assert_closing_reset(SessionEndReason::ApplicationForcedDisconnect, false);
    assert_eq!(driver.handler().app_out_count(), 1);
    assert_eq!(out.len(), 3);
    assert_eq!(out[0].msg_seq_num(), 5);
    assert_eq!(out[1].msg_seq_num(), 6);
    assert_reject(
        &out[1],
        1,
        Some(141),
        SessionRejectReasonBase::ValueIsIncorrect,
    );
    assert_eq!(out[2].msg_seq_num(), 7);
    assert_logout_text(&out[2], expected_logout);
    assert_eq!(driver.next_sender(), 8);
    assert_eq!(
        driver.next_target(),
        if next_target == 1 { 2 } else { next_target }
    );
    assert_eq!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .unwrap(),
        history.as_slice()
    );
}

#[rstest]
fn opening_logon_missing_orig_sending_time_rejects_logs_out_and_disconnects(
    #[values(false, true)] initiator: bool,
    #[values(false, true)] body_error: bool,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    if initiator {
        assert_eq!(driver.open_initiator(SessionStart::Resume).len(), 1);
    }

    let out = if body_error {
        let mut header = test_helpers::inbound_header(1);
        header.poss_dup_flag = Some(true);
        let error = test_helpers::body_reject_error(
            fix_str!("A"),
            header,
            Some(108),
            SessionRejectReasonBase::IncorrectDataFormatForValue,
        );
        driver.step_deserialize_error(error)
    } else {
        let mut logon = inbound_logon(1);
        logon.set_poss_dup_flag(Some(true));
        driver.step_input(logon)
    };

    if !body_error {
        driver.assert_validation_error(1, ValidationError::MissingOrigSendingTime);
    } else {
        assert!(driver.handler().input_errors().is_empty());
    }
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(driver.next_target(), 2);
    driver.assert_closing(SessionEndReason::InvalidLogonState);
    assert_eq!(out.len(), 2);
    let expected_text = fix_str!("Required tag missing: OrigSendingTime(122)");
    let reject = assert_reject(
        &out[0],
        1,
        Some(122),
        SessionRejectReasonBase::RequiredTagMissing,
    );
    assert_eq!(reject.text.as_deref(), Some(expected_text));
    assert_logout_text(&out[1], expected_text);
}

/// Tag `789=1` triggers implicit replay of 1..=4 plus a GapFill over the
/// opening Logon at seq 5 (`NewSeqNo=6`) without overshooting, for both roles.
#[rstest]
fn on_logon_with_tag_789_replays_history_and_gap_fills_opening_logon(
    #[values(false, true)] initiator: bool,
) {
    let storage = seed_sent_orders(4);
    assert_eq!(storage.next_sender_msg_seq_num().get(), 5);

    let mut driver = EngineDriver::with_storage(
        SessionSettings {
            enable_next_expected_msg_seq_num: true,
            ..Default::default()
        },
        storage,
    );

    if initiator {
        let opening = driver.open_initiator(SessionStart::Resume);
        assert_eq!(opening.len(), 1);
        assert_msg_type(&opening[0], MsgTypeBase::Logon);
        assert_eq!(opening[0].msg_seq_num(), 5);
        assert_eq!(driver.next_sender(), 6);
    }

    let out = driver.step_input(inbound_logon_with(1, 30, None, Some(1)));
    assert!(driver.session_end().is_none());

    let replay_slice = if initiator {
        assert_eq!(out.len(), 5);
        &out[..]
    } else {
        assert_eq!(out.len(), 6);
        assert_msg_type(&out[0], MsgTypeBase::Logon);
        assert_eq!(out[0].msg_seq_num(), 5);
        &out[1..]
    };
    for (idx, seq) in (1..=4).enumerate() {
        assert_eq!(replay_slice[idx].msg_seq_num(), seq);
        assert_eq!(replay_slice[idx].poss_dup_flag(), Some(true));
    }
    assert_gap_fill(&replay_slice[4], 5, 6);
}

/// EP124 / Scenario 1S(d): `NextExpectedMsgSeqNum(789)` above `NextNumOut`
/// carries `SessionStatus=ReceivedNextExpectedMsgSeqNumTooHigh`, while `789=0`
/// carries no status; both refuse with Logout + disconnect and no implicit
/// resend.
#[rstest]
#[case::too_high(3, 5, Some(SessionStatusBase::ReceivedNextExpectedMsgSeqNumTooHigh))]
#[case::zero(1, 0, None)]
fn on_logon_invalid_tag_789_logs_out_and_disconnects(
    #[case] next_sender: SeqNum,
    #[case] offered_789: SeqNum,
    #[case] expected_status: Option<SessionStatusBase>,
) {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    driver.set_next_sender(next_sender);

    let out = driver.step_input(inbound_logon_with(1, 30, None, Some(offered_789)));
    driver.assert_validation_error(
        1,
        ValidationError::InvalidNextExpectedMsgSeqNum { next_sender },
    );
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing(SessionEndReason::InvalidLogonState);

    assert_eq!(out.len(), 1);
    assert_eq!(
        expect_logout(&out[0]).session_status,
        expected_status.map(Into::into)
    );
}

/// The logon deadline is armed while the handshake is incomplete and disarmed
/// once establishment completes, anchored on session start.
#[test]
fn logon_deadline_covers_every_incomplete_handshake() {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: None,
        ..Default::default()
    });
    let idle_deadline = driver.next_deadline().expect("armed while Idle");

    let _ = driver.open_initiator(SessionStart::Resume);
    assert_eq!(driver.next_deadline(), Some(idle_deadline));

    let out = driver.step_input(inbound_logon_with(1, 0, None, None));
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    assert!(driver.next_deadline().is_none());
}

#[test]
fn on_logon_timeout_sets_disconnect_no_messages() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);

    let out = driver.step_timeout(TimeoutEvent::Logon);
    assert!(driver.session_end().is_some());
    assert!(out.is_empty());
}

#[tokio::test(start_paused = true)]
async fn acceptor_opening_logon_adopts_negotiated_heartbeat_deadlines() {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: NonZeroU16::new(60),
        auto_disconnect_after_no_logon_response: Duration::from_secs(120),
        ..Default::default()
    });
    assert_eq!(
        driver.next_deadline(),
        Some(driver.now() + Duration::from_secs(120))
    );

    time::advance(Duration::from_secs(2)).await;

    // Peer proposes HeartBtInt=5 -> adopts 5s and arms output=5s, input=6s.
    let out = driver.step_input(inbound_logon_with(1, 5, None, None));
    assert_eq!(out.len(), 1);
    assert_eq!(expect_logon(&out[0]).heart_bt_int, 5);
    assert_eq!(driver.heartbeat_interval(), Some(Duration::from_secs(5)));
    assert_eq!(
        driver.next_deadline(),
        Some(driver.now() + Duration::from_secs(5))
    );

    time::advance(Duration::from_secs(5)).await;
    let out = driver.poll_timeouts();
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Heartbeat);
    assert!(driver.next_deadline().unwrap() > driver.now());

    time::advance(Duration::from_secs(1)).await;
    let out = driver.poll_timeouts();
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert!(driver.next_deadline().unwrap() > driver.now());
}

#[test]
fn acceptor_logon_accepted_gates_app_sends_reset_and_end_context_until_opening_completes() {
    // Write failure while flushing the opening Logon ACK ends in EndContext::Logon.
    let mut pre_flush_fail = EngineDriver::new(SessionSettings::default());
    pre_flush_fail.fail_next_write(io::Error::from(io::ErrorKind::BrokenPipe));
    assert!(pre_flush_fail.step_input(inbound_logon(1)).is_empty());
    let end = pre_flush_fail.assert_end_context(EndContext::Logon);
    assert_matches!(
        &end.termination,
        Termination::IoError {
            operation: IoOperation::Write,
            error,
        } if error.kind() == io::ErrorKind::BrokenPipe
    );

    // Before mark_opening_complete(), LogonAccepted holds app sends, ignores
    // running-session resets, and reports EndContext::Logon on transport loss.
    let mut pre_ready = EngineDriver::new(SessionSettings::default());
    let out = pre_ready.open_acceptor_pending(inbound_logon(1));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert!(pre_ready.send_app_order().is_empty());
    assert!(
        pre_ready
            .step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert_eq!(pre_ready.handler().app_out_count(), 0);
    assert_eq!(pre_ready.handler().admin_out_count(), 1);

    let mut pre_ready_eof = EngineDriver::new(SessionSettings::default());
    let _ = pre_ready_eof.open_acceptor_pending(inbound_logon(1));
    pre_ready_eof.step_transport_error(Termination::PeerClose);
    pre_ready_eof.assert_end_context(EndContext::Logon);

    // After mark_opening_complete(), the session enters Established.
    assert!(pre_ready.complete_opening().is_empty());
    let out = pre_ready.send_app_order();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);

    let out = pre_ready.step_control(ControlMsg::ResetRunningSession);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert_eq!(out[0].msg_seq_num(), 3);

    pre_ready.step_transport_error(Termination::PeerClose);
    pre_ready.assert_end_context(EndContext::Established);
}

#[test]
fn reconnect_after_rejected_logon_sends_opening_ack_before_implicit_replay_and_completes_opening() {
    let settings = SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    };
    let mut first_conn = EngineDriver::new(settings.clone());
    first_conn
        .handler_mut()
        .push_admin_action(InputAction::Reject {
            reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
            text: None,
            tag: None,
        });

    let out = first_conn.step_input(inbound_logon(1));
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(out[1].msg_seq_num(), 2);
    first_conn.assert_closing(SessionEndReason::ApplicationForcedDisconnect);

    // Reconnect requests implicit replay from 34=1 via 789=1: Logon ACK(3)
    // precedes PossDup Reject(1) and GapFill(2..=3 -> 4), then enters Established.
    let mut driver = EngineDriver::with_storage(settings, first_conn.into_storage());
    let out = driver.step_input(inbound_logon_with(2, 30, None, Some(1)));
    assert_eq!(out.len(), 3);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_eq!(out[0].msg_seq_num(), 3);
    assert_msg_type(&out[1], MsgTypeBase::Reject);
    assert_eq!(out[1].msg_seq_num(), 1);
    assert_eq!(out[1].poss_dup_flag(), Some(true));
    assert_gap_fill(&out[2], 2, 4);

    let out = driver.send_app_order();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 4);

    let out = driver.step_control(ControlMsg::ResetRunningSession);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert_eq!(out[0].msg_seq_num(), 5);

    driver.step_transport_error(Termination::PeerClose);
    driver.assert_end_context(EndContext::Established);
}

/// An opening `Logon<A>` (without `141=Y`) below `NextNumIn` ends the
/// connection with `Logout(ReceivedMsgSeqNumTooLow)` even when
/// `PossDupFlag(43)=Y` carries a valid `OrigSendingTime(122) <= SendingTime(52)`
/// (FIX Session Layer §4.3.11, §4.8.5).
#[rstest]
#[case::acceptor(false)]
#[case::initiator(true)]
fn opening_logon_poss_dup_too_low_logs_out_without_advancing(#[case] initiator: bool) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.set_next_target(5);
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }

    let mut logon = inbound_logon(2);
    logon.set_poss_dup_flag(Some(true));
    logon.set_orig_sending_time(Some(logon.sending_time()));

    let out = driver.step_input(logon);
    driver.assert_validation_error(2, ValidationError::MsgSeqNumTooLow { expected: 5 });
    assert!(driver.handler().admin_in().is_empty());
    driver.assert_closing(SessionEndReason::MsgSeqNumTooLow);
    assert_eq!(driver.next_target(), 5);
    assert_eq!(out.len(), 1);
    let logout = expect_logout(&out[0]);
    assert_eq!(
        logout.session_status,
        Some(SessionStatusBase::ReceivedMsgSeqNumTooLow.into())
    );
    assert_eq!(
        logout.text.as_deref(),
        Some(fix_str!("MsgSeqNum too low, expected 5, got 2"))
    );
}

/// `PossDupFlag(43)=Y` indicates only a *possible* duplicate: an opening
/// `Logon<A>` at or above `NextNumIn` with valid `OrigSendingTime(122)` is
/// accepted normally for both roles (FIX Session Layer §4.3.11, §4.8.4).
#[rstest]
#[case::acceptor_in_seq(false, 5)]
#[case::acceptor_too_high(false, 7)]
#[case::initiator_in_seq(true, 5)]
#[case::initiator_too_high(true, 7)]
fn opening_logon_poss_dup_at_or_above_expected_establishes_session(
    #[case] initiator: bool,
    #[case] seq_num: SeqNum,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.set_next_target(5);
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }

    let mut logon = inbound_logon(seq_num);
    logon.set_poss_dup_flag(Some(true));
    logon.set_orig_sending_time(Some(logon.sending_time()));

    let out = driver.step_input(logon);
    assert!(driver.session_end().is_none());
    match (initiator, seq_num == 5) {
        (false, true) => {
            assert_eq!(out.len(), 1);
            assert_msg_type(&out[0], MsgTypeBase::Logon);
            assert_eq!(driver.next_target(), 6);
        }
        (false, false) => {
            assert_eq!(out.len(), 2);
            assert_msg_type(&out[0], MsgTypeBase::Logon);
            assert_resend_request(&out[1], 5, 6);
            assert_eq!(driver.next_target(), 5);
        }
        (true, true) => {
            assert!(out.is_empty());
            assert_eq!(driver.next_target(), 6);
        }
        (true, false) => {
            assert_single_resend_request(&out, 5, 6);
            assert_eq!(driver.next_target(), 5);
        }
    }
    assert_eq!(driver.send_app_order().len(), 1);
}
