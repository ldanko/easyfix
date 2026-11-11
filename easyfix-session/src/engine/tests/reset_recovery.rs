use std::assert_matches;

use chrono::{Duration as ChronoDuration, Utc};
use easyfix_core::{
    base_messages::{AdminBase, SessionRejectReasonBase},
    basic_types::{FixStr, TimePrecision, UtcTimestamp},
    deserializer::DeserializeErrorKind,
    fix_str,
};
use rstest::rstest;

use super::reset_support::{
    broken_reset_response, commit_reset_admin, reset_ack, running_reset_probe,
};
use crate::{
    application::{EndContext, SessionEndReason, ValidationError},
    engine::{InputResult, ResetPhase},
    messages_storage::MessagesStorage,
    test_helpers,
    test_helpers::{EngineBuilder, accept_input, as_admin, nz_seq},
};

#[rstest]
#[tokio::test]
async fn running_reset_probe_aborts_on_sequence_gap(#[values(false, true)] broken_decode: bool) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);
    let history = storage
        .fetch(nz_seq(40), nz_seq(40))
        .await
        .unwrap()
        .to_vec();
    if broken_decode {
        let mut error = broken_reset_response(None, 55, true);
        if let DeserializeErrorKind::Reject {
            msg_type, reason, ..
        } = &mut error.kind
        {
            *msg_type = Some(fix_str!("D").to_owned());
            *reason = SessionRejectReasonBase::RequiredTagMissing.into();
        }
        assert_matches!(
            engine.on_deserialize_error(error, &mut storage).unwrap(),
            InputResult::Handled
        );
    } else {
        assert_matches!(
            engine
                .on_input(test_helpers::heartbeat(55, None), &mut storage)
                .unwrap(),
            InputResult::Handled
        );
    }
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ResetPreparationAborted
        ))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    assert!(engine.state.queue.is_empty());
    assert!(engine.state.resend_range.is_none());
    assert!(engine.state.reset_probe_id.is_none());
    assert_eq!(storage.next_target_msg_seq_num().get(), 40);
    assert_eq!(
        storage.fetch(nz_seq(40), nz_seq(40)).await.unwrap(),
        history.as_slice()
    );
    let logout = commit_reset_admin(&mut engine, &mut storage);
    assert_eq!(logout.header.msg_seq_num, 41);
    assert_matches!(as_admin(&logout), AdminBase::Logout(l)
        if l.text.as_deref() == Some(fix_str!("Sequence number reset preparation aborted by sequence gap")));
    assert!(!engine.has_admin_output());
}

#[rstest]
#[case::resend_request(0, fix_str!("Sequence number reset preparation aborted by ResendRequest"))]
#[case::sequence_reset_gap_fill(1, fix_str!("Sequence number reset preparation aborted by SequenceReset"))]
#[case::sequence_reset_reset(2, fix_str!("Sequence number reset preparation aborted by SequenceReset"))]
#[case::too_high_reject(3, fix_str!("Sequence number reset preparation aborted by sequence gap"))]
#[tokio::test]
async fn running_reset_probe_aborts_on_recovery_messages(
    #[case] kind: u8,
    #[case] expected_text: &'static FixStr,
) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);
    let msg = match kind {
        0 => test_helpers::resend_request(40, 1, 1),
        1 => test_helpers::sequence_reset(40, 45, true),
        2 => test_helpers::sequence_reset(40, 45, false),
        _ => test_helpers::reject(45, 1),
    };
    assert_matches!(
        engine.on_input(msg, &mut storage).unwrap(),
        InputResult::Handled
    );
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ResetPreparationAborted
        ))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    assert!(!engine.has_pending_resends());
    assert!(engine.state.queue.is_empty());
    assert_eq!(storage.next_target_msg_seq_num().get(), 40);
    let logout = commit_reset_admin(&mut engine, &mut storage);
    assert_eq!(logout.header.msg_seq_num, 41);
    assert_matches!(as_admin(&logout), AdminBase::Logout(l) if l.text.as_deref() == Some(expected_text));
    assert!(!engine.has_admin_output());
}

