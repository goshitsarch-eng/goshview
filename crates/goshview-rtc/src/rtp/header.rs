//! RTP header parsing (RFC 3550), header extensions (RFC 8285) and RTX
//! unwrapping (RFC 4588). The C engine never received media, so this has no
//! counterpart there.

use crate::wire::{rd_be16, rd_be32};

/// Size of the fixed RTP header.
pub const RTP_HEADER_LEN: usize = 12;

const ONE_BYTE_PROFILE: u16 = 0xBEDE;
const TWO_BYTE_PROFILE: u16 = 0x1000;

/// A parsed RTP packet borrowing from the (already decrypted) datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPacket<'a> {
    pub marker: bool,
    pub payload_type: u8,
    pub seq: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub csrc_count: u8,
    /// Length of the fixed header, CSRC list and header extension.
    pub header_len: usize,
    /// "defined by profile" field of the header extension, 0 without one.
    pub extension_profile: u16,
    /// Extension body without the 4-byte profile and length preamble.
    pub extension_data: &'a [u8],
    /// Payload with any RTP padding removed. Empty for padding-only packets.
    pub payload: &'a [u8],
}

/// Value of the `playout-delay` header extension, in units of 10 ms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayoutDelay {
    pub min_10ms: u16,
    pub max_10ms: u16,
}

impl<'a> RtpPacket<'a> {
    /// Returns `None` if the datagram is not a well formed RTP packet.
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() < RTP_HEADER_LEN || data[0] >> 6 != 2 {
            return None;
        }
        let csrc_count = data[0] & 0x0F;
        let mut header_len = RTP_HEADER_LEN + usize::from(csrc_count) * 4;
        let mut extension_profile = 0;
        let mut extension_data: &[u8] = &[];
        if data[0] & 0x10 != 0 {
            let preamble = data.get(header_len..header_len + 4)?;
            extension_profile = rd_be16(preamble);
            let body = usize::from(rd_be16(&preamble[2..])) * 4;
            extension_data = data.get(header_len + 4..header_len + 4 + body)?;
            header_len += 4 + body;
        }
        let mut payload = data.get(header_len..)?;
        if data[0] & 0x20 != 0 {
            // The last octet counts the padding, itself included.
            let padding = usize::from(*payload.last()?);
            if padding == 0 || padding > payload.len() {
                return None;
            }
            payload = &payload[..payload.len() - padding];
        }
        Some(Self {
            marker: data[1] & 0x80 != 0,
            payload_type: data[1] & 0x7F,
            seq: rd_be16(&data[2..]),
            timestamp: rd_be32(&data[4..]),
            ssrc: rd_be32(&data[8..]),
            csrc_count,
            header_len,
            extension_profile,
            extension_data,
            payload,
        })
    }

    /// Iterates over the `(id, value)` elements of an RFC 8285 extension, in
    /// either the one-byte or two-byte form. Stops at the first malformed one.
    pub fn extensions(&self) -> Extensions<'a> {
        let two_byte = self.extension_profile & 0xFFF0 == TWO_BYTE_PROFILE;
        let data = if two_byte || self.extension_profile == ONE_BYTE_PROFILE {
            self.extension_data
        } else {
            &[]
        };
        Extensions { data, two_byte }
    }

    /// The value of the extension element with the negotiated `id`.
    pub fn extension(&self, id: u8) -> Option<&'a [u8]> {
        self.extensions()
            .find_map(|(i, value)| (i == id).then_some(value))
    }

    pub fn playout_delay(&self, id: u8) -> Option<PlayoutDelay> {
        match *self.extension(id)? {
            [a, b, c] => Some(PlayoutDelay {
                min_10ms: (u16::from(a) << 4) | u16::from(b >> 4),
                max_10ms: (u16::from(b & 0x0F) << 8) | u16::from(c),
            }),
            _ => None,
        }
    }

    /// The transport-wide congestion control sequence number.
    pub fn transport_sequence_number(&self, id: u8) -> Option<u16> {
        let value = self.extension(id)?;
        (value.len() >= 2).then(|| rd_be16(value))
    }

    /// Turns an RTX packet back into the media packet it retransmits
    /// (RFC 4588). Returns `None` for packets too short to carry the original
    /// sequence number, such as padding-only probes.
    pub fn unwrap_rtx(&self, media_ssrc: u32, media_payload_type: u8) -> Option<RtpPacket<'a>> {
        if self.payload.len() < 2 {
            return None;
        }
        Some(RtpPacket {
            seq: rd_be16(self.payload),
            ssrc: media_ssrc,
            payload_type: media_payload_type,
            payload: &self.payload[2..],
            ..*self
        })
    }
}

/// Iterator returned by [`RtpPacket::extensions`].
#[derive(Debug, Clone)]
pub struct Extensions<'a> {
    data: &'a [u8],
    two_byte: bool,
}

impl<'a> Iterator for Extensions<'a> {
    type Item = (u8, &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (&first, mut rest) = self.data.split_first()?;
            if first == 0 {
                self.data = rest; // padding
                continue;
            }
            let (id, len) = if self.two_byte {
                let Some((&len, tail)) = rest.split_first() else {
                    break;
                };
                rest = tail;
                (first, usize::from(len))
            } else {
                let id = first >> 4;
                if id == 0 || id == 15 {
                    break; // reserved: stop processing (RFC 8285 4.2)
                }
                (id, usize::from(first & 0x0F) + 1)
            };
            let Some((value, tail)) = rest.split_at_checked(len) else {
                break;
            };
            self.data = tail;
            return Some((id, value));
        }
        self.data = &[];
        None
    }
}
