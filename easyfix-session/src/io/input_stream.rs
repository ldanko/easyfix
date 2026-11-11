use std::{
    io,
    marker::PhantomData,
    mem::DropGuard,
    num::NonZeroUsize,
    pin::Pin,
    task::{Context, Poll, ready},
};

use bytes::{Buf, BytesMut};
use easyfix_core::{
    base_messages::MsgTypeBase,
    basic_types::NonZeroLength,
    deserializer::{
        DeserializeErrorKind, RawMessageError, frame_len, message_identity, raw_message,
    },
    message::{DeserializeError, SessionMessage},
};
use futures_util::Stream;
use memchr::memmem;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::io::poll_read_buf;
use tracing::{info, trace, warn};

use crate::session_id::SessionId;

#[cfg(test)]
mod tests;

/// Events yielded by [`InputStream`].
///
/// Timer-related events (input timeout, logout timeout) are managed by
/// the session loop, not the input stream.
#[derive(Debug)]
pub(crate) enum InputEvent<M> {
    Message(Box<M>),
    DeserializeError(DeserializeError),
    IoError(io::Error),
    /// The frame at the front of the input declares a length above the
    /// stream's limit. Reported from the framing fields alone, before the
    /// body is read; the bytes stay buffered.
    TooLarge {
        frame_len: usize,
    },
}

/// The declared length of the frame at the front of `buf` when it exceeds
/// `limit`. `None` while the framing fields are still arriving, when the
/// bytes are not a frame at all (`parse_message` reports that), or when the
/// frame fits.
fn oversized_frame(buf: &[u8], limit: usize) -> Option<usize> {
    frame_len(buf).ok().filter(|&len| len > limit)
}

/// Result of [`InputStream::first_message`] - like [`InputEvent`], but a
/// decode failure of a Logon(35=A) also carries the best-effort identity
/// recovered from the failed message's bytes, so the acceptor can answer it
/// per Test Cases Scenario 1S(d). That identity is `None` when the input was
/// garbled (no message span exists), the message was not a Logon, or the
/// identity could not be established beyond doubt.
#[derive(Debug)]
pub(crate) enum FirstMessageEvent<M> {
    Message(Box<M>),
    DeserializeError {
        error: DeserializeError,
        invalid_logon_identity: Option<SessionId>,
    },
    IoError(io::Error),
    /// The frame at the front of the input declares a length above the
    /// stream's limit. Reported from the framing fields alone, before the
    /// body is read; the bytes stay buffered.
    TooLarge {
        frame_len: usize,
    },
}

/// Start of every FIX message: `BeginString(8)` with its value prefix.
const MESSAGE_START: &[u8] = b"8=FIX";

/// Drops the garbled bytes at the front of `buf`, up to the next plausible
/// message start. Called after `raw_message` rejected offset 0.
fn process_garbled_data(buf: &mut BytesMut) {
    let len = buf.len();
    // Search for "8=FIX" - the start of any valid FIX message.
    // Uses SIMD-accelerated search instead of byte-by-byte raw_message() calls.
    // The search starts at index 1: offset 0 was just parsed and failed, so
    // it cannot be a valid message start.
    for offset in memmem::find_iter(&buf[1..], MESSAGE_START) {
        let offset = offset + 1;
        if let Ok(_) | Err(RawMessageError::Incomplete) = raw_message(&buf[offset..]) {
            buf.advance(offset);
            info!("dropped {offset} bytes of garbled message");
            return;
        }
    }
    // No complete needle - but the next message may start in the tail with
    // its `8=FIX` cut by the read boundary. Keep the longest tail that is a
    // proper prefix of the needle so the next read can complete it; every
    // such prefix is `Incomplete` to `raw_message`, never garbled again.
    // Offset 0 is never kept (it was just rejected), so this always makes
    // progress and `poll_next` cannot spin on the same bytes.
    let kept = (1..MESSAGE_START.len())
        .rev()
        .filter(|&n| n < len)
        .find(|&n| buf.ends_with(&MESSAGE_START[..n]))
        .unwrap_or(0);
    let dropped = len - kept;
    buf.advance(dropped);
    info!("dropped {dropped} bytes of garbled message");
}

fn parse_message<M: SessionMessage>(
    bytes: &mut BytesMut,
) -> Result<Option<Box<M>>, DeserializeError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    // The `trace!` macro evaluates its arguments lazily - the allocation
    // below happens only when a subscriber enables TRACE for this target,
    // e.g. RUST_LOG=easyfix_session::io::input_stream=trace.
    trace!(
        "Raw data input :: {}",
        String::from_utf8_lossy(bytes).replace('\x01', "|")
    );

    let src_len = bytes.len();

    match raw_message(bytes) {
        Ok((leftover, raw_msg)) => {
            let result = M::from_raw_message(raw_msg).map(Some);
            bytes.advance(src_len - leftover.len());
            result
        }
        Err(RawMessageError::Incomplete) => Ok(None),
        // The frame is complete and its extent is known, so the whole
        // message is skipped in one step. Scanning for the next `8=FIX`
        // instead could land on a look-alike inside the rejected body (a
        // Text(58) carrying one, say) and stall the stream on a phantom
        // frame until enough bytes arrive to disprove it.
        Err(err @ RawMessageError::InvalidChecksum { frame_len }) => {
            bytes.advance(frame_len);
            info!("dropped {frame_len} bytes of message with invalid checksum");
            Err(err.into())
        }
        Err(err) => {
            process_garbled_data(bytes);
            Err(err.into())
        }
    }
}

