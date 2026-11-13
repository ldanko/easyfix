use std::{assert_matches, borrow::Cow, io, num::NonZeroU16};

use easyfix_core::{
    base_messages::{
        AdminBase, EncryptMethodBase, MsgTypeBase, SessionRejectReasonBase, SessionStatusBase,
    },
    basic_types::{ApplVerId, FixStr},
    deserializer::raw_message,
    fix_str,
    message::{HeaderAccess, SessionMessage},
};
use easyfix_test_messages::Message;
use rstest::rstest;
use tokio::time::{self, Duration};

use super::support::{EngineDriver, RecordedInputError, TimeoutEvent, assert_msg_type};
use crate::{
    application::{
        EndContext, InputAction, IoOperation, SessionEndReason, Termination, ValidationError,
    },
    initiator::SessionStart,
    io::ControlMsg,
    messages_storage::{InMemoryStorage, MessagesStorage},
    settings::SessionSettings,
    test_helpers::{self, as_admin, nz_len, nz_seq},
};

#[track_caller]
fn seed_history_heartbeat() -> (InMemoryStorage, Vec<u8>) {
    let mut seed = EngineDriver::logged_on(SessionSettings::default());
    let out = seed.step_timeout(TimeoutEvent::Output);
    assert_eq!(out.len(), 1);
    let history = seed.last_raw_wire()[0].clone();
    (seed.into_storage(), history)
}

#[test]
fn send_logon_request_produces_logon_and_sets_logon_sent() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    // Still awaiting peer's Logon response, so app sends remain held.
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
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

    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num: 1,
            error: ValidationError::UnsupportedEncryptMethod,
            ..
        }]
    );
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState)),
        "{method}"
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert_eq!(out.len(), 1);
    let expected = format!("Unsupported EncryptMethod(98) value {method}; only 0 is supported");
    assert_matches!(as_admin(&out[0]), AdminBase::Logout(l)
        if l.text.as_deref().is_some_and(|text| text.as_utf8() == expected));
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
    assert_matches!(as_admin(&out[0]), AdminBase::Reject(r)
        if r.session_reject_reason == Some(expected.into()) && r.ref_tag_id == Some(98)
            && r.ref_seq_num == 1 && r.ref_msg_type.as_deref() == Some(fix_str!("A")));
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

#[rstest]
#[case(
    ValidationError::InvalidHeartBtInt,
    EngineDriver::new(SessionSettings::default()),
    1,
    -1,
    None,
    None,
    false,
)]
#[case(
    ValidationError::HeartBtIntMismatch { expected: 30 },
    EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: true,
        ..Default::default()
    }),
    1,
    20,
    Some(true),
    None,
    false,
)]
#[case(
    ValidationError::InvalidNextExpectedMsgSeqNum { next_sender: 1 },
    EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    }),
    1,
    30,
    None,
    Some(0),
    false,
)]
#[case(
    ValidationError::InvalidSeqNumReset,
    EngineDriver::new(SessionSettings {
        accept_reset_on_connect: true,
        ..Default::default()
    }),
    2,
    30,
    Some(true),
    None,
    false,
)]
#[case(
    ValidationError::SeqNumResetNotAllowed,
    EngineDriver::new(SessionSettings::default()),
    1,
    30,
    Some(true),
    None,
    true
)]
#[case(
    ValidationError::SeqNumResetNotAllowed,
    EngineDriver::new(SessionSettings {
        accept_reset_on_connect: false,
        ..Default::default()
    }),
    1,
    30,
    Some(true),
    None,
    false,
)]
#[case(
    ValidationError::SeqNumResetNotAllowed,
    EngineDriver::logged_on(SessionSettings {
        accept_reset_in_session: false,
        ..Default::default()
    }),
    1,
    30,
    Some(true),
    None,
    false,
)]
fn logon_validation_reports_typed_failure_before_reacting(
    #[case] expected: ValidationError,
    #[case] mut driver: EngineDriver,
    #[case] seq: u32,
    #[case] heartbeat: i64,
    #[case] reset: Option<bool>,
    #[case] next_expected: Option<u32>,
    #[case] initiator: bool,
) {
    if initiator {
        let _ = driver.open_initiator(SessionStart::Resume);
    }
    let msg = test_helpers::logon_with_options(
        seq,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        heartbeat,
        reset,
        next_expected,
    );
    let out = driver.step_input(msg);

    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num,
            error,
            ..
        }] if *seq_num == seq && *error == expected
    );
    assert!(
        driver.handler().admin_in().is_empty(),
        "invalid Logon must not reach on_admin_msg_in ({expected:?})"
    );
    assert!(driver.session_end().is_some(), "{expected:?}");
    assert!(!out.is_empty(), "{expected:?}");
}

