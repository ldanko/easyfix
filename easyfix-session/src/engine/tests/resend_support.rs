use easyfix_core::{
    base_messages::{AdminBase, MsgTypeBase},
    basic_types::SeqNum,
};
use easyfix_test_messages::Message;

use super::support::assert_msg_type;
use crate::test_helpers::as_admin;

/// Assert that `msg` is a `ResendRequest<2>` for `begin..=end`.
#[track_caller]
pub(super) fn assert_resend_request(msg: &Message, begin: SeqNum, end: SeqNum) {
    assert_msg_type(msg, MsgTypeBase::ResendRequest);
    let AdminBase::ResendRequest(ref rr) = as_admin(msg) else {
        panic!("expected ResendRequest");
    };
    assert_eq!(rr.begin_seq_no, begin);
    assert_eq!(rr.end_seq_no, end);
}

/// Assert that `out` contains a single `ResendRequest<2>` for `begin..=end`.
#[track_caller]
pub(super) fn assert_single_resend_request(out: &[Message], begin: SeqNum, end: SeqNum) {
    assert_eq!(out.len(), 1, "expected a single ResendRequest, got {out:?}");
    assert_resend_request(&out[0], begin, end);
}
