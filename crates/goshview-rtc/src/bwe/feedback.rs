//! Parser for RTCP transport-wide congestion control feedback
//! (draft-holmer-rmcat-transport-wide-cc-extensions-01).

use crate::wire::{rd_be16, rd_be32};

/// Longest run of packets one feedback message may describe; longer ones are
/// rejected, as the estimator does not remember that many sent packets.
pub const MAX_STATUS_COUNT: usize = 4096;

pub(super) const HEADER_LEN: usize = 20;
pub(super) const RTCP_PT_RTPFB: u8 = 205;
pub(super) const RTCP_FMT_TRANSPORT_CC: u8 = 15;
/// Units of an arrival delta.
pub(super) const DELTA_US: i64 = 250;
/// Units of the reference time.
pub(super) const REFERENCE_US: i64 = 64_000;

/// Why a buffer is not a usable transport-cc feedback message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedbackError {
    TooShort,
    /// Not version 2, payload type 205, format 15.
    NotTransportFeedback,
    BadPadding,
    /// The status count is zero or above [`MAX_STATUS_COUNT`].
    BadStatusCount,
    /// The packet status chunks run past the end or contain an empty run.
    BadChunk,
    /// The receive deltas run past the end.
    TruncatedDeltas,
}

impl std::fmt::Display for FeedbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooShort => "transport-cc feedback is too short",
            Self::NotTransportFeedback => "not a transport-cc feedback message",
            Self::BadPadding => "transport-cc feedback has invalid padding",
            Self::BadStatusCount => "transport-cc feedback has an unusable status count",
            Self::BadChunk => "transport-cc feedback has a malformed status chunk",
            Self::TruncatedDeltas => "transport-cc feedback has truncated receive deltas",
        })
    }
}

impl std::error::Error for FeedbackError {}

/// What a feedback message says about one packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketStatus {
    NotReceived,
    /// Received; arrival time after the previous one, in 250 us units.
    SmallDelta(u8),
    /// Received; like `SmallDelta`, for gaps that are long or negative.
    LargeDelta(i16),
    /// Received, arrival time not reported (the reserved status symbol).
    NoDelta,
}

impl PacketStatus {
    pub fn is_received(self) -> bool {
        self != Self::NotReceived
    }

    /// Arrival time after the previous timed packet (or, for the first one,
    /// after the reference time), in microseconds.
    pub fn delta_us(self) -> Option<i64> {
        match self {
            Self::SmallDelta(d) => Some(i64::from(d) * DELTA_US),
            Self::LargeDelta(d) => Some(i64::from(d) * DELTA_US),
            Self::NotReceived | Self::NoDelta => None,
        }
    }
}

/// A decoded feedback message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportFeedback {
    pub sender_ssrc: u32,
    pub media_ssrc: u32,
    /// Transport sequence number of `packets[0]`.
    pub base_seq: u16,
    /// 24 bits, in units of 64 ms, on the receiver's clock.
    pub reference_time: u32,
    /// Counts the feedback messages the receiver has sent.
    pub feedback_count: u8,
    pub packets: Vec<PacketStatus>,
}

impl TransportFeedback {
    /// Decodes one RTCP message. The length field of the RTCP header is not
    /// consulted: `pkt` must be exactly one message of a compound packet.
    pub fn parse(pkt: &[u8]) -> Result<Self, FeedbackError> {
        if pkt.len() < HEADER_LEN {
            return Err(FeedbackError::TooShort);
        }
        if pkt[0] >> 6 != 2 || pkt[1] != RTCP_PT_RTPFB || pkt[0] & 0x1F != RTCP_FMT_TRANSPORT_CC {
            return Err(FeedbackError::NotTransportFeedback);
        }
        let mut payload_end = pkt.len();
        if pkt[0] & 0x20 != 0 {
            let pad_len = usize::from(pkt[pkt.len() - 1]);
            if pad_len == 0 || pad_len > pkt.len() - HEADER_LEN {
                return Err(FeedbackError::BadPadding);
            }
            payload_end -= pad_len;
        }

        let count = usize::from(rd_be16(&pkt[14..]));
        if count == 0 || count > MAX_STATUS_COUNT {
            return Err(FeedbackError::BadStatusCount);
        }

        // First the chunks, which give the status symbol of every packet.
        let mut symbols = Vec::with_capacity(count);
        let mut off = HEADER_LEN;
        while symbols.len() < count {
            if off + 2 > payload_end {
                return Err(FeedbackError::BadChunk);
            }
            let chunk = rd_be16(&pkt[off..]);
            off += 2;

            let remaining = count - symbols.len();
            if chunk & 0x8000 == 0 {
                // Run length.
                let symbol = ((chunk >> 13) & 0x03) as u8;
                let run = usize::from(chunk & 0x1FFF);
                if run == 0 {
                    return Err(FeedbackError::BadChunk);
                }
                symbols.resize(symbols.len() + run.min(remaining), symbol);
            } else if chunk & 0x4000 == 0 {
                // Vector of 14 one-bit symbols.
                symbols.extend(
                    (0..14)
                        .rev()
                        .take(remaining)
                        .map(|bit| ((chunk >> bit) & 1) as u8),
                );
            } else {
                // Vector of 7 two-bit symbols.
                symbols.extend(
                    (0..7)
                        .rev()
                        .take(remaining)
                        .map(|i| ((chunk >> (2 * i)) & 3) as u8),
                );
            }
        }

        // Then the deltas, one for each packet whose symbol calls for one.
        let needed: usize = symbols
            .iter()
            .map(|&s| match s {
                1 => 1,
                2 => 2,
                _ => 0,
            })
            .sum();
        if needed > payload_end - off {
            return Err(FeedbackError::TruncatedDeltas);
        }
        let mut deltas = &pkt[off..off + needed];
        let packets = symbols
            .into_iter()
            .map(|symbol| match symbol {
                1 => {
                    let d = deltas[0];
                    deltas = &deltas[1..];
                    PacketStatus::SmallDelta(d)
                }
                2 => {
                    let d = rd_be16(deltas) as i16;
                    deltas = &deltas[2..];
                    PacketStatus::LargeDelta(d)
                }
                3 => PacketStatus::NoDelta,
                _ => PacketStatus::NotReceived,
            })
            .collect();

        Ok(Self {
            sender_ssrc: rd_be32(&pkt[4..]),
            media_ssrc: rd_be32(&pkt[8..]),
            base_seq: rd_be16(&pkt[12..]),
            reference_time: u32::from_be_bytes([0, pkt[16], pkt[17], pkt[18]]),
            feedback_count: pkt[19],
            packets,
        })
    }
}
