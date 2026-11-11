//! Reading FIX tag-value messages.
//!
//! Two stages: [`raw_message`] frames one message out of a byte stream,
//! checking BeginString, BodyLength and CheckSum without looking inside;
//! [`Deserializer`] then walks that frame's body, handing typed values to the
//! generated message types. Both borrow from the input rather than copying it.
//!
//! Failures are classified by what the session must do about them - see
//! [`DeserializeErrorKind`].

use std::{error::Error as StdError, fmt, ops, sync::LazyLock};

use memchr::{memchr, memmem};

use crate::{
    base_messages::SessionRejectReasonBase,
    basic_types::{
        Amt, Boolean, Char, Country, Currency, Data, DayOfMonth, Decimal, Exchange, FixStr,
        FixString, FixedOffset, Float, Int, Language, Length, LocalMktDate, LocalMktTime,
        MonthYear, MultipleCharValue, MultipleStringValue, NaiveDate, NaiveTime, NumInGroup,
        Percentage, Price, PriceOffset, Qty, SeqNum, SessionRejectReasonField, TagNum, Tenor,
        TenorUnit, TenorValue, TimePrecision, TimeZone, TzTimeOnly, TzTimestamp, Utc, UtcDateOnly,
        UtcTimeOnly, UtcTimestamp, XmlData,
    },
    version::Version,
};

#[cfg(test)]
mod tests;

/// Why a message could not be framed or parsed as FIX at all.
///
/// A garbled message is logged and dropped without a reply - the session
/// neither rejects it nor advances a sequence number (FIX Session Layer
/// §4.5.2). The gap it leaves is recovered by the next well-formed message
/// triggering a `ResendRequest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GarbledReason {
    /// The byte stream ended before a complete message could be parsed - either
    /// at the framing level (`RawMessageError::Incomplete`) or inside a field
    /// value whose terminating SOH never appeared.
    IncompleteMessageData,
    /// The bytes are present but don't match the expected framing or field
    /// format (e.g. the byte where an SOH separator was expected is something
    /// else).
    MessageNotWellFormed,
    /// Computed checksum does not match the Checksum(10) value.
    InvalidChecksum,
    /// BeginString(8) is not a recognized FIX version identifier (bad format
    /// or an unknown version). A *recognized but wrong* version is not
    /// garbled; it is a [`LogoutReason::BeginStringMismatch`].
    InvalidBeginString,
    /// The third tag of the message is not MsgType(35), as required by the
    /// FIX framing rules.
    MsgTypeNotThirdTag,
}

impl fmt::Display for GarbledReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GarbledReason::IncompleteMessageData => f.write_str("incomplete message data"),
            GarbledReason::MessageNotWellFormed => f.write_str("message not well formed"),
            GarbledReason::InvalidChecksum => f.write_str("invalid checksum"),
            GarbledReason::InvalidBeginString => f.write_str("invalid BeginString<8>"),
            GarbledReason::MsgTypeNotThirdTag => f.write_str("MsgType<35> not third tag"),
        }
    }
}

/// Cause of a [`DeserializeErrorKind::Logout`] - a well-formed message that the
/// session must answer with a Logout(35=5) and disconnect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogoutReason {
    /// MsgSeqNum(34) is missing.
    MsgSeqNumMissing,
    /// BeginString(8) is a recognized FIX version but not the one expected for
    /// this session.
    BeginStringMismatch,
}

impl fmt::Display for LogoutReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LogoutReason::MsgSeqNumMissing => f.write_str("MsgSeqNum<34> missing"),
            LogoutReason::BeginStringMismatch => f.write_str("invalid BeginString<8>"),
        }
    }
}

/// A failed deserialization, classified by what the session must do about it.
///
/// The three variants are three different reactions, not three severities.
#[derive(Debug)]
pub enum DeserializeErrorKind {
    /// Not a FIX message. Log it and drop it silently; do not reply and do not
    /// touch sequence numbers.
    Garbled(GarbledReason),
    /// Well-formed, but the session cannot continue. Send `Logout<5>` and
    /// disconnect.
    Logout(LogoutReason),
    /// A field-level violation in an otherwise well-formed message. Send
    /// `Reject<3>` and carry on.
    Reject {
        /// MsgType(35) of the failed message, when it was parsed.
        msg_type: Option<FixString>,
        /// MsgSeqNum(34) to quote as `RefSeqNum(45)` on the Reject.
        seq_num: SeqNum,
        /// Tag that failed, quoted as `RefTagID(371)`. `None` when no single
        /// tag is to blame.
        tag: Option<TagNum>,
        /// Value for `SessionRejectReason(373)`.
        reason: SessionRejectReasonField,
    },
}

impl fmt::Display for DeserializeErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeserializeErrorKind::Garbled(reason) => write!(f, "garbled message: {reason}"),
            DeserializeErrorKind::Logout(reason) => write!(f, "logout: {reason}"),
            DeserializeErrorKind::Reject {
                tag: Some(tag),
                reason,
                ..
            } => write!(f, "{reason} (tag={tag})"),
            DeserializeErrorKind::Reject {
                tag: None, reason, ..
            } => write!(f, "{reason}"),
        }
    }
}

impl StdError for DeserializeErrorKind {}

impl From<RawMessageError> for DeserializeErrorKind {
    fn from(error: RawMessageError) -> Self {
        match error {
            RawMessageError::Incomplete => {
                DeserializeErrorKind::Garbled(GarbledReason::IncompleteMessageData)
            }
            RawMessageError::Garbled => {
                DeserializeErrorKind::Garbled(GarbledReason::MessageNotWellFormed)
            }
            RawMessageError::InvalidChecksum { .. } => {
                DeserializeErrorKind::Garbled(GarbledReason::InvalidChecksum)
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DeserializeErrorKindInternal {
    /// The input ended at a point where a longer input could still have
    /// parsed; only more bytes can tell truncation from malformation.
    #[error("Incomplete")]
    Incomplete,
    /// The input is malformed regardless of any further bytes.
    #[error("{0:?}")]
    Error(SessionRejectReasonBase),
}

fn deserialize_tag<'a>(bytes: &'a [u8], tag: &'a [u8]) -> Result<&'a [u8], RawMessageError> {
    if bytes.len() < tag.len() {
        Err(RawMessageError::Incomplete)
    } else if bytes.starts_with(tag) {
        Ok(&bytes[tag.len()..])
    } else {
        Err(RawMessageError::Garbled)
    }
}

/// Parse the `CheckSum(10)` value: exactly three digits and SOH. The value
/// is returned as declared - `u16` because three digits reach 999, and
/// whether it matches is for the caller to decide.
//
// Only the field's shape is judged here. A malformed field (`A23`, a
// missing SOH) is `Garbled`: without the fixed three-digit-plus-SOH shape
// the frame has no known end, so the caller must resynchronize rather than
// skip it. `InvalidChecksum` is reserved for a well-shaped field whose value
// disagrees, where the frame extent is certain - `raw_message` decides that,
// as it alone knows the frame length to report.
fn deserialize_checksum(bytes: &[u8]) -> Result<(&[u8], u16), RawMessageError> {
    if bytes.len() < 4 {
        return Err(RawMessageError::Incomplete);
    }

    let mut value: u16 = 0;
    for b in &bytes[0..3] {
        match b {
            n @ b'0'..=b'9' => value = value * 10 + u16::from(n - b'0'),
            _ => return Err(RawMessageError::Garbled),
        }
    }

    if bytes[3] != b'\x01' {
        return Err(RawMessageError::Garbled);
    }

    Ok((&bytes[4..], value))
}

/// Longest valid fractional-second width: 12 digits (picoseconds).
const MAX_FRACTION_DIGITS: usize = 12;

/// Parse the fixed-width `YYYYMMDD-HH:MM` prefix shared by UTC and TZ
/// timestamps. Returns the date, hour, minute and the unconsumed tail.
/// The month and day are shape-checked here and range-checked by the
/// calendar (`ValueIsIncorrect` when out of range).
///
/// The seconds are left to the caller: UTC timestamps require them, TZ
/// timestamps do not (TagValue Encoding section 6.2.2).
fn parse_timestamp_head(
    buf: &[u8],
) -> Result<(NaiveDate, u32, u32, &[u8]), DeserializeErrorKindInternal> {
    let [
        // Year
        y3 @ b'0'..=b'9',
        y2 @ b'0'..=b'9',
        y1 @ b'0'..=b'9',
        y0 @ b'0'..=b'9',
        // Month
        m1 @ b'0'..=b'1',
        m0 @ b'0'..=b'9',
        // Day
        d1 @ b'0'..=b'3',
        d0 @ b'0'..=b'9',
        b'-',
        // Hour
        h1 @ b'0'..=b'2',
        h0 @ b'0'..=b'9',
        b':',
        // Minute
        mm1 @ b'0'..=b'5',
        mm0 @ b'0'..=b'9',
        rest @ ..,
    ] = buf
    else {
        // Too short to hold the prefix at all - only more bytes can tell
        // truncation from malformation.
        return if buf.len() < 14 {
            Err(DeserializeErrorKindInternal::Incomplete)
        } else {
            Err(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            ))
        };
    };

    let year = (y3 - b'0') as i32 * 1000
        + (y2 - b'0') as i32 * 100
        + (y1 - b'0') as i32 * 10
        + (y0 - b'0') as i32;
    let month = (m1 - b'0') as u32 * 10 + (m0 - b'0') as u32;
    let day = (d1 - b'0') as u32 * 10 + (d0 - b'0') as u32;
    let naive_date = NaiveDate::from_ymd_opt(year, month, day).ok_or(
        DeserializeErrorKindInternal::Error(SessionRejectReasonBase::ValueIsIncorrect),
    )?;
    let hour = (h1 - b'0') as u32 * 10 + (h0 - b'0') as u32;
    let min = (mm1 - b'0') as u32 * 10 + (mm0 - b'0') as u32;
    Ok((naive_date, hour, min, rest))
}

/// Parse the seconds of a UTC time: 00-59, or 60 for a leap second.
/// chrono represents a leap second as sec=59 with nanosecond >= 1_000_000_000,
/// so the leap case reports 59 plus a whole second of nanosecond offset.
/// Returns (seconds, leap nanosecond offset, rest).
fn parse_utc_seconds(buf: &[u8]) -> Result<(u32, u32, &[u8]), DeserializeErrorKindInternal> {
    match buf {
        [s1 @ b'0'..=b'5', s0 @ b'0'..=b'9', rest @ ..] => {
            Ok(((s1 - b'0') as u32 * 10 + (s0 - b'0') as u32, 0, rest))
        }
        [b'6', b'0', rest @ ..] => Ok((59, 1_000_000_000, rest)),
        _ if buf.len() < 2 => Err(DeserializeErrorKindInternal::Incomplete),
        _ => Err(DeserializeErrorKindInternal::Error(
            SessionRejectReasonBase::IncorrectDataFormatForValue,
        )),
    }
}

/// Parse the optional fractional-second part of a timestamp: either absent
/// (no leading period) or a period followed by exactly 3, 6, 9 or 12 digits.
/// Stops at the first non-digit byte and leaves terminator handling to the
/// caller. A 12-digit (picosecond) fraction is truncated to nanoseconds -
/// chrono cannot hold picosecond resolution.
/// Returns (nanoseconds, precision, rest).
#[expect(
    clippy::cast_possible_truncation,
    reason = "the accumulator is reduced to nanoseconds below, so it is at most 999_999_999"
)]
fn parse_fraction_of_second(
    buf: &[u8],
) -> Result<(u32, TimePrecision, &[u8]), DeserializeErrorKindInternal> {
    let [b'.', digits @ ..] = buf else {
        return Ok((0, TimePrecision::Secs, buf));
    };

    let mut fraction_of_second: u64 = 0;
    let mut count: usize = 0;
    for &byte in digits {
        match byte {
            // One digit more than the longest valid width can never
            // become valid, no matter how the value continues.
            b'0'..=b'9' if count == MAX_FRACTION_DIGITS => {
                return Err(DeserializeErrorKindInternal::Error(
                    SessionRejectReasonBase::IncorrectDataFormatForValue,
                ));
            }
            n @ b'0'..=b'9' => {
                // No overflow: at most 12 digits accumulate.
                fraction_of_second = fraction_of_second * 10 + u64::from(n - b'0');
                count += 1;
            }
            _ => break,
        }
    }

    let rest = &digits[count..];
    let (nanos, precision) = match count {
        3 => (fraction_of_second * 1_000_000, TimePrecision::Millis),
        6 => (fraction_of_second * 1_000, TimePrecision::Micros),
        9 => (fraction_of_second, TimePrecision::Nanos),
        // chrono can't hold picoseconds - truncate to nanoseconds
        12 => (fraction_of_second / 1_000, TimePrecision::Nanos),
        // The digits ran out at the end of the input; more bytes could
        // still have completed a valid width.
        _ if rest.is_empty() => return Err(DeserializeErrorKindInternal::Incomplete),
        _ => {
            return Err(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            ));
        }
    };
    // Bounded by construction: at most 999_999_999.
    Ok((nanos as u32, precision, rest))
}