/// Best-effort identity recovery from a framed `Logon(35=A)` that failed
/// decoding - Test Cases Scenario 1S(d) needs the peer identity of an
/// invalid first Logon to answer it. Derives `SessionId` like
/// `SessionId::from_inbound` (CompIDs swapped); non-Logon first messages yield
/// `None` so the acceptor drops them silently (Scenario 2S).
fn invalid_logon_identity(bytes: &[u8]) -> Option<SessionId> {
    let id = message_identity(bytes)?;
    if id.msg_type.as_bytes() != MsgTypeBase::Logon.raw_value().as_bytes() {
        return None;
    }
    Some(SessionId::new(
        id.version,
        id.target_comp_id.to_owned(),
        id.sender_comp_id.to_owned(),
    ))
}

/// Cancel-safe input stream over an `AsyncRead` source.
///
/// Buffers incoming bytes in a `BytesMut` and yields complete FIX messages
/// as they become available. Garbled data is detected and skipped.
pub(crate) struct InputStream<S, M> {
    buffer: BytesMut,
    source: S,
    /// Largest frame the stream lets through. A frame declaring more is
    /// reported as `TooLarge` from its framing fields, before its body is
    /// read - so this, not the framing ceiling, is what bounds the buffer.
    max_message_size: usize,
    _message: PhantomData<fn() -> M>,
}

/// The input buffer starts with room for this many messages of
/// `max_message_size` bytes, so a burst of them lands in one read.
///
/// The buffer never grows past that. A read is issued only when the buffer
/// holds no complete message, that is at most the front of one frame - and
/// that frame is under `max_message_size`, or it would have been refused
/// from its framing fields (`oversized_frame`), or dropped as garbled by
/// `raw_message` before those fields could grow past their own bounds. So
/// the buffer holds less than one message's worth of bytes whenever it
/// reads, and the read adds at most the spare capacity.
const BUFFER_CAPACITY_FACTOR: usize = 16;

impl<S, M> InputStream<S, M> {
    /// Stream for an identified session: the buffer starts large enough to
    /// take a burst of `max_message_size` messages in one read.
    pub(crate) fn new(source: S, max_message_size: NonZeroLength) -> Self {
        let max_message_size = usize::from(max_message_size.get());
        InputStream {
            buffer: BytesMut::with_capacity(BUFFER_CAPACITY_FACTOR * max_message_size),
            source,
            max_message_size,
            _message: PhantomData,
        }
    }

    /// Stream for the first message of a connection whose session - and so
    /// whose `max_message_size` - is not known yet: `limit` stands in for it.
    /// The buffer starts at exactly that limit rather than a burst's worth:
    /// nothing is known about the peer, and `BUFFER_CAPACITY_FACTOR` times
    /// the limit per unauthenticated connection would pay for a burst that a
    /// single first message never is.
    pub(crate) fn for_first_message(source: S, limit: NonZeroUsize) -> Self {
        InputStream {
            buffer: BytesMut::with_capacity(limit.get()),
            source,
            max_message_size: limit.get(),
            _message: PhantomData,
        }
    }

    /// Construct an [`InputStream`] with a pre-existing buffer. Used by
    /// the acceptor when it reads the first (Logon) message with a
    /// small buffer, then continues with the session's full
    /// `max_message_size` while preserving any bytes already buffered past
    /// the first message.
    pub(crate) fn from_parts(
        source: S,
        mut buffer: BytesMut,
        max_message_size: NonZeroLength,
    ) -> Self {
        let max_message_size = usize::from(max_message_size.get());
        let target = BUFFER_CAPACITY_FACTOR * max_message_size;
        if buffer.capacity() < target {
            // `reserve` guarantees `capacity >= len + additional`, so the
            // top-up must be computed from `len`, not `capacity`.
            buffer.reserve(target - buffer.len());
        }
        InputStream {
            buffer,
            source,
            max_message_size,
            _message: PhantomData,
        }
    }

    /// Decompose the stream, returning the reader and any buffered
    /// bytes. Used by the acceptor to hand off the underlying TCP
    /// connection to a freshly-sized [`InputStream`] after the first
    /// message has identified the session.
    pub(crate) fn into_parts(self) -> (S, BytesMut) {
        (self.source, self.buffer)
    }
}

