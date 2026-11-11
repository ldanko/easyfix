use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    error::Error as StdError,
    fmt,
    rc::Rc,
    time::{Duration, Instant},
};

use tokio::sync::Notify;

use crate::io::time::TimerBackend;

// ---------------------------------------------------------------------------
// Unified outbound queue types
// ---------------------------------------------------------------------------

/// Entry in the unified outbound FIFO queue.
pub(crate) enum OutboundEntry<M> {
    /// Engine-generated administrative message.
    Admin(Box<M>),
    /// Application-staged message (including user-sent administrative messages).
    App { enqueued_at: Instant, msg: Box<M> },
}

/// Dequeue policy governing [`OutboundQueue::pop_next`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutboundPolicy {
    /// Do not dequeue any entries (active/pending resend, or aborting session).
    Hold,
    /// Dequeue only engine-generated administrative entries while preserving
    /// staged application entries in FIFO order.
    AdminOnly,
    /// Dequeue strictly from the front in FIFO order.
    All,
}

/// Shared FIFO queue between [`Sender`] handles and [`OutboundQueue`].
///
/// Both engine-generated administrative messages and user-staged messages
/// share one `VecDeque` so causal FIFO order is preserved without sequence
/// tickets. Sequencing, `SendingTime` stamping, serialization, and persistence
/// happen later, in the session task, at transmit time.
struct Shared<M> {
    timer_backend: TimerBackend,
    queue: RefCell<VecDeque<OutboundEntry<M>>>,
    app_len: Cell<usize>,
    admin_len: Cell<usize>,
    app_pushes: Cell<u64>,
    seen_app_pushes: Cell<u64>,
    closed: Cell<bool>,
    notify: Notify,
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Error returned by [`Sender::send`] when the session has ended.
///
/// Carries the unsent message so the producer can re-route, buffer, or log
/// it - closing the disconnect race losslessly.
pub enum SendError<M> {
    /// The session task has closed the channel; the unsent message is
    /// handed back.
    Closed(Box<M>),
}

// `M` carries no `Debug`/`Display` bound, so these are implemented by hand
// (a `#[derive]` would impose `M: Debug`). Callers rely on `Debug` via
// `.expect()` / `?err` logging.
impl<M> fmt::Debug for SendError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Closed(_) => f.debug_tuple("Closed").finish_non_exhaustive(),
        }
    }
}

impl<M> fmt::Display for SendError<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "channel closed")
    }
}

impl<M> StdError for SendError<M> {}

// ---------------------------------------------------------------------------
// Sender
// ---------------------------------------------------------------------------

/// Outbound message sender for a FIX session.
///
/// [`send`](Sender::send) is **synchronous and never blocks or awaits**: it
/// pushes the message into the session's outbound queue and wakes the session
/// task. The message is sequenced, stamped with `SendingTime`, serialized,
/// and sent later, in the session task, at transmit time. History is stored
/// when enabled by the session settings. Cloning shares the same queue.
///
/// `Sender<M>` is `Rc`-backed and therefore `!Send`: the producer that calls
/// `send` must live on the **same** single-threaded `LocalSet` as the
/// session task.
///
/// # Header contract
///
/// Leave session-managed header fields defaulted so the engine can allocate
/// `MsgSeqNum` and stamp `SendingTime` at the real transmit moment. Presetting
/// a non-default `SendingTime` on the enqueued message opts out of
/// transmit-time stamping and re-introduces stale time for that message.
/// A producer-supplied `MsgSeqNum` leaves the session's outgoing counter
/// unchanged. The producer must keep its numbering consistent; with history
/// enabled, reusing a committed number ends the connection with a storage error.
pub struct Sender<M> {
    shared: Rc<Shared<M>>,
}

impl<M> Clone for Sender<M> {
    fn clone(&self) -> Self {
        Sender {
            shared: Rc::clone(&self.shared),
        }
    }
}

impl<M> Sender<M> {
    /// Enqueue a message for transmission. Synchronous; never blocks, never
    /// awaits.
    ///
    /// # Errors
    ///
    /// Returns [`SendError::Closed`] - carrying the unsent message - if the
    /// session task has already closed the channel (TCP loss, peer Logout,
    /// slow-consumer eviction, shutdown, or a `send` issued from within
    /// `on_session_end`).
    pub fn send(&self, msg: Box<M>) -> Result<(), SendError<M>> {
        if self.shared.closed.get() {
            return Err(SendError::Closed(msg));
        }
        self.shared
            .queue
            .borrow_mut()
            .push_back(OutboundEntry::App {
                enqueued_at: self.shared.timer_backend.now(),
                msg,
            });
        self.shared.app_len.set(self.shared.app_len.get() + 1);
        self.shared
            .app_pushes
            .set(self.shared.app_pushes.get().wrapping_add(1));
        self.shared.notify.notify_one();
        Ok(())
    }