#[rstest]
#[case::active_resend(0)]
#[case::pending_resend(1)]
#[case::inbound_recovery_queued(2)]
#[case::keep_alive_probe(3)]
#[case::inbound_recovery_empty_queue(4)]
#[tokio::test]
async fn running_reset_request_aborts_when_session_is_not_clean(#[case] kind: u8) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(9)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(10)).unwrap();
    let mut prior = test_helpers::heartbeat_with_empty_header();
    engine.fill_header(&mut prior, &mut storage).unwrap();
    engine.commit_send(prior, &mut storage).unwrap();
    let _ = engine.take_pending();
    let history = storage
        .fetch(nz_seq(9), nz_seq(9))
        .await
        .unwrap()
        .to_vec();
    let mut active_resend_none = true;
    match kind {
        0 => {
            active_resend_none = false;
        }
        1 => {
            accept_input(
                &mut engine,
                test_helpers::resend_request(10, 1, 1),
                &mut storage,
            );
            assert!(engine.has_pending_resends());
        }
        2 => {
            accept_input(&mut engine, test_helpers::heartbeat(12, None), &mut storage);
            let _ = commit_reset_admin(&mut engine, &mut storage);
            assert!(!engine.state.queue.is_empty());
        }
        3 => {
            engine.on_input_timeout();
            let _ = commit_reset_admin(&mut engine, &mut storage);
            assert!(!engine.state.grace_period_test_req_ids.is_empty());
        }
        _ => {
            assert_matches!(
                engine
                    .on_deserialize_error(
                        broken_reset_response(Some(fix_str!("D")), 12, true),
                        &mut storage,
                    )
                    .unwrap(),
                InputResult::Handled
            );
            let _ = commit_reset_admin(&mut engine, &mut storage);
            assert!(engine.state.queue.is_empty());
            assert!(!engine.inbound_recovery_finished(&storage));
        }
    }
    let sender_before = storage.next_sender_msg_seq_num().get();
    let target_before = storage.next_target_msg_seq_num().get();
    engine.request_running_session_reset(active_resend_none, &storage);
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ResetPreparationAborted
        ))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    assert!(engine.reset_phase().is_none());
    assert_eq!(storage.next_sender_msg_seq_num().get(), sender_before);
    assert_eq!(storage.next_target_msg_seq_num().get(), target_before);
    assert_eq!(
        storage.fetch(nz_seq(9), nz_seq(9)).await.unwrap(),
        history.as_slice()
    );
    let logout = commit_reset_admin(&mut engine, &mut storage);
    assert_eq!(logout.header.msg_seq_num, sender_before);
    assert_matches!(as_admin(&logout), AdminBase::Logout(l)
        if l.text.as_deref() == Some(fix_str!("Cannot reset sequence numbers during active recovery or keep-alive probe")));
    assert!(!engine.has_admin_output());
}

#[rstest]
#[case::broken_sequence_reset_in_seq(Some(fix_str!("4")), 40, true)]
#[case::broken_sequence_reset_too_high(Some(fix_str!("4")), 55, true)]
#[case::broken_resend_request_in_seq(Some(fix_str!("2")), 40, true)]
#[case::headerless_too_high_reject(Some(fix_str!("D")), 55, false)]
#[case::headerless_resend_request(Some(fix_str!("2")), 40, false)]
#[case::headerless_sequence_reset(Some(fix_str!("4")), 40, false)]
fn running_reset_probe_aborts_on_broken_decode_recovery_or_gap(
    #[case] msg_type: Option<&'static FixStr>,
    #[case] seq: u32,
    #[case] with_header: bool,
) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);
    let error = broken_reset_response(msg_type, seq, with_header);
    assert_matches!(
        engine.on_deserialize_error(error, &mut storage).unwrap(),
        InputResult::Handled
    );
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ResetPreparationAborted
        ))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    assert_eq!(storage.next_target_msg_seq_num().get(), 40);
    let logout = commit_reset_admin(&mut engine, &mut storage);
    assert_matches!(as_admin(&logout), AdminBase::Logout(_));
    assert!(!engine.has_admin_output());
}

#[test]
fn running_reset_probe_aborts_on_too_high_poss_dup_resend_request_missing_orig_time() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);
    let mut rr = test_helpers::resend_request(45, 1, 1);
    rr.header.poss_dup_flag = Some(true);
    rr.header.orig_sending_time = None;
    assert_matches!(
        engine.on_input(rr, &mut storage).unwrap(),
        InputResult::Handled
    );
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ResetPreparationAborted
        ))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    let logout = commit_reset_admin(&mut engine, &mut storage);
    assert_matches!(as_admin(&logout), AdminBase::Logout(l)
        if l.text.as_deref() == Some(fix_str!("Sequence number reset preparation aborted by sequence gap")));
    assert!(!engine.has_admin_output());
}

#[test]
fn running_reset_probe_aborts_on_too_high_replayed_reset_logon_and_rejects_plain_logon() {
    // Too-high replayed Logon(141=Y, PossDupFlag=Y) aborts ResetProbe.
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);
    let mut replay = reset_ack(45, Some(true), None);
    replay.header.poss_dup_flag = Some(true);
    replay.header.orig_sending_time = Some(replay.header.sending_time);
    assert_matches!(
        engine.on_input(replay, &mut storage).unwrap(),
        InputResult::Handled
    );
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::ResetPreparationAborted
        ))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    assert!(engine.state.reset_probe_id.is_none());
    assert_eq!(storage.next_target_msg_seq_num().get(), 40);
    let logout = commit_reset_admin(&mut engine, &mut storage);
    assert_eq!(logout.header.msg_seq_num, 41);
    assert_matches!(as_admin(&logout), AdminBase::Logout(l)
        if l.text.as_deref() == Some(fix_str!("Sequence number reset preparation aborted by sequence gap")));
    assert!(!engine.has_admin_output());

    // Spurious Logon without ResetSeqNumFlag=Y fails check_logon_state.
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);
    let InputResult::ValidationError { msg, failure } = engine
        .on_input(reset_ack(40, None, None), &mut storage)
        .unwrap()
    else {
        panic!("expected UnexpectedMessage failure");
    };
    assert_eq!(failure.error, ValidationError::UnexpectedMessage);
    engine
        .process_validation_failure(msg, failure, &mut storage)
        .unwrap();
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    assert!(!engine.has_admin_output());
}

