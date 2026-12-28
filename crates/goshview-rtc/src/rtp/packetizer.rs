//! The sending side: H.264 (RFC 6184) and H.265 (RFC 7798) packetizers, the
//! header extensions, and RTX packet building (RFC 4588). A byte-exact port of
//! the sender half of TailRTC's `rtp_rtcp.c`.

use std::fmt;

use super::header::RTP_HEADER_LEN;
use crate::VideoCodec;
use crate::wire::{rd_be16, rd_be32, wr_be16, wr_be32};

/// Payload limit used when the configured one is unusably small.
pub const DEFAULT_MAX_PAYLOAD: u16 = 1180;
/// Largest Opus payload accepted by [`RtpSender::packetize_audio`].
pub const MAX_AUDIO_PAYLOAD: usize = 1200;

/// How the NAL units of an encoded frame are delimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NalFormat {
    /// `00 00 01` or `00 00 00 01` start codes.
    #[default]
    AnnexB,
    /// 4-byte big-endian length prefixes (AVCC / HVCC).
    LengthPrefixed,
}

/// Iterator over the non-empty NAL units of a frame.
#[derive(Debug, Clone)]
pub struct NalUnits<'a> {
    buf: &'a [u8],
    off: usize,
    format: NalFormat,
}

/// Splits an encoded frame into NAL units.
pub fn nal_units(data: &[u8], format: NalFormat) -> NalUnits<'_> {
    NalUnits {
        buf: data,
        off: 0,
        format,
    }
}

fn start_code_len(buf: &[u8]) -> usize {
    match buf {
        [0, 0, 0, 1, ..] => 4,
        [0, 0, 1, ..] => 3,
        _ => 0,
    }
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let buf = self.buf;
        let len = buf.len();
        match self.format {
            NalFormat::LengthPrefixed => {
                if self.off + 4 > len {
                    return None;
                }
                let nal_len = rd_be32(&buf[self.off..]) as usize;
                self.off += 4;
                if nal_len == 0 || nal_len > len - self.off {
                    self.off = len;
                    return None;
                }
                let nal = &buf[self.off..self.off + nal_len];
                self.off += nal_len;
                Some(nal)
            }
            NalFormat::AnnexB => {
                let mut i = self.off;
                while i + 3 <= len {
                    let code = start_code_len(&buf[i..]);
                    if code == 0 {
                        i += 1;
                        continue;
                    }
                    let start = i + code;
                    let mut j = start;
                    while j + 3 <= len && start_code_len(&buf[j..]) == 0 {
                        j += 1;
                    }
                    let end = if j + 3 <= len { j } else { len };
                    self.off = end;
                    if end > start {
                        return Some(&buf[start..end]);
                    }
                    i = end;
                }
                self.off = len;
                None
            }
        }
    }
}

/// Destination for packetized media. The packet is written straight into the
/// sink's own storage, so packetizing does not allocate.
pub trait PacketSink {
    /// Reserves a `len`-byte packet, lets `fill` write all of it and queues it.
    /// Returns `false`, without calling `fill`, if the packet cannot be taken.
    fn write_packet(&mut self, len: usize, fill: impl FnOnce(&mut [u8])) -> bool;
}

/// Convenience sink for tests and tools; allocates one buffer per packet.
impl PacketSink for Vec<Vec<u8>> {
    fn write_packet(&mut self, len: usize, fill: impl FnOnce(&mut [u8])) -> bool {
        let mut packet = vec![0; len];
        fill(&mut packet);
        self.push(packet);
        true
    }
}

/// One encoded video frame to send. Empty parameter sets mean "none".
#[derive(Debug, Clone, Copy, Default)]
pub struct VideoFrame<'a> {
    pub codec: VideoCodec,
    pub data: &'a [u8],
    pub format: NalFormat,
    /// 90 kHz RTP timestamp.
    pub rtp_timestamp: u32,
    pub keyframe: bool,
    /// H.265 only.
    pub vps: &'a [u8],
    pub sps: &'a [u8],
    pub pps: &'a [u8],
}

impl VideoFrame<'_> {
    /// Whether parameter sets are to be sent ahead of the frame.
    fn sends_parameter_sets(&self) -> bool {
        self.keyframe
            && !self.sps.is_empty()
            && !self.pps.is_empty()
            && (self.codec == VideoCodec::H264 || !self.vps.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketizeError {
    /// The frame or payload is empty.
    EmptyFrame,
    /// The audio payload exceeds [`MAX_AUDIO_PAYLOAD`].
    PayloadTooLarge,
    /// The sink refused a packet. Earlier packets of the frame stay queued.
    SinkFull,
}

impl fmt::Display for PacketizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::EmptyFrame => "empty media frame",
            Self::PayloadTooLarge => "media payload too large",
            Self::SinkFull => "packet sink is full",
        })
    }
}

