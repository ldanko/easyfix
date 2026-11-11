//! Linear cursor arena for transient message serialization.
//!
//! Holds serialized bytes for resends, gap fills, and sends with history
//! disabled. Multiple messages can be serialized into disjoint byte ranges
//! before the IO loop flushes them to the transport and resets the cursor.

use std::ops::Range;

#[cfg(test)]
mod tests;

const INITIAL_SLOTS: usize = 4;

pub(super) struct TransientArena {
    buf: Vec<u8>,
    max_message_size: usize,
    cursor: usize,
}

impl TransientArena {
    pub(super) fn new(max_message_size: usize) -> Self {
        Self {
            buf: vec![0u8; max_message_size.saturating_mul(INITIAL_SLOTS)],
            max_message_size,
            cursor: 0,
        }
    }

    /// Read-only view of a previously written byte range.
    pub(super) fn slice(&self, range: Range<usize>) -> &[u8] {
        &self.buf[range]
    }

    /// Reset the write cursor to zero while retaining allocated capacity.
    pub(super) fn reset(&mut self) {
        self.cursor = 0;
    }

    /// Serialize into the next `max_message_size` window via `f`.
    ///
    /// Always hands `f` a slice of length `max_message_size` so `Serializer`
    /// enforces the configured limit and computes the `BodyLength(9)`
    /// placeholder width from it. Grows the backing buffer on demand without
    /// invalidating earlier ranges. On `Err`, leaves the cursor unchanged.
    pub(super) fn write<F, E>(&mut self, f: F) -> Result<Range<usize>, E>
    where
        F: FnOnce(&mut [u8]) -> Result<usize, E>,
    {
        let required = self.cursor + self.max_message_size;
        if required > self.buf.len() {
            self.buf.resize(required, 0);
        }
        let len = f(&mut self.buf[self.cursor..required])?;
        let range = self.cursor..self.cursor + len;
        self.cursor = range.end;
        Ok(range)
    }
}
