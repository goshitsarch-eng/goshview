//! RTCP (RFC 3550, RFC 4585, RFC 5104): the host's sender report and compound
//! parser, ported from TailRTC's `rtp_rtcp.c`, and the receiver report, NACK,
//! PLI, FIR and sender report parsing a viewer needs.
//!
//! Transport-wide congestion control feedback is built in `bwe`; the parser
//! here only hands it over.

use super::packetizer::RtpSender;
use crate::wire::{rd_be16, rd_be32, wr_be16, wr_be32};

/// Most sequence numbers collected from one compound packet's NACKs.
pub const MAX_NACK_SEQS: usize = 256;
/// Length of a sender report without report blocks.
pub const SENDER_REPORT_LEN: usize = 28;

const NTP_UNIX_EPOCH_DELTA: u64 = 2_208_988_800;
const REPORT_BLOCK_LEN: usize = 24;

const PT_SR: u8 = 200;
const PT_RR: u8 = 201;
const PT_RTPFB: u8 = 205;
const PT_PSFB: u8 = 206;
const FMT_NACK: u8 = 1;
const FMT_TRANSPORT_CC: u8 = 15;
const FMT_PLI: u8 = 1;
const FMT_FIR: u8 = 4;

/// One packet of a compound RTCP datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtcpPacket<'a> {
    /// Report count or feedback message type, depending on `packet_type`.
    pub count: u8,
    pub packet_type: u8,
    /// The whole packet, header included.
    pub data: &'a [u8],
}

/// Iterator returned by [`rtcp_packets`].
#[derive(Debug, Clone)]
pub struct RtcpPackets<'a> {
    rest: &'a [u8],
}

/// Splits a compound datagram, stopping at the first header that is malformed
/// or runs past the end.
pub fn rtcp_packets(data: &[u8]) -> RtcpPackets<'_> {
    RtcpPackets { rest: data }
}

impl<'a> Iterator for RtcpPackets<'a> {
    type Item = RtcpPacket<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.rest;
        if rest.len() < 4 || rest[0] >> 6 != 2 {
            self.rest = &[];
            return None;
        }
        let len = (usize::from(rd_be16(&rest[2..])) + 1) * 4;
        let Some((data, tail)) = rest.split_at_checked(len) else {
            self.rest = &[];
            return None;
        };
        self.rest = tail;
        Some(RtcpPacket {
            count: data[0] & 0x1F,
            packet_type: data[1],
            data,
        })
    }
}

/// Duplicate suppression for FIR commands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FirState {
    last_seq: Option<u8>,
}

/// What a compound packet asked of the sender of one media stream.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RtcpEvents<'a> {
    pub got_rr: bool,
    pub got_pli: bool,
    pub got_fir: bool,
    pub got_nack: bool,
    /// Round trip time from a report block's LSR and DLSR.
    pub rtt_ms: Option<f64>,
    /// At most [`MAX_NACK_SEQS`] entries.
    pub nack_seqs: Vec<u16>,
    /// A transport-wide-cc feedback packet, header included, for `bwe`.
    pub transport_cc: Option<&'a [u8]>,
}

fn ntp_from_unix_us(now_us_unix: u64) -> (u64, u64) {
    let seconds = (now_us_unix / 1_000_000) + NTP_UNIX_EPOCH_DELTA;
    (seconds, now_us_unix % 1_000_000)
}