    /// Number of application-staged messages accepted but not yet transmitted.
    ///
    /// The application sums this across its sessions to drive source-side
    /// load shedding under global overload (the per-session caps cannot do
    /// that).
    pub fn backlog_len(&self) -> usize {
        self.shared.app_len.get()
    }
}

// ---------------------------------------------------------------------------
// OutboundQueue
// ---------------------------------------------------------------------------

/// Consumer half of the unified outbound queue, owned by `SessionEngine`.
///
/// Every method drops its `RefCell` borrow before returning so callbacks
/// (`on_input_error`, `on_app_msg_out`, `on_admin_msg_out`, `on_output_error`)
/// may call [`Sender::send`] re-entrantly without panicking.
pub(crate) struct OutboundQueue<M> {
    shared: Rc<Shared<M>>,
}

impl<M> OutboundQueue<M> {
    pub(crate) fn new(timer_backend: TimerBackend) -> Self {
        let shared = Rc::new(Shared {
            timer_backend,
            queue: RefCell::new(VecDeque::new()),
            app_len: Cell::new(0),
            admin_len: Cell::new(0),
            app_pushes: Cell::new(0),
            seen_app_pushes: Cell::new(0),
            closed: Cell::new(false),
            notify: Notify::new(),
        });
        Self { shared }
    }

    /// Create a [`Sender`] handle sharing this queue.
    pub(crate) fn sender(&self) -> Sender<M> {
        Sender {
            shared: Rc::clone(&self.shared),
        }
    }

    /// Push an engine-generated administrative message to the back of the queue.
    pub(crate) fn push_admin(&mut self, msg: Box<M>) {
        self.shared
            .queue
            .borrow_mut()
            .push_back(OutboundEntry::Admin(msg));
        self.shared.admin_len.set(self.shared.admin_len.get() + 1);
    }

    /// Push an engine-generated administrative message to the front of the queue
    /// (used for `Logon(141=Y)` acknowledgement after a mid-session peer reset).
    pub(crate) fn push_admin_front(&mut self, msg: Box<M>) {
        self.shared
            .queue
            .borrow_mut()
            .push_front(OutboundEntry::Admin(msg));
        self.shared.admin_len.set(self.shared.admin_len.get() + 1);
    }

    /// Pop the next entry permitted by `policy` and `app_budget`.
    pub(crate) fn pop_next(
        &mut self,
        policy: OutboundPolicy,
        app_budget: usize,
    ) -> Option<OutboundEntry<M>> {
        match policy {
            OutboundPolicy::Hold => None,
            OutboundPolicy::All => {
                let mut queue = self.shared.queue.borrow_mut();
                match queue.front()? {
                    OutboundEntry::Admin(_) => {
                        self.shared.admin_len.set(self.shared.admin_len.get() - 1);
                        queue.pop_front()
                    }
                    OutboundEntry::App { .. } if app_budget > 0 => {
                        self.shared.app_len.set(self.shared.app_len.get() - 1);
                        queue.pop_front()
                    }
                    OutboundEntry::App { .. } => None,
                }
            }
            OutboundPolicy::AdminOnly => {
                if self.shared.admin_len.get() == 0 {
                    return None;
                }
                let mut queue = self.shared.queue.borrow_mut();
                let idx = queue
                    .iter()
                    .position(|entry| matches!(entry, OutboundEntry::Admin(_)))?;
                self.shared.admin_len.set(self.shared.admin_len.get() - 1);
                // `remove` (never `swap_remove`) preserves FIFO order of `App` entries.
                queue.remove(idx)
            }
        }
    }

    /// Pop the next application-staged message during post-loop archiving,
    /// discarding any engine administrative entries encountered before it.
    pub(crate) fn pop_next_app(&mut self) -> Option<Box<M>> {
        if self.shared.app_len.get() == 0 {
            return None;
        }
        let mut queue = self.shared.queue.borrow_mut();
        while let Some(entry) = queue.pop_front() {
            match entry {
                OutboundEntry::Admin(_) => {
                    self.shared.admin_len.set(self.shared.admin_len.get() - 1);
                }
                OutboundEntry::App { msg, .. } => {
                    self.shared.app_len.set(self.shared.app_len.get() - 1);
                    return Some(msg);
                }
            }
        }
        None
    }