#[rstest]
fn invalid_encrypt_method_does_not_override_header_verdict(
    #[values("1", "99")] method: &'static str,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    let bytes = test_helpers::logon_bytes_with_encrypt_method(1, method, false);
    let out = match Message::from_raw_message(raw_message(&bytes).unwrap().1) {
        Ok(msg) => driver.step_input(msg),
        Err(error) => driver.step_deserialize_error(error),
    };
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::MsgSeqNumTooLow))
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5);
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
    let out = match Message::from_raw_message(raw_message(&bytes).unwrap().1) {
        Ok(msg) => driver.step_input(msg),
        Err(error) => driver.step_deserialize_error(error),
    };
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert_eq!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .unwrap(),
        history.as_slice()
    );
    if running && method == "99" {
        // A failed body cannot establish ResetSeqNumFlag=Y. The
        // existing logon-state gate wins before the body verdict.
        assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 40);
        assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);
        assert!(out.is_empty());
        return;
    }
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    if method == "99" {
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].msg_seq_num(), 40);
        assert_matches!(as_admin(&out[0]), AdminBase::Reject(r)
            if r.session_reject_reason == Some(SessionRejectReasonBase::ValueIsIncorrect.into()));
        assert_eq!(out[1].msg_seq_num(), 41);
        assert_msg_type(&out[1], MsgTypeBase::Logout);
        assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 42);
    } else {
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].msg_seq_num(), 40);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
        assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 41);
    }
}

#[rstest]
fn unsupported_encrypt_method_respects_reset_acknowledgement_boundary(
    #[values("1", "99")] method: &'static str,
) {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Reset);

    let bytes = test_helpers::logon_bytes_with_encrypt_method(1, method, true);
    let out = match Message::from_raw_message(raw_message(&bytes).unwrap().1) {
        Ok(msg) => driver.step_input(msg),
        Err(error) => driver.step_deserialize_error(error),
    };
    // Only a decoded, valid acknowledgement confirms the previous reset.
    let confirmed = method == "1";
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert_eq!(end.reset_unconfirmed, !confirmed);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    if !confirmed {
        assert_eq!(out.len(), 2);
        assert_matches!(as_admin(&out[0]), AdminBase::Reject(r)
            if r.session_reject_reason == Some(SessionRejectReasonBase::ValueIsIncorrect.into()));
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
    #[case] next_expected: u32,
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
    let ack = test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        -1,
        Some(true),
        Some(next_expected),
    );
    let out = driver.step_input(ack);

    assert_matches!(
        driver.handler().input_errors(),
        [RecordedInputError::Validation {
            seq_num: 1,
            error,
            ..
        }] if *error == expected
    );
    assert!(driver.handler().admin_in().is_empty());
    let end = driver.session_end().unwrap();
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::InvalidLogonState)
    );
    assert_eq!(end.reset_unconfirmed, !confirmed);
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        if confirmed { 2 } else { 1 }
    );
    if confirmed {
        assert_eq!(out.len(), 2);
        assert_msg_type(&out[0], MsgTypeBase::Reject);
        assert_msg_type(&out[1], MsgTypeBase::Logout);
    } else {
        assert_eq!(out.len(), 1);
        assert_msg_type(&out[0], MsgTypeBase::Logout);
    }
}

#[test]
fn outgoing_logon_request_carries_configured_default_appl_ver_id() {
    let mut driver = EngineDriver::new(SessionSettings {
        sender_default_appl_ver_id: ApplVerId::Fix50,
        ..Default::default()
    });
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.default_appl_ver_id, Some(ApplVerId::Fix50));
}

/// Wire-compatibility pin: unconfigured default settings must keep
/// emitting `1137=9` (FIX50SP2), exactly as before the ApplVerId retyping.
#[test]
fn default_settings_emit_wire_compatible_appl_ver_id() {
    let mut driver = EngineDriver::new(SessionSettings::default()); // no override
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.default_appl_ver_id, Some(ApplVerId::Fix50Sp2));
    assert_eq!(logon.default_appl_ver_id.unwrap().as_bytes(), b"9");
}

#[test]
fn outgoing_logon_response_carries_configured_default_appl_ver_id() {
    let mut driver = EngineDriver::new(SessionSettings {
        sender_default_appl_ver_id: ApplVerId::Fix50,
        ..Default::default()
    });
    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.default_appl_ver_id, Some(ApplVerId::Fix50));
    assert_eq!(logon.heart_bt_int, 30);
    assert!(logon.reset_seq_num_flag.is_none());
    // The emitted Logon must carry the mandatory EncryptMethod(98)=0.
    assert_eq!(logon.encrypt_method, EncryptMethodBase::None);
}

#[test]
fn acceptor_logon_response_echoes_reset_flag_and_next_expected_seq_num() {
    let mut driver = EngineDriver::new(SessionSettings {
        accept_reset_on_connect: true,
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });
    let out = driver.step_input(test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        Some(true),
        Some(1),
    ));
    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.reset_seq_num_flag, Some(true));
    assert_eq!(logon.next_expected_msg_seq_num, Some(2));
}

#[test]
fn on_logon_acceptor() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert!(driver.session_end().is_none());
    // Established: application sends are now accepted.
    let app_out = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert_eq!(app_out.len(), 1);
}

/// The session never judges the peer's `MaxMessageSize<383>` - not even a
/// value far above our own limit. Tag 383 states the *sender's* receive
/// capacity, so a peer able to take in more than us breaks nothing, and
/// whether any value is acceptable is the application's call (it gets the
/// Logon in `on_admin_msg_in`, ahead of the state transition). Pinned so
/// the check is not "restored" later.
#[test]
fn on_logon_peer_max_message_size_is_not_judged() {
    let mut driver = EngineDriver::new(SessionSettings {
        max_message_size: const { nz_len(4096) },
        ..Default::default()
    });

    let msg = test_helpers::logon_with_max_message_size(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        u16::MAX,
    );
    let out = driver.step_input(msg);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert!(driver.session_end().is_none());
}