impl<S, M> InputStream<S, M>
where
    S: AsyncRead + Unpin,
    M: SessionMessage,
{
    /// Read the acceptor's first message. Behaves like the `Stream` impl
    /// (`None` on EOF), except that a decode failure of a Logon also
    /// hands out the identity recovered from the failed message - see
    /// [`FirstMessageEvent`]. Cancel-safe: partial reads stay buffered.
    ///
    /// A frame declaring more than the stream's limit stops the read with
    /// [`FirstMessageEvent::TooLarge`] as soon as its framing fields are in.
    pub(crate) async fn first_message(&mut self) -> Option<FirstMessageEvent<M>> {
        loop {
            if let Some(frame_len) = oversized_frame(&self.buffer, self.max_message_size) {
                return Some(FirstMessageEvent::TooLarge { frame_len });
            }
            // Copy the framed message aside - `parse_message` consumes the
            // failed message's bytes before returning the error, and
            // identity recovery needs them. Only a complete message can
            // fail to decode, so nothing is copied until one is framed,
            // and then only the message itself: at most once per
            // connection, bounded by the framing ceiling.
            //
            // Framing an incomplete buffer stops at BodyLength, so this
            // check costs nothing per read. Snapshotting the whole buffer
            // unconditionally - as this did - copied it once per socket
            // read instead, which a peer drip-feeding the first message
            // turns into quadratic work before any identity is known.
            let framed = match raw_message(&self.buffer) {
                Ok((leftover, _)) => {
                    let len = self.buffer.len() - leftover.len();
                    Some(self.buffer[..len].to_vec())
                }
                Err(_) => None,
            };
            match parse_message::<M>(&mut self.buffer) {
                Ok(Some(msg)) => return Some(FirstMessageEvent::Message(msg)),
                Ok(None) => {}
                // Garbled input: the consumed span is dropped garbage,
                // not a message - see `process_garbled_data`. There is
                // nothing to recover an identity from.
                Err(error) if matches!(error.kind, DeserializeErrorKind::Garbled(_)) => {
                    return Some(FirstMessageEvent::DeserializeError {
                        error,
                        invalid_logon_identity: None,
                    });
                }
                Err(error) => {
                    return Some(FirstMessageEvent::DeserializeError {
                        error,
                        invalid_logon_identity: framed.as_deref().and_then(invalid_logon_identity),
                    });
                }
            }

            // Not enough buffered data - read more from the socket.
            match self.source.read_buf(&mut self.buffer).await {
                Ok(0) => {
                    info!("Stream closed before first message");
                    return None;
                }
                Ok(_) => continue,
                Err(err) => return Some(FirstMessageEvent::IoError(err)),
            }
        }
    }

    /// Read until the peer closes the connection, discarding everything -
    /// bytes already buffered included. For the wait after a Logout exchange,
    /// where nothing the peer sends is owed a look and only the close matters.
    ///
    /// Cancel-safe: already-buffered bytes and every completed read are folded
    /// into a `DropGuard` and cleared from the buffer before the next `.await`,
    /// so cancellation neither loses nor double-counts discarded bytes in the
    /// warning log.
    pub(crate) async fn discard_until_closed(&mut self) -> io::Result<()> {
        let mut discarded = DropGuard::new(self.buffer.len(), |bytes| {
            if bytes > 0 {
                warn!(
                    bytes,
                    "peer kept sending after the Logout exchange, discarded"
                );
            }
        });
        self.buffer.clear();
        loop {
            match self.source.read_buf(&mut self.buffer).await? {
                0 => break,
                n => {
                    *discarded = discarded.saturating_add(n);
                    self.buffer.clear();
                }
            }
        }
        Ok(())
    }
}

impl<S, M> Stream for InputStream<S, M>
where
    S: AsyncRead + Unpin,
    M: SessionMessage,
{
    type Item = InputEvent<M>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        loop {
            if let Some(frame_len) = oversized_frame(&this.buffer, this.max_message_size) {
                return Poll::Ready(Some(InputEvent::TooLarge { frame_len }));
            }
            match parse_message::<M>(&mut this.buffer) {
                Ok(Some(msg)) => {
                    return Poll::Ready(Some(InputEvent::Message(msg)));
                }
                Ok(None) => {}
                Err(error) => {
                    return Poll::Ready(Some(InputEvent::DeserializeError(error)));
                }
            }

            // Not enough buffered data - read more from the socket.
            match ready!(poll_read_buf(
                Pin::new(&mut this.source),
                cx,
                &mut this.buffer
            )) {
                Ok(0) => {
                    if this.buffer.is_empty() {
                        info!("Stream closed");
                    } else {
                        warn!(
                            buffered_bytes = this.buffer.len(),
                            "Stream closed with partial message in buffer"
                        );
                    }
                    return Poll::Ready(None);
                }
                Ok(_) => continue,
                Err(err) => return Poll::Ready(Some(InputEvent::IoError(err))),
            }
        }
    }
}