/// Parses a decrypted compound packet received by the sender of `local_ssrc`.
/// `now_us_unix` is wall clock time, the clock sender reports were built from.
pub fn parse_compound<'a>(
    data: &'a [u8],
    local_ssrc: u32,
    now_us_unix: u64,
    fir: &mut FirState,
) -> RtcpEvents<'a> {
    let mut ev = RtcpEvents::default();
    if data.len() < 8 {
        return ev;
    }
    for packet in rtcp_packets(data) {
        let pkt = packet.data;
        match (packet.packet_type, packet.count) {
            (PT_RR, count) if pkt.len() >= 8 => {
                ev.got_rr = true;
                let blocks = pkt[8..].as_chunks::<REPORT_BLOCK_LEN>().0;
                for block in blocks.iter().take(usize::from(count)) {
                    let lsr = rd_be32(&block[16..]);
                    if rd_be32(block) != local_ssrc || lsr == 0 {
                        continue;
                    }
                    let dlsr = rd_be32(&block[20..]);
                    let (seconds, usec) = ntp_from_unix_us(now_us_unix);
                    let now_mid =
                        (((seconds & 0xFFFF) << 16) | (((usec << 16) / 1_000_000) & 0xFFFF)) as u32;
                    let rtt = now_mid.wrapping_sub(lsr).wrapping_sub(dlsr);
                    if rtt < 0x8000_0000 {
                        // A zero result means "not measured".
                        ev.rtt_ms = (rtt > 0).then(|| (f64::from(rtt) / 65536.0) * 1000.0);
                    }
                }
            }
            (PT_RTPFB, FMT_NACK) if pkt.len() >= 16 => {
                if rd_be32(&pkt[8..]) != local_ssrc {
                    continue;
                }
                ev.got_nack = true;
                let mut push = |seq| {
                    if ev.nack_seqs.len() < MAX_NACK_SEQS {
                        ev.nack_seqs.push(seq);
                    }
                };
                for fci in pkt[12..].as_chunks::<4>().0 {
                    let pid = rd_be16(fci);
                    let blp = rd_be16(&fci[2..]);
                    push(pid);
                    for bit in 0..16u16 {
                        if blp & (1 << bit) != 0 {
                            push(pid.wrapping_add(1 + bit));
                        }
                    }
                }
            }
            (PT_RTPFB, FMT_TRANSPORT_CC) if pkt.len() >= 20 => ev.transport_cc = Some(pkt),
            (PT_PSFB, FMT_PLI) if pkt.len() >= 12 && rd_be32(&pkt[8..]) == local_ssrc => {
                ev.got_pli = true;
            }
            (PT_PSFB, FMT_FIR) if pkt.len() >= 20 => {
                for fci in pkt[12..].as_chunks::<8>().0 {
                    if rd_be32(fci) == local_ssrc && fir.last_seq != Some(fci[4]) {
                        ev.got_fir = true;
                        fir.last_seq = Some(fci[4]);
                    }
                }
            }
            _ => {}
        }
    }
    ev
}

impl RtpSender {
    /// Writes a sender report for a stream with the given RTP clock rate and
    /// returns its length. The RTP timestamp is extrapolated to `now_ms` from
    /// the media clock anchor, or else from the last frame sent.
    pub fn build_sender_report(
        &self,
        clock_rate_hz: u32,
        now_us_unix: u64,
        now_ms: u64,
        out: &mut [u8],
    ) -> Option<usize> {
        if clock_rate_hz == 0 {
            return None;
        }
        let out = out.get_mut(..SENDER_REPORT_LEN)?;
        let (seconds, usec) = ntp_from_unix_us(now_us_unix);
        let ticks =
            |elapsed_ms: u64| (elapsed_ms.wrapping_mul(u64::from(clock_rate_hz)) / 1000) as u32;
        let rtp_ts = if self.clock_ms > 0 && now_ms >= self.clock_ms {
            self.clock_rtp_ts
                .wrapping_add(ticks(now_ms - self.clock_ms))
        } else if self.last_rtp_ms > 0 && now_ms > self.last_rtp_ms {
            self.last_rtp_ts
                .wrapping_add(ticks(now_ms - self.last_rtp_ms))
        } else {
            self.last_rtp_ts
        };
        out[0] = 0x80;
        out[1] = PT_SR;
        wr_be16(&mut out[2..], 6);
        wr_be32(&mut out[4..], self.ssrc);
        wr_be32(&mut out[8..], seconds as u32);
        wr_be32(&mut out[12..], ((usec << 32) / 1_000_000) as u32);
        wr_be32(&mut out[16..], rtp_ts);
        wr_be32(&mut out[20..], self.packets_sent);
        wr_be32(&mut out[24..], self.octets_sent);
        Some(SENDER_REPORT_LEN)
    }
}

/// The sender information of a sender report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenderReport {
    pub ssrc: u32,
    /// 64-bit NTP timestamp.
    pub ntp: u64,
    pub rtp_timestamp: u32,
    pub packet_count: u32,
    pub octet_count: u32,
}

impl SenderReport {
    /// The middle 32 bits of the NTP time, echoed back as LSR.
    pub fn lsr(&self) -> u32 {
        (self.ntp >> 16) as u32
    }
}

/// The sender reports contained in a compound packet.
pub fn sender_reports(data: &[u8]) -> impl Iterator<Item = SenderReport> + '_ {
    rtcp_packets(data)
        .filter(|p| p.packet_type == PT_SR && p.data.len() >= SENDER_REPORT_LEN)
        .map(|p| {
            let d = p.data;
            SenderReport {
                ssrc: rd_be32(&d[4..]),
                ntp: (u64::from(rd_be32(&d[8..])) << 32) | u64::from(rd_be32(&d[12..])),
                rtp_timestamp: rd_be32(&d[16..]),
                packet_count: rd_be32(&d[20..]),
                octet_count: rd_be32(&d[24..]),
            }
        })
}