/// A peer that states no limit is equally unremarkable - our own limit is
/// technical and stands regardless, it is simply never spoken of.
#[test]
fn on_logon_without_peer_max_message_size_is_accepted() {
    let mut driver = EngineDriver::new(SessionSettings {
        max_message_size: const { nz_len(4096) },
        ..Default::default()
    });

    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert!(driver.session_end().is_none());
}

/// The session states its own limit unconditionally - there is no setting
/// that silences tag 383, only a dictionary without the slot.
#[test]
fn send_logon_request_advertises_max_message_size() {
    let mut driver = EngineDriver::new(SessionSettings {
        max_message_size: const { nz_len(8192) },
        ..Default::default()
    });
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.max_message_size, Some(8192));
}

/// The acceptor states its own limit too - Section 4.3.6 has both peers specify
/// the maximum they support.
#[test]
fn acceptor_logon_response_advertises_max_message_size() {
    let mut driver = EngineDriver::new(SessionSettings {
        max_message_size: const { nz_len(4096) },
        ..Default::default()
    });

    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.max_message_size, Some(4096));
}

/// The acceptor adopts and echoes the *initiator's* HeartBtInt
/// and does not consult its own `heartbeat_interval` setting - whether the
/// offered value is acceptable is the application's call (`on_admin_msg_in` /
/// `on_admin_msg_out`). The setting is `Some(30)` yet the initiator offers 45,
/// which must be echoed.
#[test]
fn on_logon_acceptor_echoes_initiator_heart_bt_int() {
    // Default settings configure heartbeat_interval = Some(30).
    let mut driver = EngineDriver::new(SessionSettings::default());

    let msg =
        test_helpers::logon_with_options(1, fix_str!("TARGET"), fix_str!("SENDER"), 45, None, None);
    let out = driver.step_input(msg);
    assert!(driver.session_end().is_none());
    assert_eq!(driver.heartbeat_interval(), Some(Duration::from_secs(45)));

    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(
        logon.heart_bt_int, 45,
        "acceptor must echo the initiator's HeartBtInt, ignoring its own setting"
    );
}

/// A structurally invalid (negative) HeartBtInt is an invalid field value -
/// answered per Test Cases Section 4.4.1 Scenario 1S(d): the optional
/// `Reject(35=3)` with `SessionRejectReason=ValueIsIncorrect`, then the
/// mandatory `Logout(35=5)` with `Text(58)` referencing the error, then
/// disconnect. This is a session-layer concern, distinct from *policy*
/// refusal (acceptable-or-not), which is the application's via
/// `on_admin_msg_in`.
#[test]
fn on_logon_acceptor_negative_heart_bt_int_rejected() {
    let mut driver = EngineDriver::new(SessionSettings::default());

    let msg =
        test_helpers::logon_with_options(1, fix_str!("TARGET"), fix_str!("SENDER"), -1, None, None);
    let out = driver.step_input(msg);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );

    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(ref rj) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(
        rj.session_reject_reason.expect("reject reason must be set"),
        SessionRejectReasonBase::ValueIsIncorrect
    );
    assert_eq!(rj.ref_tag_id, Some(108)); // HeartBtInt

    assert_msg_type(&out[1], MsgTypeBase::Logout);
    let AdminBase::Logout(ref lo) = as_admin(&out[1]) else {
        panic!("expected Logout");
    };
    assert_eq!(
        lo.text.as_deref(),
        Some(fix_str!("Invalid HeartBtInt(108)"))
    );
}

/// The same Scenario 1S(d) shape for a Logon refused by the header checks
/// rather than by a body field: the Logout is not optional and must carry
/// the `Text(58)` that says why.
#[test]
fn on_logon_bad_comp_id_rejects_then_logs_out_with_text() {
    let mut driver = EngineDriver::new(SessionSettings::default());

    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("WRONG"),
        fix_str!("SENDER"),
    ));
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidCompId))
    );

    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(ref rj) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    let reject_text = rj.text.clone().expect("Reject must carry Text");

    assert_msg_type(&out[1], MsgTypeBase::Logout);
    let AdminBase::Logout(ref lo) = as_admin(&out[1]) else {
        panic!("expected Logout");
    };
    assert_eq!(lo.text, Some(reject_text));
}

/// Initiator proposes its configured HeartBtInt (FIX Transport Section 5.1).
#[test]
fn send_logon_request_heart_bt_int_from_settings() {
    // Default settings configure Some(30).
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.heart_bt_int, 30);
}

/// With no configured interval the initiator proposes HeartBtInt=0, i.e. no
/// heartbeats (FIX Transport Section 5.1).
#[test]
fn send_logon_request_no_heartbeat_interval_proposes_zero() {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: None,
        ..Default::default()
    });
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(logon.heart_bt_int, 0);
}