impl std::error::Error for PacketizeError {}

/// State of one outgoing RTP stream.
#[derive(Debug, Clone)]
pub struct RtpSender {
    pub(super) ssrc: u32,
    pub(super) seq: u16,
    payload_type: u8,
    /// 0 disables the extension.
    playout_delay_ext_id: u8,
    /// 0 disables the extension.
    twcc_ext_id: u8,
    max_payload: u16,
    /// `(min_10ms << 12) | max_10ms`, as on the wire.
    playout_delay: u32,
    pub(super) packets_sent: u32,
    pub(super) octets_sent: u32,
    pub(super) last_rtp_ts: u32,
    pub(super) last_rtp_ms: u64,
    pub(super) clock_ms: u64,
    pub(super) clock_rtp_ts: u32,
}

fn valid_ext_id(id: u8) -> u8 {
    if (1..=14).contains(&id) { id } else { 0 }
}

impl RtpSender {
    pub fn new(ssrc: u32, payload_type: u8, max_payload: u16) -> Self {
        Self {
            ssrc,
            seq: 1,
            payload_type,
            playout_delay_ext_id: 0,
            twcc_ext_id: 0,
            max_payload: if max_payload > 256 {
                max_payload
            } else {
                DEFAULT_MAX_PAYLOAD
            },
            playout_delay: 0,
            packets_sent: 0,
            octets_sent: 0,
            last_rtp_ts: 0,
            last_rtp_ms: 0,
            clock_ms: 0,
            clock_rtp_ts: 0,
        }
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    /// Sequence number the next packet will carry.
    pub fn next_seq(&self) -> u16 {
        self.seq
    }

    pub fn payload_type(&self) -> u8 {
        self.payload_type
    }

    pub fn set_payload_type(&mut self, payload_type: u8) {
        self.payload_type = payload_type;
    }

    pub fn packets_sent(&self) -> u32 {
        self.packets_sent
    }

    /// RTP payload octets sent, excluding headers.
    pub fn octets_sent(&self) -> u32 {
        self.octets_sent
    }

    pub fn last_rtp_timestamp(&self) -> u32 {
        self.last_rtp_ts
    }

    /// Enables the `playout-delay` extension with a negotiated id of 1 to 14;
    /// any other value disables it.
    pub fn set_playout_delay_extension(&mut self, id: u8) {
        self.playout_delay_ext_id = valid_ext_id(id);
    }

    /// Enables the transport-wide-cc extension with a negotiated id of 1 to 14;
    /// any other value disables it.
    pub fn set_transport_cc_extension(&mut self, id: u8) {
        self.twcc_ext_id = valid_ext_id(id);
    }

    pub fn set_playout_delay_bounds(&mut self, min_10ms: u32, max_10ms: u32) {
        self.playout_delay = ((min_10ms & 0xFFF) << 12) | (max_10ms & 0xFFF);
    }

    /// `(min, max)` in units of 10 ms.
    pub fn playout_delay_bounds(&self) -> (u16, u16) {
        (
            ((self.playout_delay >> 12) & 0xFFF) as u16,
            (self.playout_delay & 0xFFF) as u16,
        )
    }

    /// Picks the playout delay bound from the round trip time. RTTs from 15 ms
    /// up to 20 ms keep the current bound (hysteresis).
    pub fn update_playout_delay(&mut self, rtt_ms: f64) {
        if rtt_ms.is_nan() || rtt_ms <= 0.0 {
            return;
        }
        let max_10ms = if rtt_ms < 3.0 {
            0
        } else if rtt_ms < 15.0 {
            2
        } else if rtt_ms >= 20.0 {
            10
        } else {
            return;
        };
        self.set_playout_delay_bounds(0, max_10ms);
    }

    /// Anchors sender reports to the host media clock: `host_time_ns` on the
    /// clock that `now_ms` values come from maps to the RTP timestamp of the
    /// same instant at `clock_rate_hz`.
    pub fn set_media_clock(&mut self, host_time_ns: u64, clock_rate_hz: u32) {
        let rate = u64::from(clock_rate_hz);
        let seconds = host_time_ns / 1_000_000_000;
        let remainder = host_time_ns % 1_000_000_000;
        self.clock_ms = host_time_ns / 1_000_000;
        self.clock_rtp_ts = seconds
            .wrapping_mul(rate)
            .wrapping_add(remainder * rate / 1_000_000_000) as u32;
    }

    fn extension_len(&self) -> usize {
        let mut body = 0usize;
        if self.playout_delay_ext_id != 0 {
            body += 4; // element header + 3 bytes
        }
        if self.twcc_ext_id != 0 {
            body += 3; // element header + 2 bytes
        }
        if body == 0 {
            0
        } else {
            4 + body.next_multiple_of(4)
        }
    }

    /// RTP header length including extensions.
    pub fn header_len(&self) -> usize {
        RTP_HEADER_LEN + self.extension_len()
    }

    /// Byte offset of the 2-byte transport-wide sequence number in each packet,
    /// which is stamped when the packet goes on the wire.
    pub fn transport_cc_offset(&self) -> Option<usize> {
        if self.twcc_ext_id == 0 {
            return None;
        }
        let playout = if self.playout_delay_ext_id != 0 { 4 } else { 0 };
        Some(RTP_HEADER_LEN + 4 + playout + 1)
    }

    /// Payload bytes available in each packet once the extensions are paid for.
    pub fn effective_max_payload(&self) -> usize {
        let max = usize::from(self.max_payload);
        let ext = self.extension_len();
        if max > ext + 16 { max - ext } else { max }
    }

    fn write_header(&self, dst: &mut [u8], marker: bool, timestamp: u32) {
        let ext_len = self.extension_len();
        dst[0] = if ext_len != 0 { 0x90 } else { 0x80 };
        dst[1] = (u8::from(marker) << 7) | (self.payload_type & 0x7F);
        wr_be16(&mut dst[2..], self.seq);
        wr_be32(&mut dst[4..], timestamp);
        wr_be32(&mut dst[8..], self.ssrc);
        if ext_len == 0 {
            return;
        }
        let ext = &mut dst[RTP_HEADER_LEN..RTP_HEADER_LEN + ext_len];
        ext.fill(0);
        wr_be16(ext, 0xBEDE);
        wr_be16(&mut ext[2..], ((ext_len - 4) / 4) as u16);
        let mut pos = 4;
        if self.playout_delay_ext_id != 0 {
            let (min, max) = self.playout_delay_bounds();
            ext[pos] = (self.playout_delay_ext_id << 4) | 2;
            ext[pos + 1] = (min >> 4) as u8;
            ext[pos + 2] = (((min & 0x0F) << 4) | ((max >> 8) & 0x0F)) as u8;
            ext[pos + 3] = max as u8;
            pos += 4;
        }
        if self.twcc_ext_id != 0 {
            ext[pos] = (self.twcc_ext_id << 4) | 1;
        }
    }

    /// Writes one packet whose payload is produced by `payload`.
    fn emit<S: PacketSink>(
        &mut self,
        sink: &mut S,
        marker: bool,
        timestamp: u32,
        payload_len: usize,
        payload: impl FnOnce(&mut [u8]),
    ) -> Result<(), PacketizeError> {
        let header_len = self.header_len();
        let this = &*self;
        let taken = sink.write_packet(header_len + payload_len, |packet| {
            this.write_header(packet, marker, timestamp);
            payload(&mut packet[header_len..]);
        });
        if !taken {
            return Err(PacketizeError::SinkFull);
        }
        self.seq = self.seq.wrapping_add(1);
        self.packets_sent = self.packets_sent.wrapping_add(1);
        self.octets_sent = self.octets_sent.wrapping_add(payload_len as u32);
        self.last_rtp_ts = timestamp;
        Ok(())
    }

    fn emit_single<S: PacketSink>(
        &mut self,
        sink: &mut S,
        nal: &[u8],
        timestamp: u32,
        marker: bool,
    ) -> Result<(), PacketizeError> {
        self.emit(sink, marker, timestamp, nal.len(), |p| {
            p.copy_from_slice(nal)
        })
    }

    /// STAP-A or AP: `payload_header` followed by size-prefixed NAL units.
    fn emit_aggregate<S: PacketSink>(
        &mut self,
        sink: &mut S,
        payload_header: &[u8],
        nals: &[&[u8]],
        timestamp: u32,
    ) -> Result<(), PacketizeError> {
        let len = payload_header.len() + nals.iter().map(|n| 2 + n.len()).sum::<usize>();
        self.emit(sink, false, timestamp, len, |p| {
            p[..payload_header.len()].copy_from_slice(payload_header);
            let mut pos = payload_header.len();
            for nal in nals {
                wr_be16(&mut p[pos..], nal.len() as u16);
                p[pos + 2..pos + 2 + nal.len()].copy_from_slice(nal);
                pos += 2 + nal.len();
            }
        })
    }

    /// Sends the parameter sets, aggregated into one packet if they fit and one
    /// packet each (never fragmented, as in the C engine) otherwise.
    fn emit_parameter_sets<S: PacketSink>(
        &mut self,
        sink: &mut S,
        frame: &VideoFrame<'_>,
    ) -> Result<usize, PacketizeError> {
        let max = self.effective_max_payload();
        let ts = frame.rtp_timestamp;
        let (vps, sps, pps) = (frame.vps, frame.sps, frame.pps);
        match frame.codec {
            VideoCodec::H264 => {
                if 1 + 2 + sps.len() + 2 + pps.len() > max {
                    self.emit_single(sink, sps, ts, false)?;
                    self.emit_single(sink, pps, ts, false)?;
                    return Ok(2);
                }
                let nri = (sps[0] & 0x60).max(pps[0] & 0x60);
                self.emit_aggregate(sink, &[nri | 24], &[sps, pps], ts)?;
            }
            VideoCodec::H265 => {
                let len = 2 + (2 + vps.len()) + (2 + sps.len()) + (2 + pps.len());
                if len > max || vps.len() < 2 || sps.len() < 2 || pps.len() < 2 {
                    self.emit_single(sink, vps, ts, false)?;
                    self.emit_single(sink, sps, ts, false)?;
                    self.emit_single(sink, pps, ts, false)?;
                    return Ok(3);
                }
                let f_bit = (vps[0] | sps[0] | pps[0]) & 0x80;
                let tid = (vps[1] & 7).min(sps[1] & 7).min(pps[1] & 7).max(1);
                self.emit_aggregate(sink, &[f_bit | (48 << 1), tid], &[vps, sps, pps], ts)?;
            }
        }
        Ok(1)
    }

    /// FU-A (H.264) or FU (H.265) fragmentation.
    fn emit_fragments<S: PacketSink>(
        &mut self,
        sink: &mut S,
        codec: VideoCodec,
        nal: &[u8],
        timestamp: u32,
        last_nal: bool,
    ) -> Result<usize, PacketizeError> {
        let (prefix, prefix_len, nal_header_len, fu_type) = match codec {
            VideoCodec::H265 => {
                if nal.len() <= 2 {
                    self.emit_single(sink, nal, timestamp, last_nal)?;
                    return Ok(1);
                }
                let prefix = [(nal[0] & 0x81) | (49 << 1), nal[1]];
                (prefix, 2, 2, (nal[0] >> 1) & 0x3F)
            }
            VideoCodec::H264 => ([(nal[0] & 0xE0) | 28, 0], 1, 1, nal[0] & 0x1F),
        };
        let fu_len = prefix_len + 1;
        let max_fragment = self.effective_max_payload() - fu_len;
        let mut chunks = nal[nal_header_len..].chunks(max_fragment).peekable();
        let mut count = 0;
        while let Some(chunk) = chunks.next() {
            let end = chunks.peek().is_none();
            let mut fu_header = fu_type;
            if count == 0 {
                fu_header |= 0x80; // S
            }
            if end {
                fu_header |= 0x40; // E
            }
            self.emit(
                sink,
                last_nal && end,
                timestamp,
                fu_len + chunk.len(),
                |p| {
                    p[..prefix_len].copy_from_slice(&prefix[..prefix_len]);
                    p[prefix_len] = fu_header;
                    p[fu_len..].copy_from_slice(chunk);
                },
            )?;
            count += 1;
        }
        Ok(count)
    }

    /// Packetizes a frame into `sink` and returns the number of packets. A
    /// frame without any NAL unit yields `Ok(0)`. `now_ms` is the monotonic
    /// media clock, used to extrapolate sender reports.
    pub fn packetize<S: PacketSink>(
        &mut self,
        frame: &VideoFrame<'_>,
        now_ms: u64,
        sink: &mut S,
    ) -> Result<usize, PacketizeError> {
        if frame.data.is_empty() {
            return Err(PacketizeError::EmptyFrame);
        }
        let mut nals = nal_units(frame.data, frame.format);
        let Some(mut nal) = nals.next() else {
            return Ok(0);
        };
        let mut count = 0;
        if frame.sends_parameter_sets() {
            count += self.emit_parameter_sets(sink, frame)?;
        }
        let max = self.effective_max_payload();
        loop {
            let next = nals.next();
            let last = next.is_none();
            if nal.len() <= max {
                self.emit_single(sink, nal, frame.rtp_timestamp, last)?;
                count += 1;
            } else {
                count += self.emit_fragments(sink, frame.codec, nal, frame.rtp_timestamp, last)?;
            }
            match next {
                Some(n) => nal = n,
                None => break,
            }
        }
        self.last_rtp_ms = now_ms;
        Ok(count)
    }

    /// Packetizes one Opus frame. Audio packets carry no header extensions and
    /// the marker bit is set on the first packet of the stream only.
    pub fn packetize_audio<S: PacketSink>(
        &mut self,
        payload: &[u8],
        rtp_timestamp: u32,
        now_ms: u64,
        sink: &mut S,
    ) -> Result<(), PacketizeError> {
        if payload.is_empty() {
            return Err(PacketizeError::EmptyFrame);
        }
        if payload.len() > MAX_AUDIO_PAYLOAD {
            return Err(PacketizeError::PayloadTooLarge);
        }
        let header = [
            0x80,
            (u8::from(self.packets_sent == 0) << 7) | (self.payload_type & 0x7F),
        ];
        let (seq, ssrc) = (self.seq, self.ssrc);
        let taken = sink.write_packet(RTP_HEADER_LEN + payload.len(), |p| {
            p[..2].copy_from_slice(&header);
            wr_be16(&mut p[2..], seq);
            wr_be32(&mut p[4..], rtp_timestamp);
            wr_be32(&mut p[8..], ssrc);
            p[RTP_HEADER_LEN..].copy_from_slice(payload);
        });
        if !taken {
            return Err(PacketizeError::SinkFull);
        }
        self.seq = self.seq.wrapping_add(1);
        self.packets_sent = self.packets_sent.wrapping_add(1);
        self.octets_sent = self.octets_sent.wrapping_add(payload.len() as u32);
        self.last_rtp_ts = rtp_timestamp;
        self.last_rtp_ms = now_ms;
        Ok(())
    }

    /// Exact number of packets [`packetize`](Self::packetize) will produce, so
    /// that a frame can be admitted to a queue atomically.
    pub fn packet_count(&self, frame: &VideoFrame<'_>) -> u32 {
        let mut nals = nal_units(frame.data, frame.format);
        let Some(first) = nals.next() else {
            return 0;
        };
        let max = self.effective_max_payload();
        if max <= 3 {
            return u32::MAX;
        }
        let mut total = 0u64;
        if frame.sends_parameter_sets() {
            total += match frame.codec {
                VideoCodec::H264 => {
                    if 1 + 2 + frame.sps.len() + 2 + frame.pps.len() <= max {
                        1
                    } else {
                        2
                    }
                }
                VideoCodec::H265 => {
                    let sets = [frame.vps, frame.sps, frame.pps];
                    let len = 2 + sets.iter().map(|s| 2 + s.len()).sum::<usize>();
                    if len <= max && sets.iter().all(|s| s.len() >= 2) {
                        1
                    } else {
                        3
                    }
                }
            };
        }
        for nal in std::iter::once(first).chain(nals) {
            total += if nal.len() <= max {
                1
            } else {
                match frame.codec {
                    VideoCodec::H264 => (nal.len() - 1).div_ceil(max - 2) as u64,
                    VideoCodec::H265 if nal.len() <= 2 => 1,
                    VideoCodec::H265 => (nal.len() - 2).div_ceil(max - 3) as u64,
                }
            };
        }
        u32::try_from(total).unwrap_or(u32::MAX)
    }
}

/// Builds an RFC 4588 retransmission of the unencrypted packet `original`
/// whose header (including extensions) is `header_len` bytes long.
/// `transport_cc` is the offset and new value of the transport-wide sequence
/// number. Returns the packet length, or `None` if `header_len` is implausible
/// or `out` is too small.
pub fn build_rtx_packet(
    original: &[u8],
    header_len: usize,
    rtx_payload_type: u8,
    rtx_ssrc: u32,
    rtx_seq: u16,
    transport_cc: Option<(usize, u16)>,
    out: &mut [u8],
) -> Option<usize> {
    if header_len < RTP_HEADER_LEN || header_len > original.len() {
        return None;
    }
    let len = original.len() + 2;
    let out = out.get_mut(..len)?;
    let (header, payload) = original.split_at(header_len);
    out[..header_len].copy_from_slice(header);
    out[1] = (header[1] & 0x80) | (rtx_payload_type & 0x7F);
    wr_be16(&mut out[2..], rtx_seq);
    wr_be32(&mut out[8..], rtx_ssrc);
    if let Some((offset, seq)) = transport_cc
        && offset >= RTP_HEADER_LEN + 4
        && offset.checked_add(2).is_some_and(|end| end <= header_len)
    {
        wr_be16(&mut out[offset..], seq);
    }
    wr_be16(&mut out[header_len..], rd_be16(&header[2..]));
    out[header_len + 2..].copy_from_slice(payload);
    Some(len)
}