    /// Keep only engine administrative entries satisfying `keep`, leaving all
    /// application entries untouched and preserving relative FIFO order.
    pub(crate) fn retain_admin(&mut self, mut keep: impl FnMut(&M) -> bool) {
        if self.shared.admin_len.get() == 0 {
            return;
        }
        let mut removed = 0usize;
        self.shared.queue.borrow_mut().retain(|entry| match entry {
            OutboundEntry::Admin(msg) => {
                let retain = keep(msg);
                if !retain {
                    removed += 1;
                }
                retain
            }
            OutboundEntry::App { .. } => true,
        });
        self.shared
            .admin_len
            .set(self.shared.admin_len.get() - removed);
    }

    /// Drop all queued engine administrative entries, leaving staged
    /// application entries intact.
    pub(crate) fn clear_admin(&mut self) {
        self.retain_admin(|_| false);
    }

    /// Whether any queued engine administrative entry satisfies `pred`.
    pub(crate) fn any_admin(&self, mut pred: impl FnMut(&M) -> bool) -> bool {
        if self.shared.admin_len.get() == 0 {
            return false;
        }
        self.shared.queue.borrow().iter().any(|entry| match entry {
            OutboundEntry::Admin(msg) => pred(msg),
            OutboundEntry::App { .. } => false,
        })
    }

    /// Whether any engine administrative entry is queued.
    pub(crate) fn has_admin(&self) -> bool {
        self.shared.admin_len.get() > 0
    }

    /// Number of staged application entries currently queued.
    pub(crate) fn app_len(&self) -> usize {
        self.shared.app_len.get()
    }

    /// Whether both administrative and application portions of the queue are empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.shared.app_len.get() == 0 && self.shared.admin_len.get() == 0
    }

    /// Whether the front entry is an engine administrative message.
    pub(crate) fn front_is_admin(&self) -> bool {
        matches!(
            self.shared.queue.borrow().front(),
            Some(OutboundEntry::Admin(_))
        )
    }

    /// Age of the oldest staged application message - the lag cap's metric.
    pub(crate) fn head_app_age(&self) -> Option<Duration> {
        if self.shared.app_len.get() == 0 {
            return None;
        }
        self.shared
            .queue
            .borrow()
            .iter()
            .find_map(|entry| match entry {
                OutboundEntry::App { enqueued_at, .. } => Some(
                    self.shared
                        .timer_backend
                        .now()
                        .saturating_duration_since(*enqueued_at),
                ),
                OutboundEntry::Admin(_) => None,
            })
    }

    /// Record that the slow-consumer check observed all application pushes up
    /// to now.
    pub(crate) fn mark_app_pushes_seen(&self) {
        self.shared
            .seen_app_pushes
            .set(self.shared.app_pushes.get());
    }

    /// Whether at least one application push arrived since the last
    /// [`mark_app_pushes_seen`](Self::mark_app_pushes_seen).
    pub(crate) fn has_unseen_app_pushes(&self) -> bool {
        self.shared.app_pushes.get() != self.shared.seen_app_pushes.get()
    }

    /// Wait until at least one entry is present in the queue without popping it.
    //
    // Registers `notified()` before checking the condition so a producer push
    // cannot slip between the check and parking.
    pub(crate) async fn wait_until_non_empty(&self) {
        loop {
            let notified = self.shared.notify.notified();
            if !self.is_empty() {
                return;
            }
            notified.await;
        }
    }

    /// Wait until a new application push occurs after the last cap check,
    /// without removing any entries.
    pub(crate) async fn wait_for_new_app(&self) {
        loop {
            let notified = self.shared.notify.notified();
            if self.has_unseen_app_pushes() {
                return;
            }
            notified.await;
        }
    }

    /// Seal the queue: subsequent [`Sender::send`] calls return
    /// [`SendError::Closed`].
    pub(crate) fn close(&mut self) {
        self.shared.closed.set(true);
    }

    /// Discard all remaining entries from the queue.
    pub(crate) fn clear(&mut self) {
        self.shared.queue.borrow_mut().clear();
        self.shared.app_len.set(0);
        self.shared.admin_len.set(0);
    }
}

// Backstop: if the session task is torn down without an explicit `close()`
// (a panic inside the loop, or an early return before normal teardown),
// dropping `OutboundQueue` seals the channel and frees queued messages.
impl<M> Drop for OutboundQueue<M> {
    fn drop(&mut self) {
        self.shared.closed.set(true);
        self.clear();
    }
}

#[cfg(test)]
mod tests;
