//! SRTP and SRTCP (RFC 3711) with AES_CM_128_HMAC_SHA1_80, the profile that
//! WebRTC peers agree on through DTLS. Port of TailRTC's `srtp_wrap.c`.
//!
//! Each direction has its own type, so a sender and a receiver can be driven
//! from different threads. Packets are transformed in place.

mod replay;
mod transform;

use std::error::Error;
use std::fmt;

use self::replay::{ReplayWindow, Streams, packet_index};
use self::transform::{TAG_LEN, Transform, derive_transforms};
use crate::crypto::ct_eq;
use crate::wire::{rd_be16, rd_be32};

/// A master key (16 bytes) followed by its master salt (14 bytes).
pub const MASTER_KEY_SALT_LEN: usize = 30;
/// Bytes that protecting adds to an RTP packet.
pub const RTP_OVERHEAD: usize = TAG_LEN;
/// Bytes that protecting adds to an RTCP packet.
pub const RTCP_OVERHEAD: usize = SRTCP_INDEX_LEN + TAG_LEN;

const RTP_HEADER_LEN: usize = 12;
const RTCP_HEADER_LEN: usize = 8;
const SRTCP_INDEX_LEN: usize = 4;
/// The "encrypted" flag sharing a word with the 31-bit SRTCP index.
const SRTCP_E_BIT: u32 = 0x8000_0000;

/// Why a packet was not transformed. The packet and the stream state are left
/// as they were.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtpError {
    /// Too short, not RTP version 2, or a header overrunning the packet.
    Malformed,
    /// No room to append the trailer.
    BufferTooSmall,
    /// The packet index was already used, is older than the replay window or
    /// falls outside the 48-bit index space.
    Replay,
    /// The authentication tag is wrong.
    Authentication,
    /// An SRTCP packet sent in the clear, which WebRTC forbids.
    NotEncrypted,
    /// A new SSRC beyond the 16 that are tracked.
    TooManyStreams,
    /// Every 31-bit SRTCP index of this stream has been sent.
    IndexExhausted,
}

impl fmt::Display for SrtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed RTP or RTCP packet",
            Self::BufferTooSmall => "buffer too small for the SRTP trailer",
            Self::Replay => "replayed or out-of-window packet index",
            Self::Authentication => "SRTP authentication failed",
            Self::NotEncrypted => "unencrypted SRTCP packet",
            Self::TooManyStreams => "too many SRTP streams",
            Self::IndexExhausted => "SRTCP index exhausted",
        })
    }
}

impl Error for SrtpError {}

/// Protects outgoing packets under the local master key.
pub struct SrtpSender {
    rtp: Transform,
    rtcp: Transform,
    /// Indexes already sent, so that no AES-CM keystream is used twice.
    rtp_streams: Streams<ReplayWindow>,
    /// The next SRTCP index of each stream.
    rtcp_streams: Streams<u32>,
}

impl SrtpSender {
    pub fn new(master_key_salt: &[u8; MASTER_KEY_SALT_LEN]) -> Self {
        let (rtp, rtcp) = derive_transforms(master_key_salt);
        Self {
            rtp,
            rtcp,
            rtp_streams: Streams::default(),
            rtcp_streams: Streams::default(),
        }
    }

    /// Protects the RTP packet in `buf[..len]` and returns the SRTP length.
    /// `buf` needs [`RTP_OVERHEAD`] spare bytes.
    pub fn protect_rtp(&mut self, buf: &mut [u8], len: usize) -> Result<usize, SrtpError> {
        if len < RTP_HEADER_LEN {
            return Err(SrtpError::Malformed);
        }
        let end = protected_len(buf, len, RTP_OVERHEAD)?;
        let header_len = rtp_header_len(&buf[..len])?;
        let seq = rd_be16(&buf[2..]);
        let ssrc = rd_be32(&buf[8..]);
        let window = self.rtp_streams.get(ssrc)?;
        let index = packet_index(window, seq)?;

        self.rtp.crypt(ssrc, index, &mut buf[header_len..len]);
        let roc = ((index >> 16) as u32).to_be_bytes();
        let tag = self.rtp.tag(&[&buf[..len], &roc]);
        buf[len..end].copy_from_slice(&tag);

        self.rtp_streams
            .set(ssrc, ReplayWindow::advanced(window, index));
        Ok(end)
    }

    /// Protects the RTCP compound packet in `buf[..len]` and returns the SRTCP
    /// length. `buf` needs [`RTCP_OVERHEAD`] spare bytes.
    pub fn protect_rtcp(&mut self, buf: &mut [u8], len: usize) -> Result<usize, SrtpError> {
        if len < RTCP_HEADER_LEN {
            return Err(SrtpError::Malformed);
        }
        let end = protected_len(buf, len, RTCP_OVERHEAD)?;
        if buf[0] >> 6 != 2 {
            return Err(SrtpError::Malformed);
        }
        let ssrc = rd_be32(&buf[4..]);
        let index = self.rtcp_streams.get(ssrc)?.unwrap_or(0);
        if index >= SRTCP_E_BIT {
            return Err(SrtpError::IndexExhausted);
        }

        self.rtcp
            .crypt(ssrc, index.into(), &mut buf[RTCP_HEADER_LEN..len]);
        let auth_len = len + SRTCP_INDEX_LEN;
        buf[len..auth_len].copy_from_slice(&(SRTCP_E_BIT | index).to_be_bytes());
        let tag = self.rtcp.tag(&[&buf[..auth_len]]);
        buf[auth_len..end].copy_from_slice(&tag);

        self.rtcp_streams.set(ssrc, index + 1);
        Ok(end)
    }
}

