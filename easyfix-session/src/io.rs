mod input_stream;
pub(crate) mod sender;
pub(crate) mod time;

#[cfg(test)]
mod tests;

use std::{
    borrow::Cow,
    error::Error as StdError,
    future::{self, Future},
    io,
    pin::pin,
    time::Instant,
};

use easyfix_core::{
    basic_types::{FixStr, SessionStatusField},
    message::{DeserializeError, SessionMessage},
};
use futures_util::StreamExt;
pub(crate) use input_stream::{FirstMessageEvent, InputEvent, InputStream};
use thiserror::Error;
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    task,
};
use tracing::{Instrument, error, info, warn};

use crate::{
    application::{IoOperation, SessionHandler, Termination},
    engine::{
        FatalError, InputResult, LoopExit, OutboundStep, OutboundWake, PendingOutput, ResendStep,
        SessionEngine,
    },
    initiator::SessionStart,
    io::time::Sleep,
    messages_storage::MessagesStorage,
};

/// Session lifecycle requests delivered over the control channel.
pub(crate) enum ControlMsg {
    Logout {
        session_status: Option<SessionStatusField>,
        text: Option<Cow<'static, FixStr>>,
        disconnect: bool,
    },
    Disconnect,
    ResetRunningSession,
}

/// Awaits handler initialization, or returns `None` on a request to close.
pub(crate) async fn initialize_handler<H>(
    make_handler: impl Future<Output = Result<H, Box<dyn StdError + 'static>>>,
    control_rx: &mut mpsc::Receiver<ControlMsg>,
) -> Result<Option<H>, Box<dyn StdError + 'static>> {
    tokio::pin!(make_handler);
    loop {
        tokio::select! {
            // Preserve the normal opening path for constructors that are
            // immediately ready, including controls queued before first poll.
            biased;
            result = &mut make_handler => return result.map(Some),
            control = control_rx.recv() => match control {
                Some(ControlMsg::ResetRunningSession) => {
                    // Running resets only apply once the session is established.
                }
                Some(ControlMsg::Logout { .. } | ControlMsg::Disconnect) | None => {
                    return Ok(None);
                }
            },
        }
    }
}

async fn wait_timer(timer: &mut Option<Sleep>) {
    match timer {
        Some(sleep) => sleep.await,
        None => future::pending().await,
    }
}

#[derive(Debug, Error)]
enum OutputError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("fatal storage or replay error")]
    Fatal(#[from] FatalError),
}

impl OutputError {
    fn disconnect<M: SessionMessage>(self, engine: &mut SessionEngine<M>) {
        if let Self::Io(error) = self {
            engine.end_transport(Termination::IoError {
                operation: IoOperation::Write,
                error,
            });
        }
    }
}

/// Write pending output with a timeout per write, returning whether any bytes
/// were written. A storage error stops output immediately.
async fn flush_output<M, W, S>(
    writer: &mut W,
    storage: &mut S,
    engine: &mut SessionEngine<M>,
) -> Result<bool, OutputError>
where
    M: SessionMessage,
    W: AsyncWrite + Unpin,
    S: MessagesStorage,
{
    let write_timeout = engine.session_settings().write_timeout;
    let mut bytes_written = false;

    while let Some(pending) = engine.take_pending()? {
        let data: &[u8] = match &pending {
            PendingOutput::Stored(seq_num) => match storage.fetch(*seq_num, *seq_num).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    error!(%seq_num, operation = "fetch for send", %err, "storage read failed");
                    return Err(engine.fail_storage("fetch for send", &err).into());
                }
            },
            PendingOutput::Transient(range) => engine.transient_bytes(range.clone()),
        };
        engine
            .timer_backend()
            .timeout(write_timeout, writer.write_all(data))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP write timed out"))??;
        bytes_written = true;
    }
    engine.reset_transient_buffer();
    if bytes_written {
        engine
            .timer_backend()
            .timeout(write_timeout, writer.flush())
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TCP write timed out"))??;
        engine.on_output_written();
    }
    Ok(bytes_written)
}

