use std::{
    assert_matches,
    pin::pin,
    thread,
    time::{Duration, Instant},
};

use futures_util::poll;
use tokio::time::{self, timeout};

use super::{OutboundEntry, OutboundPolicy, OutboundQueue, SendError};
use crate::io::time::TimerBackend;

fn pop_value(
    queue: &mut OutboundQueue<u32>,
    policy: OutboundPolicy,
    app_budget: usize,
) -> Option<u32> {
    match queue.pop_next(policy, app_budget)? {
        OutboundEntry::Admin(v) | OutboundEntry::App { msg: v, .. } => Some(*v),
    }
}

#[tokio::test(start_paused = true)]
async fn queues_use_their_own_clock_for_staging_and_age() {
    let tokio_q = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let busywait_q = OutboundQueue::<u32>::new(TimerBackend::Busywait);
    let tokio_tx = tokio_q.sender();
    let busywait_tx = busywait_q.sender();
    time::advance(Duration::from_secs(3600)).await;

    let before = Instant::now();
    busywait_tx.clone().send(Box::new(1)).unwrap();
    tokio_tx.send(Box::new(2)).unwrap();

    time::advance(Duration::from_secs(3600)).await;
    assert_eq!(tokio_q.head_app_age(), Some(Duration::from_secs(3600)));
    assert!(busywait_q.head_app_age().unwrap() <= before.elapsed());
}

#[tokio::test]
async fn wait_for_new_app_preserves_messages_without_spinning_or_losing_wakes() {
    let mut queue = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let tx = queue.sender();
    assert_eq!(queue.app_len(), 0);

    tx.send(Box::new(1)).unwrap();
    {
        let mut wait = pin!(queue.wait_for_new_app());
        assert!(poll!(wait.as_mut()).is_ready());
    }
    queue.mark_app_pushes_seen();
    assert_eq!(queue.app_len(), 1);
    {
        let mut wait = pin!(queue.wait_for_new_app());
        assert!(poll!(wait.as_mut()).is_pending());
        assert!(poll!(wait.as_mut()).is_pending());
        tx.send(Box::new(2)).unwrap();
        assert!(poll!(wait.as_mut()).is_ready());
    }
    queue.mark_app_pushes_seen();
    assert_eq!(queue.app_len(), 2);
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 2), Some(1));
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(2));
    {
        let mut wait = pin!(queue.wait_for_new_app());
        assert!(poll!(wait.as_mut()).is_pending());
    }
    // Cancelling an idle wait cannot lose the next producer push.
    tx.send(Box::new(3)).unwrap();
    {
        let mut wait = pin!(queue.wait_for_new_app());
        assert!(poll!(wait.as_mut()).is_ready());
    }
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(3));
}

#[tokio::test]
async fn send_wakes_parked_wait_until_non_empty() {
    let mut queue = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let tx = queue.sender();
    {
        let mut wait = pin!(queue.wait_until_non_empty());
        assert!(poll!(wait.as_mut()).is_pending(), "empty queue parks");

        tx.send(Box::new(5)).expect("send");
        timeout(Duration::from_secs(1), wait)
            .await
            .expect("send must wake parked wait_until_non_empty");
    }
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(5));
}

#[test]
fn unified_fifo_and_policy_dequeues_preserve_order_and_counts() {
    let mut queue = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let tx = queue.sender();
    tx.send(Box::new(1)).unwrap();
    queue.push_admin(Box::new(10));
    tx.send(Box::new(2)).unwrap();
    queue.push_admin(Box::new(20));

    assert_eq!(tx.backlog_len(), 2);
    assert_eq!(queue.app_len(), 2);
    assert!(queue.has_admin());
    assert!(!queue.front_is_admin());

    // Hold yields nothing.
    assert_eq!(pop_value(&mut queue, OutboundPolicy::Hold, 10), None);
    // All with app_budget = 0 stops at front App entry.
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 0), None);
    // AdminOnly pulls Admin entries in FIFO without disturbing App order.
    assert_eq!(
        pop_value(&mut queue, OutboundPolicy::AdminOnly, 0),
        Some(10)
    );
    assert_eq!(queue.app_len(), 2);
    assert!(queue.has_admin());

    // push_admin_front places entry at head ahead of staged App entries.
    queue.push_admin_front(Box::new(99));
    assert!(queue.front_is_admin());
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 0), Some(99));

    // All with budget drains strictly in FIFO: App(1), App(2), Admin(20).
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(1));
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(2));
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 0), Some(20));
    assert!(queue.is_empty());
    assert_eq!(tx.backlog_len(), 0);
}

#[test]
fn retain_admin_and_clear_admin_update_admin_count_without_touching_app() {
    let mut queue = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let tx = queue.sender();
    tx.send(Box::new(1)).unwrap();
    queue.push_admin(Box::new(10));
    tx.send(Box::new(2)).unwrap();
    queue.push_admin(Box::new(20));
    queue.push_admin(Box::new(30));

    queue.retain_admin(|v| *v != 20);
    assert!(queue.has_admin());
    assert_eq!(queue.app_len(), 2);
    assert!(queue.any_admin(|v| *v == 10));
    assert!(!queue.any_admin(|v| *v == 20));
    assert!(queue.any_admin(|v| *v == 30));

    queue.clear_admin();
    assert!(!queue.has_admin());
    assert_eq!(queue.app_len(), 2);
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(1));
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(2));
    assert!(queue.is_empty());
}

#[test]
fn head_app_age_skips_leading_admin_entries() {
    let mut queue = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let tx = queue.sender();
    queue.push_admin(Box::new(10));
    assert_eq!(queue.head_app_age(), None);

    tx.send(Box::new(1)).expect("send");
    thread::sleep(Duration::from_millis(10));
    tx.send(Box::new(2)).expect("send");

    let age = queue.head_app_age().expect("app message staged");
    assert!(age >= Duration::from_millis(10));

    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 0), Some(10));
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(1));
    assert!(queue.head_app_age().is_some());
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(2));
    assert_eq!(queue.head_app_age(), None);
}

#[test]
fn send_after_close_returns_closed_with_message() {
    let mut queue = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let tx = queue.sender();
    queue.close();
    let err = tx.send(Box::new(9)).unwrap_err();
    assert_matches!(err, SendError::Closed(m) if *m == 9);
}

#[test]
fn sender_clones_share_one_queue() {
    let mut queue = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let tx = queue.sender();
    let tx2 = tx.clone();
    tx.send(Box::new(1)).expect("send");
    tx2.send(Box::new(2)).expect("send");
    tx.send(Box::new(3)).expect("send");
    assert_eq!(tx.backlog_len(), 3);
    assert_eq!(tx2.backlog_len(), 3);
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(1));
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(2));
    assert_eq!(pop_value(&mut queue, OutboundPolicy::All, 1), Some(3));
    assert!(queue.is_empty());
}

#[test]
fn queue_drop_flips_closed_and_clears_backlog() {
    let queue = OutboundQueue::<u32>::new(TimerBackend::Tokio);
    let tx = queue.sender();
    let tx2 = tx.clone();
    tx.send(Box::new(10)).expect("send");
    drop(queue);
    assert_eq!(tx.backlog_len(), 0);
    let err = tx.send(Box::new(1)).unwrap_err();
    assert_matches!(err, SendError::Closed(m) if *m == 1);
    let err = tx2.send(Box::new(2)).unwrap_err();
    assert_matches!(err, SendError::Closed(m) if *m == 2);
}