/// HeartBtInt=0 is valid and disables regular heartbeats (FIX Transport Section 5.1).
/// The acceptor adopts it, echoes 0, stays logged on, and reports heartbeats as
/// disabled so the IO loop parks its deadlines.
#[test]
fn on_logon_acceptor_zero_heart_bt_int_disables_heartbeats() {
    let mut driver = EngineDriver::new(SessionSettings::default());

    let msg =
        test_helpers::logon_with_options(1, fix_str!("TARGET"), fix_str!("SENDER"), 0, None, None);
    let out = driver.step_input(msg);
    assert!(driver.session_end().is_none());
    assert!(driver.heartbeat_interval().is_none());
    assert!(driver.next_deadline().is_none());

    assert_eq!(out.len(), 1);
    let AdminBase::Logon(logon) = as_admin(&out[0]) else {
        panic!("expected Logon");
    };
    assert_eq!(
        logon.heart_bt_int, 0,
        "acceptor echoes the disabled (0) interval"
    );
}

/// `heartbeat_interval()` is `Some` for a positive configured interval.
#[test]
fn heartbeat_interval_some_when_configured() {
    let driver = EngineDriver::new(SessionSettings::default());
    assert!(driver.heartbeat_interval().is_some());
}

/// `heartbeat_interval()` is `None` when the configured interval is `None`
/// (heartbeats disabled).
#[test]
fn heartbeat_interval_none_when_disabled() {
    let driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: None,
        ..Default::default()
    });
    assert!(driver.heartbeat_interval().is_none());
}

#[test]
fn on_logon_initiator_response() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.open_initiator(SessionStart::Resume);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);

    // Receive logon response: no additional Logon emitted (initiator doesn't send response).
    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    // Established: application sends now flow.
    let app_out = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert_eq!(app_out.len(), 1);
}

/// An invalid Logon acknowledgement is refused with Logout and disconnect
/// (FIX Session Layer Test Cases Scenario 1B(d)); both peers must share the
/// HeartBtInt value within the connection (Session Layer Section 4.3.4).
#[test]
fn on_logon_initiator_refuses_an_ack_that_does_not_echo_its_heart_bt_int() {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: NonZeroU16::new(30),
        ..Default::default()
    });
    let _ = driver.open_initiator(SessionStart::Resume);

    let msg =
        test_helpers::logon_with_options(1, fix_str!("TARGET"), fix_str!("SENDER"), 5, None, None);
    let out = driver.step_input(msg);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert_eq!(out.len(), 1);
    assert_matches!(as_admin(&out[0]), AdminBase::Logout(logout)
        if logout.text.as_deref() == Some(fix_str!("HeartBtInt(108) not echoed: expected 30, got 5")));
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);

    assert_eq!(
        driver.heartbeat_interval(),
        Some(Duration::from_secs(30)),
        "the proposed interval stays in force; the peer's counter-proposal has \
         no standing"
    );
}

#[test]
fn on_logon_too_high_seq() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    // msg seq=5 but target expects 1
    let out = driver.step_input(test_helpers::logon(
        5,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert!(driver.session_end().is_none());
    // Target seq NOT incremented yet (handled once gap 1..=4 closes).
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);

    // Logon response + ResendRequest on wire.
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_msg_type(&out[1], MsgTypeBase::ResendRequest);
    let AdminBase::ResendRequest(ref rr) = as_admin(&out[1]) else {
        panic!("expected ResendRequest");
    };
    assert_eq!(rr.begin_seq_no, 1);
    assert_eq!(rr.end_seq_no, 4);

    // Filling 1..=4 drains the parked Logon at seq 5 so NextNumIn advances to 6.
    for seq in 1..=4 {
        assert!(
            driver
                .step_input(test_helpers::heartbeat(seq, None))
                .is_empty()
        );
    }
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 6);
}

/// A Logon whose MsgSeqNum is too low (below NextNumIn, no reset, no PossDup)
/// is a fatal desync - Logout + disconnect, no Logon ack.
#[test]
fn on_logon_too_low_logs_out_and_disconnects() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(5))
        .unwrap();
    // Logon seq 1 << expected 5; no ResetSeqNumFlag, no PossDup.
    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::MsgSeqNumTooLow))
    );
    // Only Logout - no Logon ack is sent on the abort path.
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
}

/// Scenario 2(k): an in-sequence Logon with a CompID mismatch is rejected
/// with `CompIDProblem`, NextNumIn is INCREMENTED (step 2 of 2(k);
/// Session Layer 4.5.4 has no Logon exception), then Logout + disconnect.
#[test]
fn on_logon_comp_id_mismatch_rejects_increments_and_disconnects() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let out = driver.step_input(test_helpers::logon(1, fix_str!("EVIL"), fix_str!("SENDER")));
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidCompId))
    );
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    let AdminBase::Reject(ref reject) = as_admin(&out[0]) else {
        panic!("expected Reject");
    };
    assert_eq!(
        reject.session_reject_reason,
        Some(SessionRejectReasonBase::CompIdProblem.into())
    );
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    // Scenario 2(k) step 2: the rejected in-sequence Logon consumed its
    // seq num.
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
}

/// An in-sequence Logon rejected BY THE APPLICATION (InputAction::Reject)
/// increments NextNumIn (FIX Session Layer §4.5.4), sends Reject<3> followed
/// by Logout<5> carrying Text(58) (Test Cases Scenario 1S(d)), and closes the
/// connection.
#[test]
fn app_rejected_logon_increments_next_num_in() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    driver.handler_mut().push_admin_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: Some(Cow::Borrowed(fix_str!("rejected by application"))),
        tag: None,
    });
    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(out.len(), 2);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Reject(r)
            if r.ref_seq_num == 1
                && r.text.as_deref() == Some(fix_str!("rejected by application"))
    );
    assert_matches!(
        as_admin(&out[1]),
        AdminBase::Logout(l) if l.text.as_deref() == Some(fix_str!("rejected by application"))
    );
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 3);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
}