/// Flush pending output, then prepare and deliver queued outbound entries
/// permitted by `SessionEngine::outbound_policy` and `app_budget`.
///
/// When `control_rx` is supplied, pending control messages are polled before
/// preparing each subsequent frame so an urgent [`ControlMsg::Disconnect`] can
/// abort remaining sends mid-drain. Returns whether any bytes were written.
/// Stops on exhausted numbering, critical admin serialization failure, or a
/// fatal error.
async fn drain_outbound<M, W, S, H>(
    writer: &mut W,
    storage: &mut S,
    engine: &mut SessionEngine<M>,
    handler: &mut H,
    mut app_budget: usize,
    mut control_rx: Option<&mut mpsc::Receiver<ControlMsg>>,
) -> Result<bool, OutputError>
where
    M: SessionMessage,
    W: AsyncWrite + Unpin,
    S: MessagesStorage,
    H: SessionHandler<M>,
{
    let mut bytes_written = flush_output(writer, storage, engine).await?;
    loop {
        if let Some(rx) = control_rx.as_deref_mut() {
            while let Ok(msg) = rx.try_recv() {
                dispatch_control(msg, engine);
            }
        }
        match engine.prepare_next_outbound(storage, handler, &mut app_budget)? {
            OutboundStep::Empty | OutboundStep::Stopped => break,
            OutboundStep::SerializeFailed => {}
            OutboundStep::Prepared => {
                bytes_written |= flush_output(writer, storage, engine).await?;
                // Session Test Cases Scenario 12: wait for the reply after
                // sending Logout, not while it is queued behind replay or a
                // blocked write.
                engine.mark_admin_written();
            }
        }
    }
    Ok(bytes_written)
}

/// Deliver the complete session-end report to the application.
/// Call after finishing staged sends and releasing both transport halves.
async fn finalize_session<M, H>(engine: &mut SessionEngine<M>, handler: &mut H)
where
    M: SessionMessage,
    H: SessionHandler<M>,
{
    let end = engine.take_session_end();
    handler.on_session_end(engine.session_id(), end).await;
}

/// Deliver a validated input result to the async application callback and feed
/// its decision back into the engine.
async fn dispatch_input_result<M, S, H>(
    result: InputResult<M>,
    engine: &mut SessionEngine<M>,
    storage: &mut S,
    handler: &mut H,
) -> Result<(), FatalError>
where
    M: SessionMessage,
    S: MessagesStorage,
    H: SessionHandler<M>,
{
    let InputResult::Deliver {
        msg,
        seq_num,
        msg_type,
        admin,
        span,
    } = result
    else {
        return Ok(());
    };

    async {
        match admin {
            Some(admin) => {
                let action = handler.on_admin_msg_in(&msg).await;
                engine.process_admin_input(msg, seq_num, msg_type, admin, action, storage)
            }
            None => {
                let action = handler.on_app_msg_in(msg).await;
                engine.process_app_input(seq_num, msg_type, action, storage)
            }
        }
    }
    .instrument(span)
    .await
}

/// Process one message from the active (or next pending) resend range.
///
/// Returns `Ok(false)` when no resend work remains. Storage or replay failures
/// are fatal. The caller must flush pending output before the next invocation.
async fn process_one_resend<M, S, H>(
    storage: &mut S,
    engine: &mut SessionEngine<M>,
    handler: &mut H,
) -> Result<bool, FatalError>
where
    M: SessionMessage,
    S: MessagesStorage,
    H: SessionHandler<M>,
{
    match engine.next_resend_step()? {
        ResendStep::Done => Ok(false),
        ResendStep::Advanced => Ok(true),
        ResendStep::Fetch { seq, end } => {
            let bytes = match storage.fetch(seq, end).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    error!(%seq, %end, operation = "fetch for replay", %err, "storage read failed");
                    return Err(engine.fail_storage("fetch for replay", &err));
                }
            };
            engine.process_resend_bytes(bytes, handler)?;
            Ok(true)
        }
    }
}

/// The role-specific opening move of a session - what goes through the engine
/// before its first admin output is flushed. Everything after that is shared,
/// see [`session_loop`].
pub(crate) enum SessionOpening<M> {
    /// Initiator: stage our own `Logon<A>` and wait for the response in the
    /// main loop.
    SendLogon(SessionStart),
    /// Acceptor: the first message already read from the connection, or the
    /// decode error of an invalid first Logon from a registered peer - fed
    /// into the engine's deserialize-error path, which answers per Test Cases
    /// Scenario 1S(d): (optional) Reject, Logout with Text(58), disconnect.
    FirstMessage(Result<Box<M>, DeserializeError>),
}