#[rstest]
fn running_reset_probe_ignores_poss_dup_recovery_duplicates(#[values(false, true)] gap_fill: bool) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);
    let mut dup = if gap_fill {
        test_helpers::sequence_reset(10, 12, true)
    } else {
        test_helpers::resend_request(10, 1, 1)
    };
    dup.header.poss_dup_flag = Some(true);
    dup.header.orig_sending_time = Some(dup.header.sending_time);
    assert_matches!(
        engine.on_input(dup, &mut storage).unwrap(),
        InputResult::Handled
    );
    assert_eq!(engine.reset_phase(), Some(ResetPhase::Probe));
    assert!(!engine.should_disconnect());
    assert!(!engine.has_admin_output());
}

#[test]
fn unsolicited_heartbeat_does_not_match_cleared_reset_probe_id() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);

    // Abort clears reset_probe_id while logon_state stays ResetProbe.
    engine.abort_reset_preparation(fix_str!("aborted"));
    let _ = commit_reset_admin(&mut engine, &mut storage);
    assert!(engine.state.reset_probe_id.is_none());

    // An unsolicited Heartbeat (test_req_id = None) must not match None == None.
    assert_matches!(
        accept_input(&mut engine, test_helpers::heartbeat(40, None), &mut storage),
        InputResult::Handled
    );
    assert!(!engine.state.local_reset_unconfirmed);
    assert_eq!(engine.reset_phase(), Some(ResetPhase::Probe));
    assert_eq!(storage.next_sender_msg_seq_num().get(), 42);
    assert_eq!(storage.next_target_msg_seq_num().get(), 41);
    assert!(!engine.has_admin_output());
}

#[rstest]
fn broken_too_high_logon_in_reset_probe_reports_invalid_logon_state(
    #[values(false, true)] with_header: bool,
) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);

    let error = broken_reset_response(Some(fix_str!("A")), 55, with_header);
    assert_matches!(
        engine.on_deserialize_error(error, &mut storage).unwrap(),
        InputResult::Handled
    );
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(SessionEndReason::InvalidLogonState))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    assert!(!engine.has_admin_output());
}

#[test]
fn broken_too_high_sequence_reset_in_reset_probe_checks_sending_time_first() {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);

    let mut error = broken_reset_response(Some(fix_str!("4")), 55, true);
    let header = error.header.as_mut().expect("recovered header");
    header.sending_time =
        UtcTimestamp::with_precision(Utc::now() - ChronoDuration::seconds(300), TimePrecision::Millis);

    assert_matches!(
        engine.on_deserialize_error(error, &mut storage).unwrap(),
        InputResult::Handled
    );
    assert_eq!(
        engine.session_end().map(|end| end.context),
        Some(EndContext::Closing(
            SessionEndReason::SendingTimeAccuracyProblem
        ))
    );
    assert!(!engine.session_end().unwrap().reset_unconfirmed);
    let reject = commit_reset_admin(&mut engine, &mut storage);
    assert_matches!(as_admin(&reject), AdminBase::Reject(r)
        if r.session_reject_reason == Some(SessionRejectReasonBase::SendingTimeAccuracyProblem.into()));
    let logout = commit_reset_admin(&mut engine, &mut storage);
    assert_matches!(as_admin(&logout), AdminBase::Logout(_));
    assert!(!engine.has_admin_output());
}

#[rstest]
fn in_sequence_broken_non_recovery_message_rejects_and_stays_in_reset_probe(
    #[values(false, true)] with_header: bool,
) {
    let (mut engine, mut storage) = EngineBuilder::new().logged_on().build();
    storage.set_next_sender_msg_seq_num(nz_seq(40)).unwrap();
    storage.set_next_target_msg_seq_num(nz_seq(40)).unwrap();
    let _ = running_reset_probe(&mut engine, &mut storage);

    let error = broken_reset_response(Some(fix_str!("D")), 40, with_header);
    assert_matches!(
        engine.on_deserialize_error(error, &mut storage).unwrap(),
        InputResult::Error(_)
    );
    assert_eq!(engine.reset_phase(), Some(ResetPhase::Probe));
    assert!(!engine.should_disconnect());
    assert_eq!(storage.next_target_msg_seq_num().get(), 41);
    let reject = commit_reset_admin(&mut engine, &mut storage);
    assert_matches!(as_admin(&reject), AdminBase::Reject(r) if r.ref_seq_num == 40);
    assert!(!engine.has_admin_output());
}