#[rstest]
#[case::expected_sequence(0, false)]
#[case::above_sequence(3, false)]
#[case::reset(0, true)]
#[tokio::test]
async fn refused_logons_can_preserve_incoming_sequence_and_history(
    #[values(None, Some(false), Some(true))] logout_disconnect: Option<bool>,
    #[values(1, 40)] next_target: u32,
    #[case] seq_offset: u32,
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

        let out = driver.step_input(test_helpers::logon_with_options(
            seq_num,
            fix_str!("TARGET"),
            fix_str!("SENDER"),
            30,
            Some(reset),
            None,
        ));
        assert_eq!(
            driver.session_end().map(|end| end.context),
            Some(EndContext::Closing(
                SessionEndReason::ApplicationForcedDisconnect
            ))
        );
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
    let out = driver.step_input(test_helpers::logon(
        next_target,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert!(driver.session_end().is_none());
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        next_target + 1
    );
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_eq!(out[0].header.msg_seq_num, if send_logout { 23 } else { 20 });
}

#[rstest]
#[case::expected_sequence(0, false)]
#[case::above_sequence(3, false)]
#[case::reset(0, true)]
fn logon_refusal_consumes_only_the_expected_incoming_sequence_by_default(
    #[values(1, 40)] next_target: u32,
    #[case] seq_offset: u32,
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
    driver
        .storage_mut()
        .set_next_target_msg_seq_num(nz_seq(next_target))
        .unwrap();
    driver.handler_mut().push_admin_action(action);

    let _ = driver.step_input(test_helpers::logon_with_options(
        seq_num,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        Some(reset),
        None,
    ));
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
        if seq_num == next_target {
            next_target + 1
        } else {
            next_target
        }
    );
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    assert!(
        driver
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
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
        let logon_out = driver.open_initiator(SessionStart::Resume);
        assert_eq!(logon_out.len(), 1);
    }
    driver.handler_mut().push_admin_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: reject_text.map(Cow::Borrowed),
        tag: Some(554),
    });

    let out = driver.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );
    assert_eq!(out.len(), 2);
    let expected_first_seq = if initiator { 2 } else { 1 };
    assert_eq!(out[0].msg_seq_num(), expected_first_seq);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Reject(r)
            if r.ref_seq_num == 1
                && r.ref_tag_id == Some(554)
                && r.ref_msg_type.as_deref() == Some(fix_str!("A"))
                && r.session_reject_reason == Some(SessionRejectReasonBase::ValueIsIncorrect.into())
                && r.text.as_deref() == expected_reject_text
    );
    let expected_logout_text =
        expected_reject_text.unwrap_or(fix_str!("Logon rejected by application"));
    assert_eq!(out[1].msg_seq_num(), expected_first_seq + 1);
    assert_matches!(
        as_admin(&out[1]),
        AdminBase::Logout(l)
            if l.session_status.is_none() && l.text.as_deref() == Some(expected_logout_text)
    );
}

#[rstest]
#[case::reject(0)]
#[case::logout_disconnect(1)]
#[case::logout_no_disconnect(2)]
#[case::disconnect(3)]
fn opening_logon_refusal_closes_immediately_and_holds_staged_app(
    #[values(false, true)] initiator: bool,
    #[values(false, true)] reset_start: bool,
    #[case] mode: u8,
) {
    if !initiator && reset_start {
        return;
    }
    let mut driver = EngineDriver::new(SessionSettings::default());
    if initiator {
        let start = if reset_start {
            SessionStart::Reset
        } else {
            SessionStart::Resume
        };
        let out = driver.open_initiator(start);
        assert_eq!(out.len(), 1);
    }
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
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

    let out = driver.step_input(test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        reset_start.then_some(true),
        None,
    ));

    let end = driver
        .session_end()
        .expect("opening refusal must end session");
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert!(!end.reset_unconfirmed);
    assert!(driver.next_deadline().is_none());
    assert_eq!(driver.handler().app_out_count(), 0);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);

    let first_seq = if initiator { 2 } else { 1 };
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
            assert_matches!(
                as_admin(&out[1]),
                AdminBase::Logout(l) if l.text.as_deref() == Some(expected_logout)
            );
        }
        1 | 2 => {
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].msg_seq_num(), first_seq);
            assert_matches!(
                as_admin(&out[0]),
                AdminBase::Logout(l)
                    if l.session_status == Some(SessionStatusBase::SessionLogoutComplete.into())
                        && l.text.as_deref() == Some(fix_str!("Session refused"))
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
    #[values(1, 9)] next_target: u32,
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
    driver.stage_app(test_helpers::new_order_single_with_empty_header());
    driver.handler_mut().push_admin_action(InputAction::Reject {
        reason: SessionRejectReasonBase::ValueIsIncorrect.into(),
        text: text.map(Cow::Borrowed),
        tag: Some(141),
    });

    let out = driver.step_input(test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        Some(true),
        None,
    ));

    let end = driver
        .session_end()
        .expect("rejected peer reset must close");
    assert_eq!(
        end.context,
        EndContext::Closing(SessionEndReason::ApplicationForcedDisconnect)
    );
    assert!(!end.reset_unconfirmed);
    assert_eq!(driver.handler().app_out_count(), 0);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].msg_seq_num(), 5);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Reject(r) if r.ref_seq_num == 1 && r.ref_tag_id == Some(141)
    );
    assert_eq!(out[1].msg_seq_num(), 6);
    assert_matches!(
        as_admin(&out[1]),
        AdminBase::Logout(l) if l.text.as_deref() == Some(expected_logout)
    );
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 7);
    assert_eq!(
        driver.storage().next_target_msg_seq_num().get(),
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
        let out = driver.open_initiator(SessionStart::Resume);
        assert_eq!(out.len(), 1);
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
        let mut logon = test_helpers::logon(1, fix_str!("TARGET"), fix_str!("SENDER"));
        logon.set_poss_dup_flag(Some(true));
        driver.step_input(logon)
    };

    if !body_error {
        assert_matches!(
            driver.handler().input_errors(),
            [RecordedInputError::Validation {
                seq_num: 1,
                error: ValidationError::MissingOrigSendingTime,
                ..
            }]
        );
    } else {
        assert!(driver.handler().input_errors().is_empty());
    }
    assert!(driver.handler().admin_in().is_empty());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 2);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert_eq!(out.len(), 2);
    let expected_text = fix_str!("Required tag missing: OrigSendingTime(122)");
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Reject(r)
            if r.ref_seq_num == 1
                && r.ref_tag_id == Some(122)
                && r.session_reject_reason == Some(SessionRejectReasonBase::RequiredTagMissing.into())
                && r.text.as_deref() == Some(expected_text)
    );
    assert_matches!(
        as_admin(&out[1]),
        AdminBase::Logout(l) if l.text.as_deref() == Some(expected_text)
    );
}