/// Parse a UtcTimestamp value from the start of `buf` without consuming any
/// terminator. On success returns the parsed value and the unconsumed tail;
/// the caller decides what must follow (SOH in tag-value streams, end of
/// input for length-delimited values).
///
/// Accepted format is either YYYYMMDD-HH:MM:SS (whole seconds) or
/// YYYYMMDD-HH:MM:SS.sss* with a 3, 6, 9 or 12 digit fraction (picoseconds
/// truncated to nanoseconds); SS = 60 is accepted as a UTC leap second.
pub(crate) fn parse_utc_timestamp(
    buf: &[u8],
) -> Result<(UtcTimestamp, &[u8]), DeserializeErrorKindInternal> {
    let (naive_date, hour, min, rest) = parse_timestamp_head(buf)?;
    // UTC timestamps always carry seconds.
    let rest = match rest {
        [b':', rest @ ..] => rest,
        [] => return Err(DeserializeErrorKindInternal::Incomplete),
        _ => {
            return Err(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            ));
        }
    };
    let (sec, leap_offset, rest) = parse_utc_seconds(rest)?;
    let (fraction_of_second, precision, rest) = parse_fraction_of_second(rest)?;

    let naive_date_time = naive_date
        .and_hms_nano_opt(hour, min, sec, leap_offset + fraction_of_second)
        .ok_or(DeserializeErrorKindInternal::Error(
            SessionRejectReasonBase::ValueIsIncorrect,
        ))?;
    let timestamp = Utc.from_utc_datetime(&naive_date_time);
    Ok((UtcTimestamp::with_precision(timestamp, precision), rest))
}

/// Parse a UtcTimeOnly value from the start of `buf` without consuming any
/// terminator, mirroring the [`parse_utc_timestamp`] contract.
///
/// Accepted format is HH:MM:SS with the same optional fraction as
/// UtcTimestamp; SS = 60 is accepted as a UTC leap second.
pub(crate) fn parse_utc_time_only(
    buf: &[u8],
) -> Result<(UtcTimeOnly, &[u8]), DeserializeErrorKindInternal> {
    let [
        // Hour
        h1 @ b'0'..=b'2',
        h0 @ b'0'..=b'9',
        b':',
        // Minute
        m1 @ b'0'..=b'5',
        m0 @ b'0'..=b'9',
        b':',
        rest @ ..,
    ] = buf
    else {
        return if buf.len() < 6 {
            Err(DeserializeErrorKindInternal::Incomplete)
        } else {
            Err(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            ))
        };
    };

    let hour = (h1 - b'0') as u32 * 10 + (h0 - b'0') as u32;
    let min = (m1 - b'0') as u32 * 10 + (m0 - b'0') as u32;
    let (sec, leap_offset, rest) = parse_utc_seconds(rest)?;
    let (fraction_of_second, precision, rest) = parse_fraction_of_second(rest)?;

    let time = NaiveTime::from_hms_nano_opt(hour, min, sec, leap_offset + fraction_of_second)
        .ok_or(DeserializeErrorKindInternal::Error(
            SessionRejectReasonBase::ValueIsIncorrect,
        ))?;
    Ok((UtcTimeOnly::with_precision(time, precision), rest))
}

/// Parse a timezone offset from the start of `buf` without consuming any
/// terminator, mirroring the [`parse_utc_timestamp`] contract.
///
/// Accepted format is `Z`, `+hh`, `-hh`, `+hh:mm` or `-hh:mm`, with
/// `mm` = 00-59 (TagValue Encoding section 6.2.2).
///
/// The hour range is left to [`FixedOffset`], which bounds it to less than
/// a day. The spec text says `hh` = 01-12, but offsets of +13 and +14 exist
/// and a conforming counterparty may send them.
//
// The form with minutes is matched first, so an offset that carries them is
// never truncated to whole hours; an out-of-range `mm` falls through to the
// whole-hour form and is rejected by the caller, which finds the leftover
// digits where a terminator or the end of the value should be.
fn parse_tz_offset(buf: &[u8]) -> Result<(FixedOffset, &[u8]), DeserializeErrorKindInternal> {
    let (total_secs, rest) = match buf {
        [b'Z', rest @ ..] => (0, rest),
        [
            sign @ (b'+' | b'-'),
            h1 @ b'0'..=b'9',
            h0 @ b'0'..=b'9',
            b':',
            m1 @ b'0'..=b'5',
            m0 @ b'0'..=b'9',
            rest @ ..,
        ] => {
            let hours = (h1 - b'0') as i32 * 10 + (h0 - b'0') as i32;
            let minutes = (m1 - b'0') as i32 * 10 + (m0 - b'0') as i32;
            let total_secs = hours * 3600 + minutes * 60;
            (
                if *sign == b'-' {
                    -total_secs
                } else {
                    total_secs
                },
                rest,
            )
        }
        [
            sign @ (b'+' | b'-'),
            h1 @ b'0'..=b'9',
            h0 @ b'0'..=b'9',
            rest @ ..,
        ] => {
            let total_secs = ((h1 - b'0') as i32 * 10 + (h0 - b'0') as i32) * 3600;
            (
                if *sign == b'-' {
                    -total_secs
                } else {
                    total_secs
                },
                rest,
            )
        }
        [] => return Err(DeserializeErrorKindInternal::Incomplete),
        _ => {
            return Err(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            ));
        }
    };

    let offset = FixedOffset::east_opt(total_secs).ok_or(DeserializeErrorKindInternal::Error(
        SessionRejectReasonBase::ValueIsIncorrect,
    ))?;
    Ok((offset, rest))
}

/// Parse a TzTimestamp value from the start of `buf` without consuming any
/// terminator, mirroring the [`parse_utc_timestamp`] contract.
///
/// Accepted format is `YYYYMMDD-HH:MM[:SS][.sss*]` followed by a timezone
/// offset. Unlike UTC timestamps there is no leap second here (SS = 00-59),
/// and the seconds are optional: the grammar in TagValue Encoding section
/// 6.2.2 shows them, but every example in that table omits them
/// ("20060901-07:39Z", "20060901-13:09.123+05:30"). The offset, in contrast,
/// is required - see [`TzTimestamp`] for why.
pub(crate) fn parse_tz_timestamp(
    buf: &[u8],
) -> Result<(TzTimestamp, &[u8]), DeserializeErrorKindInternal> {
    let (naive_date, hour, min, rest) = parse_timestamp_head(buf)?;
    // Optional :SS, same shape as TzTimeOnly - a colon followed by anything
    // else is left for the stages below to reject.
    let (sec, rest) = match rest {
        [b':', s1 @ b'0'..=b'5', s0 @ b'0'..=b'9', rest @ ..] => {
            ((s1 - b'0') as u32 * 10 + (s0 - b'0') as u32, rest)
        }
        _ => (0, rest),
    };
    let (fraction_of_second, precision, rest) = parse_fraction_of_second(rest)?;
    let (offset, rest) = parse_tz_offset(rest)?;

    let naive_date_time = naive_date
        .and_hms_nano_opt(hour, min, sec, fraction_of_second)
        .ok_or(DeserializeErrorKindInternal::Error(
            SessionRejectReasonBase::ValueIsIncorrect,
        ))?;
    let timestamp = offset
        .from_local_datetime(&naive_date_time)
        .single()
        .ok_or(DeserializeErrorKindInternal::Error(
            SessionRejectReasonBase::ValueIsIncorrect,
        ))?;
    Ok((TzTimestamp::with_precision(timestamp, precision), rest))
}

/// Parse a TzTimeOnly value from the start of `buf` without consuming any
/// terminator, mirroring the [`parse_utc_timestamp`] contract.
///
/// Accepted format is `HH:MM[:SS][.sss*]` followed by a timezone offset -
/// the seconds are optional here, and default to zero when absent. The
/// offset is required - see [`TzTimestamp`] for why.
pub(crate) fn parse_tz_time_only(
    buf: &[u8],
) -> Result<(TzTimeOnly, &[u8]), DeserializeErrorKindInternal> {
    let [
        // Hour
        h1 @ b'0'..=b'2',
        h0 @ b'0'..=b'9',
        b':',
        // Minute
        m1 @ b'0'..=b'5',
        m0 @ b'0'..=b'9',
        rest @ ..,
    ] = buf
    else {
        return if buf.len() < 5 {
            Err(DeserializeErrorKindInternal::Incomplete)
        } else {
            Err(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            ))
        };
    };
    let hour = (h1 - b'0') as u32 * 10 + (h0 - b'0') as u32;
    let min = (m1 - b'0') as u32 * 10 + (m0 - b'0') as u32;

    // Optional :SS. A colon followed by anything else is left for the stages
    // below to reject - treating it as truncation here would turn a framed
    // but malformed value into a garbled message, which drops it without a
    // Reject (FIX Session Test Cases Scenario 14, row f).
    let (sec, rest) = match rest {
        [b':', s1 @ b'0'..=b'5', s0 @ b'0'..=b'9', rest @ ..] => {
            ((s1 - b'0') as u32 * 10 + (s0 - b'0') as u32, rest)
        }
        _ => (0, rest),
    };
    let (fraction_of_second, precision, rest) = parse_fraction_of_second(rest)?;
    let (offset, rest) = parse_tz_offset(rest)?;

    let time = NaiveTime::from_hms_nano_opt(hour, min, sec, fraction_of_second).ok_or(
        DeserializeErrorKindInternal::Error(SessionRejectReasonBase::ValueIsIncorrect),
    )?;
    Ok((TzTimeOnly::new(time, offset, precision), rest))
}