/// One reception report block.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReportBlock {
    /// The stream being reported on.
    pub ssrc: u32,
    /// Loss since the previous report, in 1/256.
    pub fraction_lost: u8,
    /// Sent as a signed 24-bit value and clamped to that range.
    pub cumulative_lost: i32,
    /// Sequence number cycles in the upper half.
    pub highest_seq: u32,
    /// Interarrival jitter in RTP timestamp units.
    pub jitter: u32,
    pub lsr: u32,
    /// Delay since the last sender report, in 1/65536 s.
    pub dlsr: u32,
}

/// Writes the 4-byte header of a `len`-byte packet.
fn write_header(out: &mut [u8], count: u8, packet_type: u8, len: usize) -> Option<()> {
    let words = u16::try_from(len / 4 - 1).ok()?;
    out[0] = 0x80 | count;
    out[1] = packet_type;
    wr_be16(&mut out[2..], words);
    Some(())
}

/// Writes a receiver report with up to 31 blocks and returns its length.
pub fn build_receiver_report(
    sender_ssrc: u32,
    blocks: &[ReportBlock],
    out: &mut [u8],
) -> Option<usize> {
    if blocks.len() > 31 {
        return None;
    }
    let len = 8 + blocks.len() * REPORT_BLOCK_LEN;
    let out = out.get_mut(..len)?;
    write_header(out, blocks.len() as u8, PT_RR, len)?;
    wr_be32(&mut out[4..], sender_ssrc);
    let slots = out[8..].as_chunks_mut::<REPORT_BLOCK_LEN>().0;
    for (block, dst) in blocks.iter().zip(slots) {
        let lost = block.cumulative_lost.clamp(-0x80_0000, 0x7F_FFFF) as u32 & 0xFF_FFFF;
        wr_be32(dst, block.ssrc);
        wr_be32(&mut dst[4..], (u32::from(block.fraction_lost) << 24) | lost);
        wr_be32(&mut dst[8..], block.highest_seq);
        wr_be32(&mut dst[12..], block.jitter);
        wr_be32(&mut dst[16..], block.lsr);
        wr_be32(&mut dst[20..], block.dlsr);
    }
    Some(len)
}

/// Writes a generic NACK for `seqs`, given in sequence order, and returns its
/// length. `None` if `seqs` is empty or `out` is too small (12 bytes plus at
/// most 4 per sequence number).
pub fn build_nack(
    sender_ssrc: u32,
    media_ssrc: u32,
    seqs: &[u16],
    out: &mut [u8],
) -> Option<usize> {
    if seqs.is_empty() {
        return None;
    }
    let mut len = 12;
    let mut rest = seqs;
    while let Some((&pid, mut tail)) = rest.split_first() {
        let mut blp = 0u16;
        while let Some((&seq, next)) = tail.split_first() {
            match seq.wrapping_sub(pid) {
                0 => {}
                delta @ 1..=16 => blp |= 1 << (delta - 1),
                _ => break,
            }
            tail = next;
        }
        let fci = out.get_mut(len..len + 4)?;
        wr_be16(fci, pid);
        wr_be16(&mut fci[2..], blp);
        len += 4;
        rest = tail;
    }
    write_header(out, FMT_NACK, PT_RTPFB, len)?;
    wr_be32(&mut out[4..], sender_ssrc);
    wr_be32(&mut out[8..], media_ssrc);
    Some(len)
}

/// Writes a picture loss indication and returns its length.
pub fn build_pli(sender_ssrc: u32, media_ssrc: u32, out: &mut [u8]) -> Option<usize> {
    let out = out.get_mut(..12)?;
    write_header(out, FMT_PLI, PT_PSFB, 12)?;
    wr_be32(&mut out[4..], sender_ssrc);
    wr_be32(&mut out[8..], media_ssrc);
    Some(12)
}

/// Writes a full intra request and returns its length. `command_seq` must
/// change for each new request and stay the same when repeating one.
pub fn build_fir(
    sender_ssrc: u32,
    media_ssrc: u32,
    command_seq: u8,
    out: &mut [u8],
) -> Option<usize> {
    let out = out.get_mut(..20)?;
    out.fill(0);
    write_header(out, FMT_FIR, PT_PSFB, 20)?;
    wr_be32(&mut out[4..], sender_ssrc);
    // The "media source" field stays 0 (RFC 5104 4.3.1.2); the target is in
    // the FCI entry.
    wr_be32(&mut out[12..], media_ssrc);
    out[16] = command_seq;
    Some(20)
}