/// An initiator that has sent its Logon and receives a Logon-ack with a
/// too-high MsgSeqNum accepts the Logon, then issues a ResendRequest to
/// recover the gap - and (unlike the acceptor) sends no Logon response.
#[test]
fn on_logon_initiator_too_high_response_triggers_resend() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);

    // Logon response with seq 5 while we expect 1 -> too high.
    let out = driver.step_input(test_helpers::logon(
        5,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert!(driver.session_end().is_none());
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 1);

    // Initiator emits a ResendRequest and NO Logon response.
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::ResendRequest);
    let AdminBase::ResendRequest(ref rr) = as_admin(&out[0]) else {
        panic!("expected ResendRequest");
    };
    assert_eq!(rr.begin_seq_no, 1);
    assert_eq!(rr.end_seq_no, 4);
}

/// An invalid HeartBtInt must not reset storage; its Reject consumes the
/// expected number (FIX Session Layer Test Cases Scenario 14(e)).
#[tokio::test]
async fn on_logon_invalid_heart_bt_int_preserves_history_and_consumes_sequence() {
    let (mut storage, history) = seed_history_heartbeat();
    storage.set_next_sender_msg_seq_num(nz_seq(5000)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(5000)).unwrap();

    let mut driver = EngineDriver::with_storage(SessionSettings::default(), storage);
    let msg = test_helpers::logon_with_options(
        5000,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        -1,
        None,
        None,
    );
    let out = driver.step_input(msg);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_eq!(out[0].msg_seq_num(), 5000);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(out[1].msg_seq_num(), 5001);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 5002);
    assert_eq!(driver.storage().next_target_msg_seq_num().get(), 5001);
    assert_eq!(
        driver
            .storage_mut()
            .fetch(nz_seq(1), nz_seq(1))
            .await
            .unwrap(),
        history.as_slice()
    );
}

#[test]
fn on_logon_with_tag_789() {
    // Populate 4 sent application messages (seq 1..=4, next_sender = 5).
    let mut seed = EngineDriver::logged_on(SessionSettings::default());
    for _ in 1..=4 {
        let out = seed.step_send(test_helpers::new_order_single_with_empty_header());
        assert_eq!(out.len(), 1);
    }
    let storage = seed.into_storage();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 5);

    let mut driver = EngineDriver::with_storage(
        SessionSettings {
            enable_next_expected_msg_seq_num: true,
            ..Default::default()
        },
        storage,
    );

    let msg = test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        None,
        Some(1), // NextExpectedMsgSeqNum=1
    );
    let out = driver.step_input(msg);
    assert!(driver.session_end().is_none());

    // Logon ACK (seq 5) followed by implicit resend of 1..=4 and a trailing
    // SequenceReset-GapFill over the acceptor's own Logon ACK at seq 5.
    assert_eq!(out.len(), 6);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_eq!(out[0].msg_seq_num(), 5);
    for (idx, seq) in (1..=4).enumerate() {
        let replayed = &out[idx + 1];
        assert_eq!(replayed.msg_seq_num(), seq);
        assert_eq!(replayed.poss_dup_flag(), Some(true));
    }
    assert_eq!(out[5].msg_seq_num(), 5);
    assert_eq!(out[5].poss_dup_flag(), Some(true));
    assert_matches!(
        as_admin(&out[5]),
        AdminBase::SequenceReset(sr) if sr.gap_fill_flag == Some(true) && sr.new_seq_no == 6
    );
}