/// Parse a Tenor value from the start of `buf` without consuming any
/// terminator, mirroring the [`parse_utc_timestamp`] contract.
///
/// Accepted format is a unit code (`D`, `M`, `W` or `Y`) followed by a
/// non-zero decimal value, e.g. `M3`. Digits are consumed greedily, so a
/// tag-value caller must still check that the tail starts with SOH.
pub(crate) fn parse_tenor(buf: &[u8]) -> Result<(Tenor, &[u8]), DeserializeErrorKindInternal> {
    let [unit, rest @ ..] = buf else {
        return Err(DeserializeErrorKindInternal::Incomplete);
    };
    let unit = TenorUnit::from_byte(*unit).ok_or(DeserializeErrorKindInternal::Error(
        SessionRejectReasonBase::IncorrectDataFormatForValue,
    ))?;

    let mut value: u16 = 0;
    let mut digits = 0;
    let mut rest = rest;
    while let [d @ b'0'..=b'9', tail @ ..] = rest {
        value = value
            .checked_mul(10)
            .and_then(|v| v.checked_add(u16::from(d - b'0')))
            .ok_or(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::ValueIsIncorrect,
            ))?;
        digits += 1;
        rest = tail;
    }

    // No digits leaves the value at zero, so one check covers both cases.
    // With nothing but digits consumed so far, more input could still turn
    // either of them into a valid value - only an exhausted buffer separates
    // truncation from malformation.
    let Some(value) = TenorValue::new(value) else {
        return if rest.is_empty() {
            Err(DeserializeErrorKindInternal::Incomplete)
        } else if digits == 0 {
            Err(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            ))
        } else {
            Err(DeserializeErrorKindInternal::Error(
                SessionRejectReasonBase::ValueIsIncorrect,
            ))
        };
    };

    Ok((Tenor { unit, value }, rest))
}

fn deserialize_str(bytes: &[u8]) -> Result<(&[u8], &FixStr), DeserializeErrorKindInternal> {
    for (i, b) in bytes.iter().enumerate() {
        match b {
            // No control character is allowed
            0x00 | 0x02..=0x1f | 0x7f..=0xff => {
                return Err(DeserializeErrorKindInternal::Error(
                    SessionRejectReasonBase::ValueIsIncorrect,
                ));
            }
            // Except SOH which marks end of tag
            b'\x01' => {
                if i == 0 {
                    return Err(DeserializeErrorKindInternal::Error(
                        SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                    ));
                } else {
                    // SAFETY: Check for valid ASCII values just above
                    return Ok((&bytes[i + 1..], unsafe {
                        FixStr::from_ascii_unchecked(&bytes[..i])
                    }));
                }
            }
            _ => {}
        }
    }

    Err(DeserializeErrorKindInternal::Incomplete)
}

fn deserialize_tag_num(bytes: &[u8]) -> Result<(&[u8], TagNum), DeserializeErrorKindInternal> {
    if matches!(bytes, [b'0' | b'=', ..]) {
        return Err(DeserializeErrorKindInternal::Error(
            SessionRejectReasonBase::InvalidTagNumber,
        ));
    }

    let mut value: TagNum = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        match byte {
            n @ b'0'..=b'9' => {
                value = value
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(TagNum::from(n - b'0')))
                    .ok_or(DeserializeErrorKindInternal::Error(
                        SessionRejectReasonBase::InvalidTagNumber,
                    ))?;
            }
            b'=' => return Ok((&bytes[i + 1..], value)),
            _ => {
                return Err(DeserializeErrorKindInternal::Error(
                    SessionRejectReasonBase::InvalidTagNumber,
                ));
            }
        }
    }
    Err(DeserializeErrorKindInternal::Incomplete)
}

fn deserialize_length(bytes: &[u8]) -> Result<(&[u8], Length), DeserializeErrorKindInternal> {
    let mut value: Length = 0;
    for (i, b) in bytes.iter().enumerate() {
        match b {
            n @ b'0'..=b'9' => {
                value = value
                    .checked_mul(10)
                    .and_then(|v| v.checked_add(Length::from(n - b'0')))
                    .ok_or(DeserializeErrorKindInternal::Error(
                        SessionRejectReasonBase::ValueIsIncorrect,
                    ))?;
            }
            b'\x01' => {
                if i == 0 {
                    return Err(DeserializeErrorKindInternal::Error(
                        SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                    ));
                } else if value == 0 {
                    return Err(DeserializeErrorKindInternal::Error(
                        SessionRejectReasonBase::ValueIsIncorrect,
                    ));
                } else {
                    return Ok((&bytes[i + 1..], value));
                }
            }
            _ => {
                return Err(DeserializeErrorKindInternal::Error(
                    SessionRejectReasonBase::IncorrectDataFormatForValue,
                ));
            }
        }
    }

    Err(DeserializeErrorKindInternal::Incomplete)
}

/// One structurally valid FIX message framed out of a byte stream by
/// [`raw_message`], borrowing from that stream - no bytes are copied.
///
/// Framing proves only that BeginString(8), BodyLength(9) and CheckSum(10)
/// are present and consistent. The body is still unparsed.
#[derive(Debug)]
pub struct RawMessage<'a> {
    /// BeginString(8) value, e.g. `FIXT.1.1`.
    pub begin_string: &'a FixStr,
    /// Everything between BodyLength(9) and CheckSum(10), the length that
    /// tag 9 declared.
    pub body: &'a [u8],
    /// CheckSum(10) value, already verified against the framed bytes.
    pub checksum: u8,
}

/// Why [`raw_message`] could not frame a message.
///
/// The split tells a caller reading from a socket what to do with its buffer;
/// see [`raw_message`] for how it bounds that buffer.
#[derive(Debug, thiserror::Error)]
pub enum RawMessageError {
    /// A well-formed prefix that stops short. Keep the bytes and read more.
    #[error("Incomplete")]
    Incomplete,
    /// The bytes are not a message and no further input can make them one.
    /// Drop them and resynchronize.
    #[error("Garbled")]
    Garbled,
    /// Framing held, but CheckSum(10) disagrees with the bytes it covers.
    /// The frame is complete and its extent is known: skip `frame_len`
    /// bytes and resume parsing right behind it - no need to scan for the
    /// next message start.
    #[error("Invalid checksum")]
    InvalidChecksum {
        /// Length of the whole rejected frame, `BeginString(8)` through the
        /// SOH after `CheckSum(10)`.
        frame_len: usize,
    },
}

impl From<DeserializeErrorKindInternal> for RawMessageError {
    fn from(d: DeserializeErrorKindInternal) -> RawMessageError {
        match d {
            DeserializeErrorKindInternal::Incomplete => RawMessageError::Incomplete,
            DeserializeErrorKindInternal::Error(_) => RawMessageError::Garbled,
        }
    }
}

/// Frame one message out of `bytes`, returning the unconsumed remainder
/// alongside it. Zero-copy: the [`RawMessage`] borrows from `bytes`.
///
/// The error tells the caller what to do with its buffer, and the
/// distinction is load-bearing for anything reading from a socket:
///
/// - [`Incomplete`] - a well-formed prefix, keep the bytes and read more.
/// - [`Garbled`] - the bytes are not a message and never will be; drop
///   them and resynchronize.
/// - [`InvalidChecksum`] - a complete frame whose `CheckSum(10)` does not
///   match; its length is known, so skip exactly that many bytes.
///
/// That split is what bounds the caller's buffer. `BodyLength<9>` is parsed
/// into a [`Length`], so a value beyond what that type holds is *out of
/// range* rather than merely unsatisfied, and comes back as [`Garbled`] -
/// not [`Incomplete`] - as soon as the length field itself has arrived,
/// long before a body of that size could be buffered. The two fields
/// before it are bounded the same way: a `BeginString<8>` value with no SOH
/// within [`Version::MAX_BEGIN_STRING_LEN`] bytes is [`Garbled`], and so is
/// a `BodyLength<9>` with more digits than a [`Length`] holds. A caller
/// that keeps calling this before each read therefore never holds more
/// than one message's worth of bytes, as [`Length`] bounds it - and
/// [`frame_len`] lets it stop at a tighter limit of its own.
///
/// [`Incomplete`]: RawMessageError::Incomplete
/// [`Garbled`]: RawMessageError::Garbled
/// [`InvalidChecksum`]: RawMessageError::InvalidChecksum
/// [`Length`]: crate::basic_types::Length
//
// Widening Length would silently turn a hostile `9=99999999` into an
// unbounded read.
pub fn raw_message(bytes: &[u8]) -> Result<(&[u8], RawMessage<'_>), RawMessageError> {
    let orig_bytes = bytes;

    let (bytes, begin_string, body_length) = frame_prefix(bytes)?;

    const CHECKSUM_LEN: usize = 4;
    if bytes.len() < body_length + CHECKSUM_LEN {
        return Err(RawMessageError::Incomplete);
    }

    let body = &bytes[..body_length];
    let bytes = &bytes[body_length..];

    let calculated_checksum = orig_bytes[0..orig_bytes.len() - bytes.len()]
        .iter()
        .fold(0, |acc: u8, x| acc.wrapping_add(*x));

    let bytes = deserialize_tag(bytes, b"10=")?;
    let (bytes, checksum) = deserialize_checksum(bytes)?;
    if u16::from(calculated_checksum) != checksum {
        return Err(RawMessageError::InvalidChecksum {
            frame_len: orig_bytes.len() - bytes.len(),
        });
    }
    Ok((
        bytes,
        RawMessage {
            begin_string,
            body,
            checksum: calculated_checksum,
        },
    ))
}

/// Parses the framing prefix - `BeginString(8)` and `BodyLength(9)` - and
/// returns the bytes after it, the BeginString and the declared body length.
fn frame_prefix(bytes: &[u8]) -> Result<(&[u8], &FixStr, usize), RawMessageError> {
    let bytes = deserialize_tag(bytes, b"8=")?;
    // The value scan stops at SOH, so without one it would stay `Incomplete`
    // for as long as printable bytes keep coming - an unbounded read. No
    // known version's BeginString is longer than `MAX_BEGIN_STRING_LEN`, so
    // once that many bytes are in without a SOH the prefix is not a frame.
    let (bytes, begin_string) = match deserialize_str(bytes) {
        Err(DeserializeErrorKindInternal::Incomplete)
            if bytes.len() > Version::MAX_BEGIN_STRING_LEN =>
        {
            return Err(RawMessageError::Garbled);
        }
        result => result?,
    };
    let bytes = deserialize_tag(bytes, b"9=")?;
    let (bytes, body_length) = deserialize_length(bytes)?;
    Ok((bytes, begin_string, usize::from(body_length)))
}

/// Length of the `CheckSum(10)` trailer: `10=`, three digits, SOH.
const TRAILER_LEN: usize = 7;