/// Session loop shared by both roles.
///
/// Runs the [`SessionOpening`] through the engine, drains and flushes the
/// opening admin output it produced (the Logon request, the Logon response, or
/// the Scenario 1S(d) Reject/Logout), then enters the main select loop where
/// `on_session_ready` fires once the session reaches `Established`. Every exit
/// goes through [`finalize_session`].
///
/// For [`SessionOpening::FirstMessage`], `input` must be the `InputStream`
/// already used to read that message - this preserves any bytes buffered past
/// it.
///
/// `storage` is borrowed, not consumed, so the caller retains ownership and
/// can return it to its session registry even if this future panics (the
/// acceptor's `session_task` relies on that for panic-safe storage handoff).
pub(crate) async fn session_loop<M, R, W, S, H>(
    opening: SessionOpening<M>,
    mut input: InputStream<R, M>,
    mut writer: W,
    mut engine: SessionEngine<M>,
    storage: &mut S,
    mut handler: H,
    mut control_rx: mpsc::Receiver<ControlMsg>,
) where
    M: SessionMessage,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: MessagesStorage,
    H: SessionHandler<M>,
{
    // --- Pre-loop: the opening move ---

    let opening_result = match opening {
        SessionOpening::SendLogon(start) => engine.send_logon_request(storage, start),
        SessionOpening::FirstMessage(first) => {
            match engine.on_first_message(first, storage, &mut handler) {
                Ok(result) => {
                    dispatch_input_result(result, &mut engine, storage, &mut handler).await
                }
                Err(error) => Err(error),
            }
        }
    };

    // Drain opening admin output and flush to TCP *before* acting on a
    // disconnect decision and before entering the main loop. On the happy path
    // this writes the Logon request or response; on a rejected first Logon the
    // engine has staged Logout(35=5) (and, where applicable, an optional
    // Reject(35=3)) and latched the disconnect, so flushing first ensures the
    // peer receives it rather than a bare TCP close (Test Cases Scenario 1S(d);
    // FIX Session Layer §4.3.10 recommends Logout with Text(58)).
    if opening_result.is_ok()
        && let Err(err) = drain_outbound(
            &mut writer,
            storage,
            &mut engine,
            &mut handler,
            0,
            Some(&mut control_rx),
        )
        .await
    {
        error!(%err, "failed to flush the opening admin output");
        err.disconnect(&mut engine);
    }

    // A session can be over before it starts: the opening was refused, a
    // closed outgoing numbering restored from storage left the Logon request
    // unstamped, or the flush above failed. Either way skip the main loop and
    // go straight to finalization without invoking `on_session_ready`.
    if engine.loop_exit().is_none() {
        // The only call: an acceptor leaves its opening either in
        // `LogonAccepted` (acknowledgement flushed above) or closing, and
        // `LogonAccepted` is entered only from `Idle`, so the main loop never
        // completes an opening. An opening Logon that silently left the
        // acceptor in `Idle` would break this and strand a later Logon in
        // `LogonAccepted` without `on_session_ready`.
        engine.mark_opening_complete();

        // --- Main loop ---

        run_session_loop(
            &mut input,
            &mut writer,
            &mut engine,
            storage,
            &mut handler,
            &mut control_rx,
        )
        .await;

        // --- Peer's logout: wait for its close ---
        //
        // The loop leaves on an acknowledged peer Logout without a disconnect
        // decision: the Logout initiator is the one who terminates the transport
        // (FIX Session Layer §4.6, Figure 9), so the connection is now the peer's
        // to close, and we wait for that - bounded by
        // `auto_disconnect_after_no_logout` when finite (Test Cases Scenario 13(b)).
        if let Some(deadline) = engine.peer_close_wait() {
            await_peer_close(&mut input, &mut engine, &mut control_rx, deadline).await;
        }
    }

    engine.finish_outbound(storage, &mut handler);
    drop(input);
    drop(writer);
    finalize_session(&mut engine, &mut handler).await;
}