#[test]
fn on_logon_response_with_tag_789_covers_initiator_logon_without_overshooting() {
    // Seed 4 sent application messages (seq 1..=4, next_sender = 5).
    let mut seed = EngineDriver::logged_on(SessionSettings::default());
    for _ in 1..=4 {
        let out = seed.step_send(test_helpers::new_order_single_with_empty_header());
        assert_eq!(out.len(), 1);
    }
    let storage = seed.into_storage();
    assert_eq!(storage.next_sender_msg_seq_num().get(), 5);

    let mut driver = EngineDriver::with_storage(
        SessionSettings {
            enable_next_expected_msg_seq_num: true,
            ..Default::default()
        },
        storage,
    );

    // Initiator sends its opening Logon at seq 5, advancing NextNumOut to 6.
    let opening = driver.open_initiator(SessionStart::Resume);
    assert_eq!(opening.len(), 1);
    assert_msg_type(&opening[0], MsgTypeBase::Logon);
    assert_eq!(opening[0].msg_seq_num(), 5);
    assert_eq!(driver.storage().next_sender_msg_seq_num().get(), 6);

    let ack = test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        None,
        Some(1),
    );
    let out = driver.step_input(ack);
    assert!(driver.session_end().is_none());

    // Implicit replay covers 1..=4 plus the initiator's opening Logon at seq 5
    // (GapFill to NewSeqNo=6), without overshooting into seq 6.
    assert_eq!(out.len(), 5);
    for (idx, seq) in (1..=4).enumerate() {
        assert_eq!(out[idx].msg_seq_num(), seq);
        assert_eq!(out[idx].poss_dup_flag(), Some(true));
    }
    assert_eq!(out[4].msg_seq_num(), 5);
    assert_eq!(out[4].poss_dup_flag(), Some(true));
    assert_matches!(
        as_admin(&out[4]),
        AdminBase::SequenceReset(sr) if sr.gap_fill_flag == Some(true) && sr.new_seq_no == 6
    );
}

/// EP124: a Logon whose `NextExpectedMsgSeqNum(789)` is GREATER than our
/// `NextNumOut` claims the peer has seen messages we never sent - fatal.
/// The session sends `Logout(SessionStatus=ReceivedNextExpectedMsgSeqNumTooHigh)`
/// and disconnects.
#[test]
fn on_logon_tag_789_too_high_logs_out_and_disconnects() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });

    // We have only sent up to seq 2 (next_sender=3); the peer claims to expect
    // seq 5 (NextExpectedMsgSeqNum=5 > next_sender=3) - impossible.
    driver
        .storage_mut()
        .set_next_sender_msg_seq_num(nz_seq(3))
        .unwrap();
    let msg = test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        None,
        Some(5),
    );
    let out = driver.step_input(msg);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );

    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    let AdminBase::Logout(lo) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert_eq!(
        lo.session_status,
        Some(SessionStatusBase::ReceivedNextExpectedMsgSeqNumTooHigh.into())
    );
}

/// `NextExpectedMsgSeqNum(789)=0` names no message - sequence numbers start
/// at 1 (Section 4.1) - so the Logon is invalid: Logout + disconnect (Testcases
/// Section 4.4.1 Scenario 1S(d)). Left through, step 6 would queue an implicit
/// resend from 0 and emit a gap-fill stamped `MsgSeqNum(34)=0`.
#[test]
fn on_logon_tag_789_zero_logs_out_and_disconnects() {
    let mut driver = EngineDriver::new(SessionSettings {
        enable_next_expected_msg_seq_num: true,
        ..Default::default()
    });

    let msg = test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        None,
        Some(0),
    );
    let out = driver.step_input(msg);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );

    // Only Logout - no implicit resend may be produced.
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logout);
    // No SessionStatus fits a zero 789 - the too-high code would lie.
    let AdminBase::Logout(lo) = as_admin(&out[0]) else {
        panic!("expected Logout");
    };
    assert_eq!(lo.session_status, None);
}

/// The logon deadline is armed while the handshake is incomplete and disarmed
/// once establishment completes. Sending our opening Logon keeps the budget
/// anchored on session start rather than extending it.
#[test]
fn logon_deadline_covers_every_incomplete_handshake() {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: None,
        ..Default::default()
    });
    let idle_deadline = driver.next_deadline().expect("armed while Idle");

    let _ = driver.open_initiator(SessionStart::Resume);
    assert_eq!(
        driver.next_deadline(),
        Some(idle_deadline),
        "the budget is anchored on the session start, so sending the Logon does not extend it"
    );

    let out = driver.step_input(test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        0,
        None,
        None,
    ));
    assert!(out.is_empty());
    assert!(driver.session_end().is_none());
    assert!(driver.next_deadline().is_none());
}

/// A budget the clock cannot add to its anchor means "no limit", so the
/// deadline is simply not armed. Falling back to the anchor instead would
/// leave a deadline in the past and end the session on the first poll.
#[test]
fn logon_deadline_is_unarmed_when_the_budget_overflows_the_clock() {
    let driver = EngineDriver::new(SessionSettings {
        auto_disconnect_after_no_logon_response: Duration::MAX,
        ..Default::default()
    });
    assert!(driver.next_deadline().is_none());
}