/// Total length of the frame starting at `bytes[0]`, known as soon as its
/// `BeginString(8)` and `BodyLength(9)` have arrived: the two framing
/// fields, `BodyLength(9)` bytes of body and the `CheckSum(10)` trailer.
///
/// A reader that must not buffer more than a limit asks this before
/// [`raw_message`]: the verdict comes from the length field alone, long
/// before a body of that size could arrive. Errors are those of
/// [`raw_message`] on the same bytes - [`Incomplete`] while the framing
/// fields themselves are still arriving, [`Garbled`] when they are
/// malformed. Whether the body and trailer are present, or the checksum
/// holds, is not judged here.
///
/// [`Incomplete`]: RawMessageError::Incomplete
/// [`Garbled`]: RawMessageError::Garbled
pub fn frame_len(bytes: &[u8]) -> Result<usize, RawMessageError> {
    let (rest, _, body_length) = frame_prefix(bytes)?;
    Ok(bytes.len() - rest.len() + body_length + TRAILER_LEN)
}

/// An independent, borrowed cursor over field tags and values.
///
/// At a field boundary, read a tag with [`next_tag`](Self::next_tag), then
/// consume its value with the appropriate read method. Value reads require
/// the cursor to be at the start of a value. The caller determines each
/// field's encoding; the cursor does not detect calls from mid-value.
/// Copies advance independently and never consume the original deserializer.
/// A read returns `None` when input is exhausted, malformed, or truncated;
/// stop scanning when that happens.
#[derive(Debug, Clone, Copy)]
pub struct FieldCursor<'de> {
    buf: &'de [u8],
    tmp_tag: Option<TagNum>,
}

impl<'de> FieldCursor<'de> {
    /// Read the next tag, including any tag pushed back before this cursor
    /// was created. Call only at a field boundary, after consuming the
    /// preceding value. Returns `None` at EOF or for malformed tag syntax.
    pub fn next_tag(&mut self) -> Option<TagNum> {
        if let Some(tag) = self.tmp_tag.take() {
            return Some(tag);
        }
        let (rest, tag) = deserialize_tag_num(self.buf).ok()?;
        self.buf = rest;
        Some(tag)
    }

    /// Read bytes up to SOH without validating their contents. Returns `None`
    /// if the delimiter is absent; an empty delimited value is valid here.
    pub fn read_delimited(&mut self) -> Option<&'de [u8]> {
        let end = memchr(b'\x01', self.buf)?;
        let value = &self.buf[..end];
        self.buf = &self.buf[end + 1..];
        Some(value)
    }

    /// Read a positive `Length` and its SOH delimiter. Returns `None` for
    /// zero, overflow, malformed contents, or a missing delimiter.
    pub fn read_length(&mut self) -> Option<Length> {
        let (rest, length) = deserialize_length(self.buf).ok()?;
        self.buf = rest;
        Some(length)
    }

    /// Read exactly `len` bytes and their following SOH without interpreting
    /// the data. Returns `None` if the data or delimiter is missing or the
    /// byte after the data is not SOH.
    pub fn read_data(&mut self, len: Length) -> Option<&'de [u8]> {
        let len = usize::from(len);
        let rest = self.buf.get(len..)?.strip_prefix(b"\x01")?;
        let value = &self.buf[..len];
        self.buf = rest;
        Some(value)
    }
}

/// Reads typed FIX values out of a framed [`RawMessage`], field by field.
///
/// A cursor walks the body: [`deserialize_tag_num`](Self::deserialize_tag_num)
/// yields the next tag, and the matching `deserialize_*` call consumes that
/// tag's value together with its SOH. String-valued reads borrow from the
/// original bytes, so parsing a message copies nothing that is not owned.
///
/// Generated code drives this in three phases - declare an `Option` per
/// field, loop over tags dispatching to `deserialize_*`, then build the
/// struct - and hands a tag back with [`put_tag`](Self::put_tag) when it
/// belongs to the next message section.
#[derive(Debug)]
pub struct Deserializer<'de> {
    raw_message: RawMessage<'de>,
    buf: &'de [u8],
    msg_type: Option<ops::Range<usize>>,
    seq_num: Option<SeqNum>,
    current_tag: Option<TagNum>,
    // Used to put tag back to deserializer, when switching to deserialization
    // another message section.
    tmp_tag: Option<TagNum>,
}