/// Wait for the peer to close after its Logout was acknowledged. Preserve
/// the Logout context alongside EOF or a read failure, or record the timeout
/// or control decision that ended the wait.
///
/// Once our `Logout<5>` acknowledgement is sent, further peer bytes are
/// discarded until EOF rather than parsed as FIX (this implementation does
/// not handle a post-ACK `ResendRequest(35=2)` as permitted by FIX Session
/// Layer §4.10 row 15 when the peer detects a gap on our Logout ACK).
/// `NextNumIn` stays untouched, so any unconsumed traffic or missed resend
/// is recovered on reconnect.
//
// A write failure on the acknowledgement records the same Logout context
// but stops the session before this wait is entered.
async fn await_peer_close<M, R>(
    input: &mut InputStream<R, M>,
    engine: &mut SessionEngine<M>,
    control_rx: &mut mpsc::Receiver<ControlMsg>,
    deadline: Option<Instant>,
) where
    M: SessionMessage,
    R: AsyncRead + Unpin,
{
    let mut close_deadline = deadline.map(|at| engine.timer_backend().sleep_until(at));
    // Pin across loop iterations so a non-disconnecting ControlMsg does not
    // drop the future (and its DropGuard) mid-wait, keeping one aggregated
    // warning for all discarded post-Logout bytes.
    let mut peer_close = pin!(input.discard_until_closed());
    loop {
        tokio::select! {
            // Poll peer EOF ahead of the close deadline so an already-closed
            // connection wins same-poll races deterministically.
            biased;
            closed = &mut peer_close => {
                let termination = match closed {
                    Ok(()) => {
                        info!("peer closed the connection after its logout");
                        Termination::PeerClose
                    }
                    Err(error) => {
                        warn!(%error, "connection failed while awaiting the peer's close");
                        Termination::IoError { operation: IoOperation::Read, error }
                    }
                };
                engine.end_transport(termination);
                return;
            }
            () = wait_timer(&mut close_deadline) => {
                engine.on_peer_close_timeout();
                return;
            }
            Some(msg) = control_rx.recv() => {
                dispatch_control(msg, engine);
                if engine.peer_close_wait().is_none() {
                    return;
                }
            }
        }
    }
}

fn dispatch_control<M: SessionMessage>(msg: ControlMsg, engine: &mut SessionEngine<M>) {
    match msg {
        ControlMsg::ResetRunningSession => {
            engine.request_running_session_reset();
        }
        ControlMsg::Logout {
            session_status,
            text,
            disconnect,
        } => engine.on_control_logout(session_status, text, disconnect),
        ControlMsg::Disconnect => engine.on_control_disconnect(),
    }
}