#[test]
fn on_logon_timeout_sets_disconnect_no_messages() {
    let mut driver = EngineDriver::new(SessionSettings::default());
    let _ = driver.open_initiator(SessionStart::Resume);

    let out = driver.step_timeout(TimeoutEvent::Logon);

    assert!(driver.session_end().is_some());
    // No Logout<5>: the handshake never completed, so there is no session to
    // end and no peer that agreed to read anything we number.
    assert!(out.is_empty());
}

#[tokio::test(start_paused = true)]
async fn acceptor_opening_logon_adopts_negotiated_heartbeat_deadlines() {
    let mut driver = EngineDriver::new(SessionSettings {
        heartbeat_interval: NonZeroU16::new(60),
        auto_disconnect_after_no_logon_response: Duration::from_secs(120),
        ..Default::default()
    });
    // Only the 120s handshake deadline is armed while Idle (not the 60s/72s keep-alive).
    assert_eq!(
        driver.next_deadline(),
        Some(driver.now() + Duration::from_secs(120))
    );

    time::advance(Duration::from_secs(2)).await;

    // Peer's opening Logon proposes HeartBtInt=5; establishment adopts 5s
    // (not the configured 60s) and arms output=5s, input=6s from now.
    let out = driver.step_input(test_helpers::logon_with_options(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        5,
        None,
        None,
    ));
    assert_eq!(out.len(), 1);
    assert_matches!(
        as_admin(&out[0]),
        AdminBase::Logon(lg) if lg.heart_bt_int == 5
    );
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
    let out = pre_flush_fail.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert!(out.is_empty());
    let end = pre_flush_fail.session_end().unwrap();
    assert_eq!(end.context, EndContext::Logon);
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
    let out = pre_ready.open_acceptor_pending(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert!(
        pre_ready
            .step_send(test_helpers::new_order_single_with_empty_header())
            .is_empty()
    );
    assert!(
        pre_ready
            .step_control(ControlMsg::ResetRunningSession)
            .is_empty()
    );
    assert_eq!(pre_ready.handler().app_out_count(), 0);
    assert_eq!(pre_ready.handler().admin_out_count(), 1);

    let mut pre_ready_eof = EngineDriver::new(SessionSettings::default());
    let _ = pre_ready_eof.open_acceptor_pending(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    pre_ready_eof.step_transport_error(Termination::PeerClose);
    assert_eq!(
        pre_ready_eof.session_end().map(|end| end.context),
        Some(EndContext::Logon)
    );

    // After mark_opening_complete(), the session enters Established: app sends,
    // running-session resets, and EndContext::Established all take effect.
    assert!(pre_ready.complete_opening().is_empty());
    let out = pre_ready.step_send(test_helpers::new_order_single_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 2);

    let out = pre_ready.step_control(ControlMsg::ResetRunningSession);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert_eq!(out[0].msg_seq_num(), 3);

    pre_ready.step_transport_error(Termination::PeerClose);
    assert_eq!(
        pre_ready.session_end().map(|end| end.context),
        Some(EndContext::Established)
    );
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

    // First connection rejects Logon(34=1), storing Reject(34=1) + Logout(34=2)
    // and closing at next_target=2, next_sender=3.
    let out = first_conn.step_input(test_helpers::logon(
        1,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
    ));
    assert_eq!(out.len(), 2);
    assert_msg_type(&out[0], MsgTypeBase::Reject);
    assert_eq!(out[0].msg_seq_num(), 1);
    assert_msg_type(&out[1], MsgTypeBase::Logout);
    assert_eq!(out[1].msg_seq_num(), 2);
    assert_eq!(
        first_conn.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ApplicationForcedDisconnect
        ))
    );

    // Reconnect reuses persisted storage and requests implicit replay from 34=1
    // via NextExpectedMsgSeqNum=1. Our opening Logon ACK (34=3) must precede
    // the PossDup Reject(34=1) and gap-filled Logout+Logon(34=2..=3 -> 36=4),
    // and complete LogonAccepted -> Established afterward.
    let mut driver = EngineDriver::with_storage(settings, first_conn.into_storage());
    let out = driver.step_input(test_helpers::logon_with_options(
        2,
        fix_str!("TARGET"),
        fix_str!("SENDER"),
        30,
        None,
        Some(1),
    ));
    assert_eq!(out.len(), 3);
    assert_msg_type(&out[0], MsgTypeBase::Logon);
    assert_eq!(out[0].msg_seq_num(), 3);
    assert_msg_type(&out[1], MsgTypeBase::Reject);
    assert_eq!(out[1].msg_seq_num(), 1);
    assert_eq!(out[1].poss_dup_flag(), Some(true));
    assert_matches!(
        as_admin(&out[2]),
        AdminBase::SequenceReset(sr)
            if sr.gap_fill_flag == Some(true)
                && out[2].msg_seq_num() == 2
                && sr.new_seq_no == 4
    );

    let out = driver.step_send(test_helpers::new_order_single_with_empty_header());
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].msg_seq_num(), 4);

    let out = driver.step_control(ControlMsg::ResetRunningSession);
    assert_eq!(out.len(), 1);
    assert_msg_type(&out[0], MsgTypeBase::TestRequest);
    assert_eq!(out[0].msg_seq_num(), 5);

    driver.step_transport_error(Termination::PeerClose);
    assert_eq!(
        driver.session_end().map(|end| end.context),
        Some(EndContext::Established)
    );
}