impl<'de> Deserializer<'de> {
    /// Start reading `raw_message`'s body from its first tag.
    pub fn from_raw_message(raw_message: RawMessage<'de>) -> Deserializer<'de> {
        let buf = raw_message.body;
        Deserializer {
            raw_message,
            buf,
            msg_type: None,
            seq_num: None,
            current_tag: None,
            tmp_tag: None,
        }
    }

    /// BeginString(8), as an owned copy. Consumed by the framing, so it is
    /// read from here rather than from the tag stream.
    pub fn begin_string(&self) -> FixString {
        self.raw_message.begin_string.to_owned()
    }

    /// BodyLength(9). Consumed by the framing, so it is read from here rather
    /// than from the tag stream.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "`raw_message` cuts the body to a `Length`-typed BodyLength(9), so it never exceeds `Length::MAX`"
    )]
    pub fn body_length(&self) -> Length {
        self.raw_message.body.len() as Length
    }

    /// CheckSum(10), zero-padded to three digits. Consumed by the framing, so
    /// it is read from here rather than from the tag stream.
    pub fn check_sum(&self) -> FixString {
        FixString::from_ascii_lossy(format!("{:03}", self.raw_message.checksum).into_bytes())
    }

    /// Record MsgSeqNum(34) so a later [`reject`](Self::reject) can quote it.
    ///
    /// Call once, right after reading tag 34; a second call is a bug and trips
    /// a debug assertion. Without it a reject falls back to scanning the body
    /// for `34=`, which a binary field can defeat.
    pub fn set_seq_num(&mut self, seq_num: SeqNum) {
        debug_assert!(self.seq_num.is_none());

        self.seq_num = Some(seq_num);
    }

    // This may fail when RawData or XmlData fields (or other binary fields)
    // are located before MsgSeqNum and has value `34=` inside
    fn try_find_msg_seq_num(&mut self) -> Result<SeqNum, DeserializeErrorKind> {
        static FINDER: LazyLock<memmem::Finder<'static>> =
            LazyLock::new(|| memmem::Finder::new(b"34="));

        let start_index = FINDER
            .find(self.buf)
            .ok_or(DeserializeErrorKind::Logout(LogoutReason::MsgSeqNumMissing))?;
        let saved_buf = self.buf;
        self.buf = &self.buf[start_index + FINDER.needle().len()..];

        // Error diagnostics may still need to inspect the original input,
        // including a pushed-back tag whose value starts at saved_buf.
        let result = self.deserialize_seq_num();
        self.buf = saved_buf;
        result
    }

    /// Build a [`DeserializeErrorKind::Reject`] blaming `tag` for `reason`,
    /// quoting the MsgSeqNum and MsgType read so far.
    ///
    /// Returns [`DeserializeErrorKind::Logout`] instead when MsgSeqNum(34) was
    /// neither recorded nor recoverable - a message without tag 34 is a logout
    /// offence, not a reject (FIX Session Layer §4.5.3).
    pub fn reject(
        &mut self,
        tag: Option<TagNum>,
        reason: SessionRejectReasonBase,
    ) -> DeserializeErrorKind {
        let seq_num = if let Some(seq_num) = self.seq_num {
            seq_num
        } else {
            match self.try_find_msg_seq_num() {
                Ok(seq_num) => seq_num,
                Err(err) => return err,
            }
        };

        DeserializeErrorKind::Reject {
            msg_type: self.msg_type.clone().map(|msg_type| {
                FixString::from_ascii_lossy(self.raw_message.body[msg_type].to_vec())
            }),
            seq_num,
            tag,
            reason: reason.into(),
        }
    }

    /// Build a `RepeatingGroupFieldsOutOfOrder` reject, blaming whichever tag
    /// the group's declared order says is misplaced.
    ///
    /// `expected_tags` is the group's field order from the dictionary,
    /// `processed_tags` those already seen in this group instance, and
    /// `current_tag` the one that triggered the check. When an earlier
    /// processed tag should have come after `current_tag`, that tag is quoted
    /// as `RefTagID(371)`; otherwise `current_tag` is.
    pub fn repeating_group_fields_out_of_order(
        &mut self,
        expected_tags: &[u16],
        processed_tags: &[u16],
        current_tag: u16,
    ) -> DeserializeErrorKind {
        let mut current_tag_found = false;
        'outer: for processed_tag in processed_tags {
            for expected_tag in expected_tags {
                if expected_tag == processed_tag {
                    if current_tag_found {
                        return self.reject(
                            Some(*processed_tag),
                            SessionRejectReasonBase::RepeatingGroupFieldsOutOfOrder,
                        );
                    } else {
                        continue 'outer;
                    }
                } else if *expected_tag == current_tag {
                    current_tag_found = true;
                }
            }
        }
        // No earlier processed tag is misplaced relative to `current_tag`
        // (or `current_tag` is not part of this group at all) - blame the
        // tag that triggered the check.
        self.reject(
            Some(current_tag),
            SessionRejectReasonBase::RepeatingGroupFieldsOutOfOrder,
        )
    }

    /// Push `tag` back so the next
    /// [`deserialize_tag_num`](Self::deserialize_tag_num) returns it again.
    ///
    /// One tag of lookahead, used when a section's parser reads a tag that
    /// belongs to the next section - a trailer tag surfacing while the body is
    /// still being read, say. A second push before the tag is taken overwrites
    /// the first.
    pub fn put_tag(&mut self, tag: TagNum) {
        self.tmp_tag = Some(tag);
    }

    /// Copy the current read position, including any pushed-back tag, into
    /// an independent cursor. Creating or advancing it leaves this
    /// deserializer unchanged. If a tag was already consumed without being
    /// pushed back, the cursor starts at that tag's value.
    pub fn field_cursor(&self) -> FieldCursor<'de> {
        FieldCursor {
            buf: self.buf,
            tmp_tag: self.tmp_tag,
        }
    }

    // Build a Reject for a malformed field value, skipping the remainder of
    // the current field first so the fallback MsgSeqNum scan inside `reject`
    // cannot match bytes of the malformed value itself.
    fn reject_value(&mut self, reason: SessionRejectReasonBase) -> DeserializeErrorKind {
        match memchr(b'\x01', self.buf) {
            Some(i) => self.buf = &self.buf[i + 1..],
            None => self.buf = &[],
        }
        self.reject(self.current_tag, reason)
    }

    // Map a value-parser error: exhausted input is a garbled message, a
    // format violation is a Reject (built after skipping the field).
    fn garbled_or_reject_value(
        &mut self,
        error: DeserializeErrorKindInternal,
    ) -> DeserializeErrorKind {
        match error {
            DeserializeErrorKindInternal::Incomplete => {
                DeserializeErrorKind::Garbled(GarbledReason::IncompleteMessageData)
            }
            DeserializeErrorKindInternal::Error(reason) => self.reject_value(reason),
        }
    }

    // Consume the SOH terminating a just-parsed value whose unconsumed tail
    // is `rest`, advancing the buffer past it.
    fn finish_value<T>(&mut self, value: T, rest: &'de [u8]) -> Result<T, DeserializeErrorKind> {
        match rest {
            [b'\x01', tail @ ..] => {
                self.buf = tail;
                Ok(value)
            }
            // Buffer ended before the terminating SOH
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            // Value bytes not followed by SOH
            _ => Err(self.reject_value(SessionRejectReasonBase::IncorrectDataFormatForValue)),
        }
    }

    /// Resolve a range handed out by
    /// [`deserialize_msg_type`](Self::deserialize_msg_type) back into the
    /// bytes it names, borrowed from the message.
    ///
    /// Only pass ranges this deserializer produced. A range from anywhere else
    /// names bytes this deserializer never checked - a message body may hold
    /// arbitrary bytes inside a `Data` field - and is rejected rather than
    /// trusted.
    ///
    /// # Panics
    ///
    /// If `range` is out of the message body's bounds, or names bytes that are
    /// not printable ASCII. Either means the range did not come from here.
    pub fn range_to_fixstr(&self, range: ops::Range<usize>) -> &FixStr {
        // A range from `deserialize_msg_type` cannot fail this check:
        // `deserialize_str` already rejected every byte outside 0x20..=0x7e.
        // Validating anyway costs two comparisons for a 1-2 byte MsgType, and
        // buys the difference between a panic and undefined behavior - the
        // unchecked construction would hand out a `FixStr` breaking its
        // printable-ASCII invariant, on which `as_utf8` skips UTF-8 validation.
        FixStr::from_ascii(&self.raw_message.body[range])
            .expect("range does not name a printable-ASCII value")
    }

    /// Read MsgType(35) and remember it for later rejects.
    ///
    /// Returns the value's range within the message body rather than the
    /// bytes, so the borrow ends here and the deserializer stays mutably
    /// usable; resolve it with
    /// [`range_to_fixstr`](Self::range_to_fixstr) when the bytes are needed.
    pub fn deserialize_msg_type(&mut self) -> Result<ops::Range<usize>, DeserializeErrorKind> {
        let raw_message_pointer = self.raw_message.body.as_ptr();

        let msg_type_range = {
            let Ok(deser_str) = self.deserialize_str() else {
                return Err(self.reject(Some(35), SessionRejectReasonBase::InvalidMsgType));
            };
            let msg_type_pointer = deser_str.as_bytes().as_ptr();
            // SAFETY: `deserialize_str` returns a subslice of `self.buf`,
            // which is always a subslice of `raw_message.body`, so both
            // pointers point into the same allocation.
            let msg_type_start_index =
                unsafe { msg_type_pointer.offset_from_unsigned(raw_message_pointer) };
            let msg_type_len = deser_str.len();
            msg_type_start_index..(msg_type_start_index + msg_type_len)
        };

        self.msg_type = Some(msg_type_range.clone());
        Ok(msg_type_range)
    }

    /// Deserialize sequence of character digits without commas or decimals.
    /// Value must be positive and may not contain leading zeros.
    pub fn deserialize_tag_num(&mut self) -> Result<Option<TagNum>, DeserializeErrorKind> {
        if self.tmp_tag.is_some() {
            return Ok(self.tmp_tag.take());
        }

        if self.buf.is_empty() {
            return Ok(None);
        }

        match deserialize_tag_num(self.buf) {
            Ok((rest, tag)) => {
                self.buf = rest;
                self.current_tag = Some(tag);
                Ok(Some(tag))
            }
            Err(DeserializeErrorKindInternal::Incomplete) => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            Err(DeserializeErrorKindInternal::Error(reason)) => Err(self.reject(None, reason)),
        }
    }

    /// Deserialize sequence of character digits without commas or decimals
    /// and optional sign character (characters `-` and `0` - `9`).
    /// The sign character utilizes one octet (i.e., positive int is `99999`
    /// while negative int is `-99999`).
    ///
    /// Note that int values may contain leading zeros (e.g. `00023` = `23`).
    pub fn deserialize_int(&mut self) -> Result<Int, DeserializeErrorKind> {
        let negative = match self.buf {
            // MSG Garbled
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            [b'-', b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::IncorrectDataFormatForValue,
                ));
            }
            [b'-', buf @ ..] => {
                self.buf = buf;
                true
            }
            _ => false,
        };

        let mut value: Int = 0;
        for (i, &byte) in self.buf.iter().enumerate() {
            match byte {
                n @ b'0'..=b'9' => {
                    value = value
                        .checked_mul(10)
                        .and_then(|v| v.checked_add((n - b'0') as Int))
                        .ok_or_else(|| {
                            self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                        })?;
                }
                b'\x01' => {
                    // SAFETY: i is from iterating self.buf, so i + 1 <= self.buf.len()
                    let (_, rest) = unsafe { self.buf.split_at_unchecked(i + 1) };
                    self.buf = rest;
                    return Ok(if negative { -value } else { value });
                }
                _ => {
                    return Err(self.reject(
                        self.current_tag,
                        SessionRejectReasonBase::IncorrectDataFormatForValue,
                    ));
                }
            }
        }

        Err(DeserializeErrorKind::Garbled(
            GarbledReason::IncompleteMessageData,
        ))
    }

    /// Deserialize sequence of character digits without commas or decimals.
    /// Value must be positive.
    pub fn deserialize_seq_num(&mut self) -> Result<SeqNum, DeserializeErrorKind> {
        match self.buf {
            // No more data, MSG Garbled
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(DeserializeErrorKind::Logout(LogoutReason::MsgSeqNumMissing));
            }
            _ => {}
        }

        let mut value: SeqNum = 0;
        for (i, &byte) in self.buf.iter().enumerate() {
            match byte {
                n @ b'0'..=b'9' => {
                    value = value
                        .checked_mul(10)
                        .and_then(|v| v.checked_add((n - b'0') as SeqNum))
                        .ok_or(DeserializeErrorKind::Logout(LogoutReason::MsgSeqNumMissing))?;
                }
                b'\x01' => {
                    // SAFETY: i is from iterating self.buf, so i + 1 <= self.buf.len()
                    let (_, rest) = unsafe { self.buf.split_at_unchecked(i + 1) };
                    self.buf = rest;
                    // Zero passes through: `EndSeqNo(16)` uses it for "no
                    // upper bound" and other SeqNum-typed fields give it
                    // meanings of their own. `Serializer::serialize_seq_num`
                    // accepts it for the same reason - which zeros are legal
                    // is the session layer's call, not the codec's.
                    return Ok(value);
                }
                _ => return Err(DeserializeErrorKind::Logout(LogoutReason::MsgSeqNumMissing)),
            }
        }

        Err(DeserializeErrorKind::Garbled(
            GarbledReason::IncompleteMessageData,
        ))
    }

    /// Deserialize sequence of character digits without commas or decimals.
    /// Value must be positive.
    pub fn deserialize_num_in_group(&mut self) -> Result<NumInGroup, DeserializeErrorKind> {
        match self.buf {
            // MSG Garbled
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            _ => {}
        }

        let mut value: NumInGroup = 0;
        for (i, &byte) in self.buf.iter().enumerate() {
            match byte {
                n @ b'0'..=b'9' => {
                    value = value
                        .checked_mul(10)
                        .and_then(|v| v.checked_add((n - b'0') as NumInGroup))
                        .ok_or_else(|| {
                            self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                        })?;
                }
                b'\x01' => {
                    if value == 0 {
                        return Err(self
                            .reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect));
                    } else {
                        // SAFETY: i is from iterating self.buf, so i + 1 <= self.buf.len()
                        let (_, rest) = unsafe { self.buf.split_at_unchecked(i + 1) };
                        self.buf = rest;
                        return Ok(value);
                    }
                }
                _ => {
                    return Err(self.reject(
                        self.current_tag,
                        SessionRejectReasonBase::IncorrectDataFormatForValue,
                    ));
                }
            }
        }

        Err(DeserializeErrorKind::Garbled(
            GarbledReason::IncompleteMessageData,
        ))
    }

    /// Deserialize sequence of character digits without commas or decimals
    /// (values 1 to 31).
    pub fn deserialize_day_of_month(&mut self) -> Result<DayOfMonth, DeserializeErrorKind> {
        match self.buf {
            // MSG Garbled
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            [b'0', ..] => {
                return Err(
                    self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                );
            }
            _ => {}
        };

        let mut value: NumInGroup = 0;
        for (i, &byte) in self.buf.iter().enumerate() {
            match byte {
                n @ b'0'..=b'9' => {
                    value = value
                        .checked_mul(10)
                        .and_then(|v| v.checked_add((n - b'0') as NumInGroup))
                        .ok_or_else(|| {
                            self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                        })?;
                }
                b'\x01' => {
                    // SAFETY: i is from iterating self.buf, so i + 1 <= self.buf.len()
                    let (_, rest) = unsafe { self.buf.split_at_unchecked(i + 1) };
                    self.buf = rest;
                    break;
                }
                _ => {
                    return Err(self.reject(
                        self.current_tag,
                        SessionRejectReasonBase::IncorrectDataFormatForValue,
                    ));
                }
            }
        }

        match value {
            1..=31 => Ok(value),
            _ => Err(self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)),
        }
    }

    /// Deserialize sequence of character digits with optional decimal point
    /// and sign character (characters `-`, `0` - `9` and `.`);
    /// the absence of the decimal point within the string will be interpreted
    /// as the float representation of an integer value. Note that float values
    /// may contain leading zeros (e.g. `00023.23` = `23.23`) and may contain
    /// or omit trailing zeros after the decimal point
    /// (e.g. `23.0` = `23.0000` = `23` = `23.`).
    ///
    /// All float fields must accommodate up to fifteen significant digits.
    /// The number of decimal places used should be a factor of business/market
    /// needs and mutual agreement between counterparties.
    pub fn deserialize_float(&mut self) -> Result<Float, DeserializeErrorKind> {
        let (negative, buf) = match self.buf {
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            [b'-', b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::IncorrectDataFormatForValue,
                ));
            }
            [b'-', buf @ ..] => (true, buf),
            _ => (false, self.buf),
        };

        let mut num: i64 = 0;
        let mut scale = None;
        for (i, &byte) in buf.iter().enumerate() {
            match byte {
                n @ b'0'..=b'9' => {
                    num = num
                        .checked_mul(10)
                        .and_then(|v| v.checked_add((n - b'0') as i64))
                        .ok_or_else(|| {
                            self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                        })?;
                    if let Some(scale) = scale.as_mut() {
                        *scale += 1;
                    }
                }
                b'.' => {
                    if scale.is_some() {
                        return Err(self.reject(
                            self.current_tag,
                            SessionRejectReasonBase::IncorrectDataFormatForValue,
                        ));
                    }
                    scale = Some(0);
                }
                b'\x01' => {
                    // SAFETY: i is from iterating buf, so i + 1 <= buf.len()
                    let (_, rest) = unsafe { buf.split_at_unchecked(i + 1) };
                    self.buf = rest;
                    let scale = scale.unwrap_or(0);
                    return Decimal::try_new(if negative { -num } else { num }, scale).map_err(
                        |_| {
                            self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                        },
                    );
                }
                _ => {
                    return Err(self.reject(
                        self.current_tag,
                        SessionRejectReasonBase::IncorrectDataFormatForValue,
                    ));
                }
            }
        }

        Err(DeserializeErrorKind::Garbled(
            GarbledReason::IncompleteMessageData,
        ))
    }

    /// Deserialize a `Qty` - the `Float` grammar under a different name.
    #[inline(always)]
    pub fn deserialize_qty(&mut self) -> Result<Qty, DeserializeErrorKind> {
        self.deserialize_float()
    }

    /// Deserialize a `Price` - the `Float` grammar under a different name.
    #[inline(always)]
    pub fn deserialize_price(&mut self) -> Result<Price, DeserializeErrorKind> {
        self.deserialize_float()
    }

    /// Deserialize a `PriceOffset` - the `Float` grammar under a different
    /// name.
    #[inline(always)]
    pub fn deserialize_price_offset(&mut self) -> Result<PriceOffset, DeserializeErrorKind> {
        self.deserialize_float()
    }

    /// Deserialize an `Amt` - the `Float` grammar under a different name.
    #[inline(always)]
    pub fn deserialize_amt(&mut self) -> Result<Amt, DeserializeErrorKind> {
        self.deserialize_float()
    }

    /// Deserialize a `Percentage` - the `Float` grammar under a different
    /// name.
    #[inline(always)]
    pub fn deserialize_percentage(&mut self) -> Result<Percentage, DeserializeErrorKind> {
        self.deserialize_float()
    }

    /// Deserialize a single-character boolean: `Y` for true, `N` for false.
    pub fn deserialize_boolean(&mut self) -> Result<Boolean, DeserializeErrorKind> {
        match self.buf {
            // Empty or missing separator at the end
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'Y'] | [b'N'] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            [b'Y', b'\x01', buf @ ..] => {
                self.buf = buf;
                Ok(true)
            }
            [b'N', b'\x01', buf @ ..] => {
                self.buf = buf;
                Ok(false)
            }
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize any ASCII character except control characters.
    pub fn deserialize_char(&mut self) -> Result<Char, DeserializeErrorKind> {
        match self.buf {
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            // ASCII control characters range (including DEL) + unused range
            [0x00..=0x1f | 0x7f..=0xff, ..] => {
                Err(self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect))
            }
            [n, b'\x01', buf @ ..] => {
                self.buf = buf;
                Ok(*n)
            }
            // Missing separator at the end
            [_, byte] if *byte != b'\x01' => Err(DeserializeErrorKind::Garbled(
                GarbledReason::MessageNotWellFormed,
            )),
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize string containing one or more space-delimited single
    /// character values, e.g. `2 A F`.
    pub fn deserialize_multiple_char_value(
        &mut self,
    ) -> Result<MultipleCharValue, DeserializeErrorKind> {
        match self.buf {
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            _ => {}
        }

        let i = memchr(b'\x01', self.buf).ok_or(DeserializeErrorKind::Garbled(
            GarbledReason::IncompleteMessageData,
        ))?;

        // SAFETY: i is from memchr on self.buf, so i < self.buf.len(),
        // thus i + 1 <= self.buf.len()
        let (data, rest) = unsafe { self.buf.split_at_unchecked(i) };
        // SAFETY: rest is self.buf[i..] and i < self.buf.len(), so rest still
        // holds the separator memchr found - rest.len() >= 1
        let (_, rest) = unsafe { rest.split_at_unchecked(1) };
        self.buf = rest;
        let mut result = MultipleCharValue::with_capacity(data.len() / 2 + 1);
        for chunk in data.chunks(2) {
            match chunk {
                [b' '] | [b' ', _] => {
                    return Err(self.reject(
                        self.current_tag,
                        SessionRejectReasonBase::IncorrectDataFormatForValue,
                    ));
                }
                // Latin-1 controll characters ranges
                // [0x00..=0x1f] | [0x80..=0x9f] | [0x00..=0x1f, _] | [0x80..=0x9f, _] => {

                // ASCII controll character range + unused range. The two-byte
                // arms are what every character but the last one hits - a
                // chunk is only one byte long when `data` has an odd length.
                [0x00..=0x1f] | [0x7f..=0xff] | [0x00..=0x1f, _] | [0x7f..=0xff, _] => {
                    return Err(
                        self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                    );
                }
                [n] | [n, b' '] => result.push(*n),
                _ => {
                    return Err(self.reject(
                        self.current_tag,
                        SessionRejectReasonBase::IncorrectDataFormatForValue,
                    ));
                }
            }
        }
        Ok(result)
    }

    /// Deserialize alphanumeric free-format strings can include any character
    /// except control characters.
    pub fn deserialize_str(&mut self) -> Result<&'de FixStr, DeserializeErrorKind> {
        match deserialize_str(self.buf) {
            Ok((leftover, fix_str)) => {
                self.buf = leftover;
                Ok(fix_str)
            }
            Err(DeserializeErrorKindInternal::Incomplete) => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            Err(DeserializeErrorKindInternal::Error(reason)) => {
                Err(self.reject(self.current_tag, reason))
            }
        }
    }

    /// Deserialize alphanumeric free-format strings can include any character
    /// except control characters.
    #[inline(always)]
    pub fn deserialize_string(&mut self) -> Result<FixString, DeserializeErrorKind> {
        self.deserialize_str().map(FixString::from)
    }

    /// Deserialize string containing one or more space-delimited multiple
    /// character values, e.g. `AV AN A`.
    pub fn deserialize_multiple_string_value(
        &mut self,
    ) -> Result<MultipleStringValue, DeserializeErrorKind> {
        match self.buf {
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            _ => {}
        }

        let i = memchr(b'\x01', self.buf).ok_or(DeserializeErrorKind::Garbled(
            GarbledReason::IncompleteMessageData,
        ))?;

        // SAFETY: i is from memchr on self.buf, so i < self.buf.len(),
        // thus i + 1 <= self.buf.len()
        let (data, rest) = unsafe { self.buf.split_at_unchecked(i) };
        // SAFETY: rest is self.buf[i..] and i < self.buf.len(), so rest still
        // holds the separator memchr found - rest.len() >= 1
        let (_, rest) = unsafe { rest.split_at_unchecked(1) };
        self.buf = rest;
        const DEFAULT_CAPACITY: usize = 4;
        let mut result = MultipleStringValue::with_capacity(DEFAULT_CAPACITY);
        for part in data.split(|p| *p == b' ') {
            let mut sub_result = Vec::with_capacity(part.len());
            for byte in part {
                match byte {
                    // ASCII control characters range (including DEL) + unused range
                    0x00..=0x1f | 0x7f..=0xff => {
                        return Err(self
                            .reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect));
                    }
                    n => sub_result.push(*n),
                }
            }
            // SAFETY: string validity checked above
            result.push(unsafe { FixString::from_ascii_unchecked(sub_result) });
        }
        Ok(result)
    }

    /// Deserialize ISO 3166-1:2013 Codes for the representation of names of
    /// countries and their subdivision (2-character code).
    pub fn deserialize_country(&mut self) -> Result<Country, DeserializeErrorKind> {
        match self.buf {
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            [_, b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
            bytes @ [_, _, b'\x01', buf @ ..] => {
                self.buf = buf;
                Country::from_bytes(&bytes[0..2]).ok_or_else(|| {
                    self.reject(
                        self.current_tag,
                        SessionRejectReasonBase::IncorrectDataFormatForValue,
                    )
                })
            }
            // TODO: add the same for [a, b] and [a] cases
            // TODO: and do it in every deserialize_* function without loop
            // TODO: or maybe better just check if len < expected message size
            &[a, b, c] if a != b'\x01' && b != b'\x01' && c != b'\x01' => Err(
                DeserializeErrorKind::Garbled(GarbledReason::MessageNotWellFormed),
            ),
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize ISO 4217:2015 Codes for the representation of currencies
    /// and funds (3-character code).
    pub fn deserialize_currency(&mut self) -> Result<Currency, DeserializeErrorKind> {
        match self.buf {
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            bytes @ [_, _, _, b'\x01', buf @ ..] => {
                self.buf = buf;
                Currency::from_bytes(&bytes[0..3]).ok_or_else(|| {
                    self.reject(
                        self.current_tag,
                        SessionRejectReasonBase::IncorrectDataFormatForValue,
                    )
                })
            }
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize ISO 10383:2012 Securities and related financial
    /// instruments - Codes for exchanges and market identification (MIC)
    /// (4-character code).
    pub fn deserialize_exchange(&mut self) -> Result<Exchange, DeserializeErrorKind> {
        match self.buf {
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            [a, b, c, d, b'\x01', buf @ ..] => {
                let exchange = Exchange::from_bytes([*a, *b, *c, *d]).map_err(|_| {
                    self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                })?;
                self.buf = buf;
                Ok(exchange)
            }
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize string representing month of a year.
    /// An optional day of the month can be appended or an optional week code.
    ///
    /// # Valid formats:
    /// - `YYYYMM`
    /// - `YYYYMMDD`
    /// - `YYYYMMWW`
    ///
    /// # Valid values:
    /// - YYYY = 0000-9999
    /// - MM = 01-12
    /// - DD = 01-31
    /// - WW = w1, w2, w3, w4, w5
    ///
    /// The format is not enforced: the value is accepted as a plain string,
    /// and format conformance is left to the application.
    #[inline(always)]
    pub fn deserialize_month_year(&mut self) -> Result<MonthYear, DeserializeErrorKind> {
        self.deserialize_string()
    }

    /// Deserialize ISO 639-1:2002 Codes for the representation of names
    /// of languages (2-character code).
    pub fn deserialize_language(&mut self) -> Result<Language, DeserializeErrorKind> {
        match self.buf {
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            [a, b, b'\x01', buf @ ..] => {
                let language = Language::from_bytes(&[*a, *b]).ok_or_else(|| {
                    self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                })?;
                self.buf = buf;
                Ok(language)
            }
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize string representing time/date combination represented
    /// in UTC (Universal Time Coordinated) in either YYYYMMDD-HH:MM:SS
    /// (whole seconds) or YYYYMMDD-HH:MM:SS.sss* format, colons, dash,
    /// and period required.
    ///
    /// # Valid values:
    /// - YYYY = 0000-9999,
    /// - MM = 01-12,
    /// - DD = 01-31,
    /// - HH = 00-23,
    /// - MM = 00-59,
    /// - SS = 00-60 (60 only if UTC leap second),
    /// - sss* fractions of seconds. The fractions of seconds may be empty when
    ///   no fractions of seconds are conveyed (in such a case the period
    ///   is not conveyed), it may include 3 digits to convey
    ///   milliseconds, 6 digits to convey microseconds, 9 digits
    ///   to convey nanoseconds, 12 digits to convey picoseconds
    ///   (truncated to nanosecond resolution);
    pub fn deserialize_utc_timestamp(&mut self) -> Result<UtcTimestamp, DeserializeErrorKind> {
        match self.buf {
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            _ => {}
        }

        match parse_utc_timestamp(self.buf) {
            Ok((timestamp, rest)) => self.finish_value(timestamp, rest),
            Err(error) => Err(self.garbled_or_reject_value(error)),
        }
    }

    /// Deserialize string representing time-only represented in UTC
    /// (Universal Time Coordinated) in either HH:MM:SS (whole seconds)
    /// or HH:MM:SS.sss* (milliseconds) format, colons, and period required.
    ///
    /// This special-purpose field is paired with UTCDateOnly to form a proper
    /// UTCTimestamp for bandwidth-sensitive messages.
    ///
    /// # Valid values:
    /// - HH = 00-23,
    /// - MM = 00-59,
    /// - SS = 00-60 (60 only if UTC leap second),
    /// - sss* fractions of seconds. The fractions of seconds may be empty when
    ///   no fractions of seconds are conveyed (in such a case the period
    ///   is not conveyed), it may include 3 digits to convey
    ///   milliseconds, 6 digits to convey microseconds, 9 digits
    ///   to convey nanoseconds, 12 digits to convey picoseconds
    ///   (truncated to nanosecond resolution);
    pub fn deserialize_utc_time_only(&mut self) -> Result<UtcTimeOnly, DeserializeErrorKind> {
        match self.buf {
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            _ => {}
        }

        match parse_utc_time_only(self.buf) {
            Ok((time, rest)) => self.finish_value(time, rest),
            Err(error) => Err(self.garbled_or_reject_value(error)),
        }
    }

    /// Deserialize date represented in UTC (Universal Time Coordinated)
    /// in YYYYMMDD format.
    ///
    /// # Valid values:
    /// - YYYY = 0000-9999,
    /// - MM = 01-12,
    /// - DD = 01-31.
    pub fn deserialize_utc_date_only(&mut self) -> Result<UtcDateOnly, DeserializeErrorKind> {
        match self.buf {
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            // Missing separator at the end
            [_] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [
                // Year
                y3 @ b'0'..=b'9',
                y2 @ b'0'..=b'9',
                y1 @ b'0'..=b'9',
                y0 @ b'0'..=b'9',
                // Month
                m1 @ b'0'..=b'1',
                m0 @ b'0'..=b'9',
                // Day
                d1 @ b'0'..=b'3',
                d0 @ b'0'..=b'9',
                // Separator
                b'\x01',
                rest @ ..,
            ] => {
                let year = (y3 - b'0') as u16 * 1000
                    + (y2 - b'0') as u16 * 100
                    + (y1 - b'0') as u16 * 10
                    + (y0 - b'0') as u16;
                let month = (m1 - b'0') * 10 + (m0 - b'0');
                let day = (d1 - b'0') * 10 + (d0 - b'0');
                self.buf = rest;
                UtcDateOnly::from_ymd_opt(year.into(), month.into(), day.into()).ok_or_else(|| {
                    self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                })
            }
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize time local to a market center. Used where offset to UTC
    /// varies throughout the year and the defining market center is identified
    /// in a corresponding field.
    ///
    /// Format is HH:MM:SS where:
    /// - HH = 00-23 hours,
    /// - MM = 00-59 minutes,
    /// - SS = 00-59 seconds.
    ///
    /// In general only the hour token is non-zero.
    pub fn deserialize_local_mkt_time(&mut self) -> Result<LocalMktTime, DeserializeErrorKind> {
        match self.buf {
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            // Missing separator at the end
            [_] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),

            [
                // Hour
                h1 @ b'0'..=b'2',
                h0 @ b'0'..=b'9',
                b':',
                // Minute
                m1 @ b'0'..=b'5',
                m0 @ b'0'..=b'9',
                b':',
                // Second
                s1 @ b'0'..=b'5',
                s0 @ b'0'..=b'9',
                b'\x01',
                rest @ ..,
            ] => {
                let hour = (h1 - b'0') as u32 * 10 + (h0 - b'0') as u32;
                let minute = (m1 - b'0') as u32 * 10 + (m0 - b'0') as u32;
                let second = (s1 - b'0') as u32 * 10 + (s0 - b'0') as u32;
                self.buf = rest;
                LocalMktTime::from_hms_opt(hour, minute, second).ok_or_else(|| {
                    self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                })
            }
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize date of local market (as opposed to UTC) in YYYYMMDD
    /// format.
    ///
    /// # Valid values:
    /// - YYYY = 0000-9999,
    /// - MM = 01-12,
    /// - DD = 01-31.
    pub fn deserialize_local_mkt_date(&mut self) -> Result<LocalMktDate, DeserializeErrorKind> {
        match self.buf {
            [] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [b'\x01', ..] => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            )),
            // Missing separator at the end
            [_] => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            [
                // Year
                y3 @ b'0'..=b'9',
                y2 @ b'0'..=b'9',
                y1 @ b'0'..=b'9',
                y0 @ b'0'..=b'9',
                // Month
                m1 @ b'0'..=b'1',
                m0 @ b'0'..=b'9',
                // Day
                d1 @ b'0'..=b'3',
                d0 @ b'0'..=b'9',
                // Separator
                b'\x01',
                rest @ ..,
            ] => {
                let year = (y3 - b'0') as u16 * 1000
                    + (y2 - b'0') as u16 * 100
                    + (y1 - b'0') as u16 * 10
                    + (y0 - b'0') as u16;
                let month = (m1 - b'0') * 10 + (m0 - b'0');
                let day = (d1 - b'0') * 10 + (d0 - b'0');
                self.buf = rest;
                LocalMktDate::from_ymd_opt(year.into(), month.into(), day.into()).ok_or_else(|| {
                    self.reject(self.current_tag, SessionRejectReasonBase::ValueIsIncorrect)
                })
            }
            _ => Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::IncorrectDataFormatForValue,
            )),
        }
    }

    /// Deserialize string representing a time/date combination representing
    /// local time with an offset to UTC to allow identification of local time
    /// and time zone offset of that time.
    ///
    /// The representation is based on ISO 8601.
    ///
    /// Format is `YYYYMMDD-HH:MM[:SS][.sss*][Z | [ + | - hh[:mm]]]` where:
    /// - YYYY = 0000 to 9999,
    /// - MM = 01-12,
    /// - DD = 01-31,
    /// - HH = 00-23 hours,
    /// - MM = 00-59 minutes,
    /// - SS = 00-59 seconds, optional on input (the spec's own examples omit
    ///   them) and taken as `00` when absent,
    /// - hh = 01-12 offset hours,
    /// - mm = 00-59 offset minutes,
    /// - sss* fractions of seconds. The fractions of seconds may be empty when
    ///   no fractions of seconds are conveyed (in such a case the period
    ///   is not conveyed), it may include 3 digits to convey
    ///   milliseconds, 6 digits to convey microseconds, 9 digits
    ///   to convey nanoseconds, 12 digits to convey picoseconds
    ///   (truncated to nanosecond resolution);
    pub fn deserialize_tz_timestamp(&mut self) -> Result<TzTimestamp, DeserializeErrorKind> {
        match self.buf {
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            _ => {}
        }

        match parse_tz_timestamp(self.buf) {
            Ok((timestamp, rest)) => self.finish_value(timestamp, rest),
            Err(error) => Err(self.garbled_or_reject_value(error)),
        }
    }

    /// Deserialize time of day with timezone. Time represented based on
    /// ISO 8601. This is the time with a UTC offset to allow identification of
    /// local time and time zone of that time.
    ///
    /// Format is `HH:MM[:SS][Z | [ + | - hh[:mm]]]` where:
    /// - HH = 00-23 hours,
    /// - MM = 00-59 minutes,
    /// - SS = 00-59 seconds,
    /// - hh = 01-12 offset hours,
    /// - mm = 00-59 offset minutes.
    pub fn deserialize_tz_timeonly(&mut self) -> Result<TzTimeOnly, DeserializeErrorKind> {
        match self.buf {
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            _ => {}
        }

        match parse_tz_time_only(self.buf) {
            Ok((time, rest)) => self.finish_value(time, rest),
            Err(error) => Err(self.garbled_or_reject_value(error)),
        }
    }

    /// Deserialize sequence of character digits without commas or decimals.
    /// Value must be positive. Fields of datatype Length are referred to as
    /// Length fields.
    ///
    /// The Length field must be associated with a field of datatype data.
    ///
    /// The Length field must specify the number of octets of the value
    /// contained in the associated data field up to but not including
    /// the terminating `<SOH>`.
    pub fn deserialize_length(&mut self) -> Result<Length, DeserializeErrorKind> {
        match deserialize_length(self.buf) {
            Ok((leftover, len)) => {
                self.buf = leftover;
                Ok(len)
            }
            Err(DeserializeErrorKindInternal::Incomplete) => Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            )),
            Err(DeserializeErrorKindInternal::Error(reject)) => {
                Err(self.reject(self.current_tag, reject))
            }
        }
    }

    // Advance past an SOH-delimited value without validating its bytes,
    // returning `None` if no terminating SOH is present.
    fn skip_delimited_value(&mut self) -> Option<()> {
        let end = memchr(b'\x01', self.buf)?;
        self.buf = &self.buf[end + 1..];
        Some(())
    }

    fn deserialize_data_bytes(&mut self, len: usize) -> Result<&'de [u8], DeserializeErrorKind> {
        // Data length + separator (SOH). Phrased as `len >= self.buf.len()`
        // and not as `self.buf.len() < len + 1`: the latter wraps for
        // `len == usize::MAX` and waves the unchecked accesses below through.
        // An empty buffer needs no separate guard - it fails this one for
        // every `len`, with the same error.
        if len >= self.buf.len() {
            return Err(DeserializeErrorKind::Garbled(
                GarbledReason::IncompleteMessageData,
            ));
        }

        // SAFETY: guard above ensures len < self.buf.len(), so index len is valid
        if unsafe { *self.buf.get_unchecked(len) } != b'\x01' {
            return Err(DeserializeErrorKind::Garbled(
                GarbledReason::MessageNotWellFormed,
            ));
        }

        // SAFETY: guard ensures len < self.buf.len()
        let (data, rest) = unsafe { self.buf.split_at_unchecked(len) };
        // SAFETY: rest is self.buf[len..] and len < self.buf.len(), so rest
        // still holds the separator checked above - rest.len() >= 1
        let (_, rest) = unsafe { rest.split_at_unchecked(1) };
        self.buf = rest;
        Ok(data)
    }

    /// Deserialize raw data with no format or content restrictions,
    /// or a character string encoded as specified by MessageEncoding(347).
    /// Fields of datatype data must have an associated field of type Length.
    /// Fields of datatype data must be immediately preceded by their
    /// associated Length field.
    pub fn deserialize_data(&mut self, len: usize) -> Result<Data, DeserializeErrorKind> {
        self.deserialize_data_bytes(len).map(Into::into)
    }

    /// Deserialize XML document with characterstring repertoire specified
    /// as value of XML encoding declaration.
    ///
    /// # Requirements
    /// - A field of datatype XMLData must contain a well-formed document,
    ///   as defined by the W3C XML recommendation.
    /// - Fields of datatype XMLData must have an associated field of type
    ///   Length.
    /// - Fields of datatype XMLData must be immediately preceded by their
    ///   associated Length field.
    pub fn deserialize_xml(&mut self, len: usize) -> Result<XmlData, DeserializeErrorKind> {
        if matches!(self.buf, [b'\x01', ..]) {
            return Err(self.reject(
                self.current_tag,
                SessionRejectReasonBase::TagSpecifiedWithoutAValue,
            ));
        }

        // TODO: XML validation, SessionRejectReasonBase::XmlValidationError when invalid
        self.deserialize_data_bytes(len).map(Into::into)
    }

    /// Deserialize a tenor: a unit code (`D`, `M`, `W` or `Y`) followed by
    /// a non-zero value, e.g. `M3` for three months.
    pub fn deserialize_tenor(&mut self) -> Result<Tenor, DeserializeErrorKind> {
        match self.buf {
            [] => {
                return Err(DeserializeErrorKind::Garbled(
                    GarbledReason::IncompleteMessageData,
                ));
            }
            [b'\x01', ..] => {
                return Err(self.reject(
                    self.current_tag,
                    SessionRejectReasonBase::TagSpecifiedWithoutAValue,
                ));
            }
            _ => {}
        }

        match parse_tenor(self.buf) {
            Ok((tenor, rest)) => self.finish_value(tenor, rest),
            Err(error) => Err(self.garbled_or_reject_value(error)),
        }
    }

    /// Deserialize an `Int` and convert it into the enum `T`.
    ///
    /// A value outside `T`'s variants is a `Reject` carrying the reason
    /// `T` chose, blamed on the tag currently being read.
    pub fn deserialize_int_enum<T>(&mut self) -> Result<T, DeserializeErrorKind>
    where
        T: TryFrom<Int, Error = SessionRejectReasonBase>,
    {
        T::try_from(self.deserialize_int()?).map_err(|reason| self.reject(self.current_tag, reason))
    }

    /// Deserialize a `NumInGroup` and convert it into the enum `T`, with the
    /// same reject behavior as
    /// [`deserialize_int_enum`](Self::deserialize_int_enum).
    pub fn deserialize_num_in_group_enum<T>(&mut self) -> Result<T, DeserializeErrorKind>
    where
        T: TryFrom<NumInGroup, Error = SessionRejectReasonBase>,
    {
        T::try_from(self.deserialize_num_in_group()?)
            .map_err(|reason| self.reject(self.current_tag, reason))
    }

    /// Deserialize a `Char` and convert it into the enum `T`, with the same
    /// reject behavior as
    /// [`deserialize_int_enum`](Self::deserialize_int_enum).
    pub fn deserialize_char_enum<T>(&mut self) -> Result<T, DeserializeErrorKind>
    where
        T: TryFrom<Char, Error = SessionRejectReasonBase>,
    {
        let value = self.deserialize_char()?;
        T::try_from(value).map_err(|reason| self.reject(self.current_tag, reason))
    }

    /// Deserialize a `FixStr` and convert it into the enum `T`, with the same
    /// reject behavior as
    /// [`deserialize_int_enum`](Self::deserialize_int_enum).
    pub fn deserialize_string_enum<T>(&mut self) -> Result<T, DeserializeErrorKind>
    where
        for<'a> T: TryFrom<&'a FixStr, Error = SessionRejectReasonBase>,
    {
        let value = self.deserialize_str()?;
        T::try_from(value).map_err(|reason| self.reject(self.current_tag, reason))
    }

    /// Deserialize a space-delimited `MultipleCharValue` and convert every
    /// element into the enum `T`. The first element outside `T`'s variants
    /// rejects the whole field.
    pub fn deserialize_multiple_char_value_enum<T>(
        &mut self,
    ) -> Result<Vec<T>, DeserializeErrorKind>
    where
        T: TryFrom<Char, Error = SessionRejectReasonBase>,
    {
        let values = self.deserialize_multiple_char_value()?;
        let mut result = Vec::with_capacity(values.len());
        for value in values {
            result
                .push(T::try_from(value).map_err(|reason| self.reject(self.current_tag, reason))?);
        }
        Ok(result)
    }

    /// Deserialize a space-delimited `MultipleStringValue` and convert every
    /// element into the enum `T`. The first element outside `T`'s variants
    /// rejects the whole field.
    pub fn deserialize_multiple_string_value_enum<T>(
        &mut self,
    ) -> Result<Vec<T>, DeserializeErrorKind>
    where
        for<'a> T: TryFrom<&'a FixStr, Error = SessionRejectReasonBase>,
    {
        let values = self.deserialize_multiple_string_value()?;
        let mut result = Vec::with_capacity(values.len());
        for value in values {
            result
                .push(T::try_from(&value).map_err(|reason| self.reject(self.current_tag, reason))?);
        }
        Ok(result)
    }
}

// Identity and standard Length/Data tags walked by `message_identity`.
const TAG_MSG_TYPE: TagNum = 35;
const TAG_SENDER_COMP_ID: TagNum = 49;
const TAG_TARGET_COMP_ID: TagNum = 56;
const TAG_SIGNATURE: TagNum = 89;
const TAG_SECURE_DATA_LEN: TagNum = 90;
const TAG_SECURE_DATA: TagNum = 91;
const TAG_SIGNATURE_LENGTH: TagNum = 93;
const TAG_RAW_DATA_LENGTH: TagNum = 95;
const TAG_RAW_DATA: TagNum = 96;
const TAG_XML_DATA_LEN: TagNum = 212;
const TAG_XML_DATA: TagNum = 213;
const TAG_ENCODED_TEXT_LEN: TagNum = 354;
const TAG_ENCODED_TEXT: TagNum = 355;
const TAG_ENCRYPTED_PASSWORD_LEN: TagNum = 1401;
const TAG_ENCRYPTED_PASSWORD: TagNum = 1402;
const TAG_ENCRYPTED_NEW_PASSWORD_LEN: TagNum = 1403;
const TAG_ENCRYPTED_NEW_PASSWORD: TagNum = 1404;
const TAG_ENCODED_ATTACHMENT_LEN: TagNum = 2111;
const TAG_ENCODED_ATTACHMENT: TagNum = 2112;

/// Routing identity extracted from a framed FIX message by
/// [`message_identity`].
///
/// All string fields are borrowed zero-copy in wire order (as carried in the
/// message, not swapped for inbound session direction).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageIdentity<'a> {
    /// Parsed `BeginString(8)`.
    pub version: Version,
    /// `MsgType(35)` as carried in the message.
    pub msg_type: &'a FixStr,
    /// `SenderCompID(49)` as carried in the message.
    pub sender_comp_id: &'a FixStr,
    /// `TargetCompID(56)` as carried in the message.
    pub target_comp_id: &'a FixStr,
}

/// Best-effort extraction of [`MessageIdentity`] from a framed FIX message
/// without a dictionary or full body decoding.
///
/// Useful for routing or diagnosing a framed message when full deserialization
/// fails.
///
/// Skips standard session-layer, header, and trailer `Length`/`Data` pairs
/// (`90`/`91`, `93`/`89`, `95`/`96`, `212`/`213`, `354`/`355`, `1401`/`1402`,
/// `1403`/`1404`, `2111`/`2112`) by declared length and treats all other
/// non-identity tags (including user-defined extensions) as `<SOH>`-delimited
/// fields. Because this scan runs without a dictionary, an application-body or
/// custom `Data`-typed field whose payload contains `<SOH>` is not
/// length-delimited and may confuse the scan.
///
/// Returns `None` if `bytes` does not start with a valid frame,
/// `BeginString(8)` is unrecognized, `MsgType(35)` is not the third tag or is
/// malformed, any of `35`/`49`/`56` is duplicated, or `SenderCompID(49)` or
/// `TargetCompID(56)` is malformed or missing before the scan stops.
///
/// All string fields borrow directly from `bytes` in wire order with no heap
/// allocation.
//
// Answering on a misidentified connection is worse than dropping silently, so
// structural hazards stop the scan:
// - Standard `Length`/`Data` pairs must honor the TagValue pairing rule
//   (length tag immediately before its data tag); a broken pair, standalone
//   data tag, malformed tag, or missing SOH breaks out of the loop so
//   undelimited bytes are never scanned for tags, while preserving CompIDs
//   already collected earlier in the header.
// - Duplicated `35`/`49`/`56` or an invalid `35`/`49`/`56` value aborts
//   outright.
pub fn message_identity(bytes: &[u8]) -> Option<MessageIdentity<'_>> {
    let (_leftover, raw_msg) = raw_message(bytes).ok()?;
    let version: Version = raw_msg.begin_string.as_utf8().parse().ok()?;
    let mut de = Deserializer::from_raw_message(raw_msg);

    if !matches!(de.deserialize_tag_num(), Ok(Some(TAG_MSG_TYPE))) {
        return None;
    }
    let msg_type = de.deserialize_str().ok()?;

    let mut sender_comp_id: Option<&FixStr> = None;
    let mut target_comp_id: Option<&FixStr> = None;

    loop {
        let tag = match de.deserialize_tag_num() {
            Ok(Some(tag)) => tag,
            // End of body or malformed tag - stop scanning without
            // interpreting anything further, keeping any identity already
            // collected.
            Ok(None) | Err(_) => break,
        };
        match tag {
            tag @ (TAG_SENDER_COMP_ID | TAG_TARGET_COMP_ID) => {
                let slot = if tag == TAG_SENDER_COMP_ID {
                    &mut sender_comp_id
                } else {
                    &mut target_comp_id
                };
                // A malformed or duplicated identity tag marks the message as
                // too damaged to trust.
                if slot.replace(de.deserialize_str().ok()?).is_some() {
                    return None;
                }
            }
            // A second MsgType(35) marks the message as too damaged to trust.
            TAG_MSG_TYPE => return None,
            // Length-prefixed standard Data pairs (TagValue encoding: length
            // stands immediately before its data field). Skip the declared
            // octet count without scanning for tags; if pairing, length, or
            // data framing is broken, stop scanning immediately.
            tag if let Some(data_tag) = standard_data_pair(tag) => {
                let Ok(len) = de.deserialize_length() else {
                    break;
                };
                if !matches!(de.deserialize_tag_num(), Ok(Some(t)) if t == data_tag) {
                    break;
                }
                if de.deserialize_data_bytes(usize::from(len)).is_err() {
                    break;
                }
            }
            // A standalone Data field without its preceding Length field
            // cannot be delimited - stop scanning immediately.
            tag if is_standard_data_tag(tag) => break,
            // Any other tag (standard scalar or user-defined extension) is
            // skipped up to its terminating SOH without validating its bytes.
            _ => {
                let Some(()) = de.skip_delimited_value() else {
                    break;
                };
            }
        }
    }

    Some(MessageIdentity {
        version,
        msg_type,
        sender_comp_id: sender_comp_id?,
        target_comp_id: target_comp_id?,
    })
}

fn standard_data_pair(len_tag: TagNum) -> Option<TagNum> {
    match len_tag {
        TAG_SECURE_DATA_LEN => Some(TAG_SECURE_DATA),
        TAG_SIGNATURE_LENGTH => Some(TAG_SIGNATURE),
        TAG_RAW_DATA_LENGTH => Some(TAG_RAW_DATA),
        TAG_XML_DATA_LEN => Some(TAG_XML_DATA),
        TAG_ENCODED_TEXT_LEN => Some(TAG_ENCODED_TEXT),
        TAG_ENCRYPTED_PASSWORD_LEN => Some(TAG_ENCRYPTED_PASSWORD),
        TAG_ENCRYPTED_NEW_PASSWORD_LEN => Some(TAG_ENCRYPTED_NEW_PASSWORD),
        TAG_ENCODED_ATTACHMENT_LEN => Some(TAG_ENCODED_ATTACHMENT),
        _ => None,
    }
}

fn is_standard_data_tag(tag: TagNum) -> bool {
    matches!(
        tag,
        TAG_SIGNATURE
            | TAG_SECURE_DATA
            | TAG_RAW_DATA
            | TAG_XML_DATA
            | TAG_ENCODED_TEXT
            | TAG_ENCRYPTED_PASSWORD
            | TAG_ENCRYPTED_NEW_PASSWORD
            | TAG_ENCODED_ATTACHMENT
    )
}