/// Main session select loop. Shared between acceptor and initiator paths.
async fn run_session_loop<M, R, W, S, H>(
    input: &mut InputStream<R, M>,
    writer: &mut W,
    engine: &mut SessionEngine<M>,
    storage: &mut S,
    handler: &mut H,
    control_rx: &mut mpsc::Receiver<ControlMsg>,
) where
    M: SessionMessage,
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    S: MessagesStorage,
    H: SessionHandler<M>,
{
    let resend_batch_size = engine.session_settings().resend_batch_size.get();
    let queued_batch_size = engine.session_settings().queued_batch_size.get();

    let mut timer: Option<Sleep> = None;
    let mut armed_deadline: Option<Instant> = None;

    'session: loop {
        // --- Control (non-blocking) ---
        while let Ok(msg) = control_rx.try_recv() {
            dispatch_control(msg, engine);
        }

        // --- Timeouts ---
        if engine.loop_exit().is_none() {
            engine.poll_timeouts();
        }

        // --- Terminating iteration ---
        //
        // Runs ahead of every other section. `Abort` exits immediately; `Flush`
        // drains farewell output governed by `OutboundPolicy` (bounded to the
        // entry app queue length so a producer running across flush awaits
        // cannot extend teardown indefinitely).
        match engine.loop_exit() {
            Some(LoopExit::Abort) => break 'session,
            Some(LoopExit::Flush) => {
                let app_budget = engine.outbound_app_len();
                if let Err(err) = drain_outbound(
                    writer,
                    storage,
                    engine,
                    handler,
                    app_budget,
                    Some(control_rx),
                )
                .await
                {
                    error!(%err, "failed to flush output before disconnect");
                    err.disconnect(engine);
                }
                break 'session;
            }
            None => {}
        }

        // --- Session ready ---
        //
        // One-shot handoff upon first entering `Established`, after checking
        // pending control commands and terminating timeouts so a closing
        // session never emits `on_session_ready`, and before any further input
        // callback can run.
        if let Some(sender) = engine.take_ready_sender() {
            handler.on_session_ready(engine.session_id(), sender).await;
            continue 'session;
        }

        // --- Slow-consumer caps ---
        // Runs every iteration once logged on (including resend iterations),
        // ahead of `drain_outbound` so count/lag caps see the staged backlog
        // before another application message is popped.
        if engine.check_slow_consumer() {
            break 'session;
        }

        // --- Outbound drain ---
        //
        // Flush pending output, all ready admin entries, and at most one
        // staged application message per iteration so input, control, and
        // timers are not starved under a send flood.
        if let Err(err) =
            drain_outbound(writer, storage, engine, handler, 1, Some(control_rx)).await
        {
            error!(%err, "failed to flush outbound output");
            err.disconnect(engine);
            break 'session;
        }
        if engine.loop_exit().is_some() || !control_rx.is_empty() {
            continue 'session;
        }

        // --- Resend batch (if active) ---
        engine.activate_pending_resend();
        if engine.has_active_resend() {
            for _ in 0..resend_batch_size {
                match process_one_resend(storage, engine, handler).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(_) => break 'session,
                }
                if let Err(err) = flush_output(writer, storage, engine).await {
                    error!(%err, "failed to flush resend message");
                    err.disconnect(engine);
                    break 'session;
                }
            }
            if engine.loop_exit().is_some() || !control_rx.is_empty() {
                continue 'session;
            }
        }

        // --- Queued-message drain (up to batch_size per iteration) ---
        //
        // Stop mid-batch on replay, a ready admin reply (must be stamped
        // before any subsequent reset Logon), a closing decision, or pending
        // control.
        for _ in 0..queued_batch_size {
            if engine.has_resend_work()
                || engine.loop_exit().is_some()
                || engine.has_ready_admin()
                || !control_rx.is_empty()
            {
                break;
            }
            let result = match engine.next_queued_message(storage, handler) {
                Ok(Some(result)) => result,
                Ok(None) => break,
                Err(_) => break 'session,
            };
            if dispatch_input_result(result, engine, storage, handler)
                .await
                .is_err()
            {
                break 'session;
            }
        }
        if engine.loop_exit().is_some() || !control_rx.is_empty() {
            continue 'session;
        }

        // --- Reset completion and work continuation ---
        match engine.maybe_complete_pending_reset(storage) {
            Ok(true) => continue 'session,
            Ok(false) => {}
            Err(_) => break 'session,
        }

        if engine.has_resend_work()
            || engine.has_queued_message(storage.next_target_msg_seq_num().get())
            || engine.has_ready_admin()
        {
            task::yield_now().await;
            continue 'session;
        }

        // --- Event select ---
        engine.poll_timeouts();
        if engine.loop_exit().is_some() || engine.has_ready_admin() {
            continue 'session;
        }

        let next_deadline = engine.next_deadline();
        if let Some(at) = next_deadline {
            if armed_deadline != Some(at) {
                match &mut timer {
                    Some(sleep) => sleep.reset(at),
                    None => timer = Some(engine.timer_backend().sleep_until(at)),
                }
                armed_deadline = Some(at);
            }
        } else {
            armed_deadline = None;
        }
        let outbound_wake = engine.outbound_wake();
        let outbound_already_ready = engine.is_outbound_wake_ready(outbound_wake);
        let mut woke_on_outbound = false;

        tokio::select! {
            event = input.next() => {
                match event {
                    Some(InputEvent::Message(msg)) => {
                        let Ok(result) = engine.on_input(msg, storage, handler) else {
                            break 'session;
                        };
                        if dispatch_input_result(result, engine, storage, handler).await.is_err() {
                            break 'session;
                        }
                    }
                    Some(InputEvent::DeserializeError(error)) => {
                        if engine.on_deserialize_error(error, storage, handler).is_err() {
                            break 'session;
                        }
                    }
                    Some(InputEvent::TooLarge { frame_len }) => {
                        // The farewell Logout is staged here and written by
                        // the terminating block at the top of the next
                        // iteration, like every other engine-decided end.
                        engine.on_oversized_message(frame_len);
                    }
                    Some(InputEvent::IoError(err)) => {
                        error!(%err, "input I/O error");
                        engine.end_transport(Termination::IoError {
                            operation: IoOperation::Read,
                            error: err,
                        });
                        break 'session;
                    }
                    None => {
                        info!("input stream closed");
                        engine.end_transport(Termination::PeerClose);
                        break 'session;
                    }
                }
            }

            () = wait_timer(&mut timer), if next_deadline.is_some() => {
                armed_deadline = None;
                engine.poll_timeouts();
            }

            () = engine.wait_for_outbound(outbound_wake), if outbound_wake != OutboundWake::None => {
                woke_on_outbound = true;
            }

            Some(msg) = control_rx.recv() => {
                dispatch_control(msg, engine);
            }
        }

        // Yield once after an already-ready outbound wakeup so sibling
        // `LocalSet` tasks are not starved under a send flood or a
        // continuously re-staged failing message.
        if woke_on_outbound && outbound_already_ready {
            task::yield_now().await;
        }
    }
}