/// Authenticates and decrypts incoming packets under the remote master key.
pub struct SrtpReceiver {
    rtp: Transform,
    rtcp: Transform,
    rtp_streams: Streams<ReplayWindow>,
    rtcp_streams: Streams<ReplayWindow>,
}

impl SrtpReceiver {
    pub fn new(master_key_salt: &[u8; MASTER_KEY_SALT_LEN]) -> Self {
        let (rtp, rtcp) = derive_transforms(master_key_salt);
        Self {
            rtp,
            rtcp,
            rtp_streams: Streams::default(),
            rtcp_streams: Streams::default(),
        }
    }

    /// Verifies and decrypts an SRTP packet. On success the RTP packet is the
    /// returned number of leading bytes of `packet`.
    pub fn unprotect_rtp(&mut self, packet: &mut [u8]) -> Result<usize, SrtpError> {
        if packet.len() < RTP_HEADER_LEN + RTP_OVERHEAD {
            return Err(SrtpError::Malformed);
        }
        let auth_len = packet.len() - TAG_LEN;
        let (authenticated, tag) = packet.split_at_mut(auth_len);
        let header_len = rtp_header_len(authenticated)?;
        let seq = rd_be16(&authenticated[2..]);
        let ssrc = rd_be32(&authenticated[8..]);
        let window = self.rtp_streams.get(ssrc)?;
        let index = packet_index(window, seq)?;

        let roc = ((index >> 16) as u32).to_be_bytes();
        if !ct_eq(&self.rtp.tag(&[authenticated, &roc]), tag) {
            return Err(SrtpError::Authentication);
        }
        self.rtp
            .crypt(ssrc, index, &mut authenticated[header_len..]);

        // Only an authentic packet may create or move a stream's state.
        self.rtp_streams
            .set(ssrc, ReplayWindow::advanced(window, index));
        Ok(auth_len)
    }

    /// Verifies and decrypts an SRTCP packet. On success the RTCP packet is the
    /// returned number of leading bytes of `packet`.
    pub fn unprotect_rtcp(&mut self, packet: &mut [u8]) -> Result<usize, SrtpError> {
        if packet.len() < RTCP_HEADER_LEN + RTCP_OVERHEAD || packet[0] >> 6 != 2 {
            return Err(SrtpError::Malformed);
        }
        let auth_len = packet.len() - TAG_LEN;
        let (authenticated, tag) = packet.split_at_mut(auth_len);
        let rtcp_len = auth_len - SRTCP_INDEX_LEN;
        let ssrc = rd_be32(&authenticated[4..]);
        let trailer = rd_be32(&authenticated[rtcp_len..]);
        if trailer & SRTCP_E_BIT == 0 {
            return Err(SrtpError::NotEncrypted);
        }
        let index = u64::from(trailer & !SRTCP_E_BIT);
        let window = self.rtcp_streams.get(ssrc)?;
        if window.is_some_and(|window| !window.accepts(index)) {
            return Err(SrtpError::Replay);
        }

        if !ct_eq(&self.rtcp.tag(&[authenticated]), tag) {
            return Err(SrtpError::Authentication);
        }
        self.rtcp
            .crypt(ssrc, index, &mut authenticated[RTCP_HEADER_LEN..rtcp_len]);

        self.rtcp_streams
            .set(ssrc, ReplayWindow::advanced(window, index));
        Ok(rtcp_len)
    }
}

// Written by hand so that key material never reaches a log.
impl fmt::Debug for SrtpSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpSender").finish_non_exhaustive()
    }
}

impl fmt::Debug for SrtpReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtpReceiver").finish_non_exhaustive()
    }
}

/// The length after appending `overhead` to `buf[..len]`, if `buf` has room.
fn protected_len(buf: &[u8], len: usize, overhead: usize) -> Result<usize, SrtpError> {
    len.checked_add(overhead)
        .filter(|&end| end <= buf.len())
        .ok_or(SrtpError::BufferTooSmall)
}

/// Length of the RTP header with its CSRC list and extension, which stay in the
/// clear. `packet` excludes any authentication tag.
fn rtp_header_len(packet: &[u8]) -> Result<usize, SrtpError> {
    if packet.len() < RTP_HEADER_LEN || packet[0] >> 6 != 2 {
        return Err(SrtpError::Malformed);
    }
    let mut len = RTP_HEADER_LEN + usize::from(packet[0] & 0x0F) * 4;
    if packet[0] & 0x10 != 0 {
        let extension = packet.get(len..len + 4).ok_or(SrtpError::Malformed)?;
        len += 4 + usize::from(rd_be16(&extension[2..])) * 4;
    }
    if len > packet.len() {
        return Err(SrtpError::Malformed);
    }
    Ok(len)
}

#[cfg(test)]
mod golden;
#[cfg(test)]
mod tests;
