//! The viewer's video receive path: RTX unwrapping, reordering, reassembly and
//! the feedback (NACK, keyframe requests, reception report) to send back.

use std::collections::VecDeque;

use super::depacketizer::{AccessUnit, Depacketizer};
use super::header::{PlayoutDelay, RtpPacket};
use super::jitter::{Insert, JitterBuffer, JitterConfig};
use super::rtcp::{ReportBlock, SenderReport};
use super::stats::ReceptionStats;
use crate::VideoCodec;

/// Frames held for a caller that is not draining them.
const MAX_READY_FRAMES: usize = 64;
/// Longer than the host's 300 ms keyframe debounce.
const MIN_KEYFRAME_INTERVAL_US: u64 = 350_000;
/// Silence in the middle of a frame after which its tail is presumed lost.
const MIN_STALL_US: u64 = 300_000;
/// Longest wait for a reordered packet when nothing gets retransmitted.
const NO_RTX_WAIT_US: u64 = 50_000;
const VIDEO_CLOCK_HZ: u32 = 90_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoReceiverConfig {
    pub codec: VideoCodec,
    pub payload_type: u8,
    /// Media SSRC from the SDP; `None` takes the first one seen.
    pub ssrc: Option<u32>,
    /// Without RTX nothing is retransmitted, so no NACKs are sent and gaps
    /// are abandoned quickly.
    pub rtx_payload_type: Option<u8>,
    /// `None` accepts any SSRC carrying the RTX payload type.
    pub rtx_ssrc: Option<u32>,
    pub playout_delay_ext_id: Option<u8>,
    pub jitter: JitterConfig,
}

impl VideoReceiverConfig {
    pub fn new(codec: VideoCodec, payload_type: u8) -> Self {
        Self {
            codec,
            payload_type,
            ssrc: None,
            rtx_payload_type: None,
            rtx_ssrc: None,
            playout_delay_ext_id: None,
            jitter: JitterConfig::default(),
        }
    }
}

/// RTCP feedback due, addressed to the media SSRC.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Feedback {
    /// For [`build_nack`](super::rtcp::build_nack).
    pub nacks: Vec<u16>,
    /// Send a PLI.
    pub request_keyframe: bool,
}

impl Feedback {
    pub fn is_empty(&self) -> bool {
        self.nacks.is_empty() && !self.request_keyframe
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoReceiverStats {
    /// Media and retransmission packets.
    pub packets: u64,
    pub payload_bytes: u64,
    pub retransmissions: u64,
    pub frames: u64,
    pub nacked: u64,
    pub keyframe_requests: u64,
}

#[derive(Debug, Clone)]
pub struct VideoReceiver {
    config: VideoReceiverConfig,
    ssrc: Option<u32>,
    jitter: JitterBuffer,
    depacketizer: Depacketizer,
    reception: ReceptionStats,
    frames: VecDeque<AccessUnit>,
    last_packet_us: Option<u64>,
    last_request_us: Option<u64>,
    playout_delay: Option<PlayoutDelay>,
    stats: VideoReceiverStats,
}

impl VideoReceiver {
    pub fn new(config: VideoReceiverConfig) -> Self {
        let mut jitter = config.jitter;
        if config.rtx_payload_type.is_none() {
            jitter.max_nacks = 0;
            jitter.max_wait_us = jitter.max_wait_us.min(NO_RTX_WAIT_US);
        }
        Self {
            config,
            ssrc: config.ssrc,
            jitter: JitterBuffer::new(jitter),
            depacketizer: Depacketizer::new(config.codec),
            reception: ReceptionStats::new(VIDEO_CLOCK_HZ),
            frames: VecDeque::new(),
            last_packet_us: None,
            last_request_us: None,
            playout_delay: None,
            stats: VideoReceiverStats::default(),
        }
    }

    /// The media SSRC, once known; feedback and reports name it.
    pub fn ssrc(&self) -> Option<u32> {
        self.ssrc
    }

    pub fn stats(&self) -> VideoReceiverStats {
        self.stats
    }

    /// The most recent playout delay the sender asked for.
    pub fn playout_delay(&self) -> Option<PlayoutDelay> {
        self.playout_delay
    }

    pub fn set_rtt_us(&mut self, rtt_us: u64) {
        self.jitter.set_rtt_us(rtt_us);
    }

    /// Withholds frames until a keyframe arrives, asking for one, for example
    /// after a decoder error.
    pub fn request_keyframe(&mut self) {
        self.frames.clear();
        self.depacketizer.request_keyframe();
    }

    /// Takes a decrypted packet. Returns `false` if it belongs to another
    /// stream. Follow with [`next_frame`](Self::next_frame).
    pub fn handle_rtp(&mut self, packet: &RtpPacket<'_>, now_us: u64) -> bool {
        let pt = packet.payload_type;
        let (packet, retransmission) =
            if pt == self.config.payload_type && self.ssrc.is_none_or(|s| s == packet.ssrc) {
                self.ssrc = Some(packet.ssrc);
                self.reception
                    .on_packet(packet.seq, packet.timestamp, now_us);
                (*packet, false)
            } else if Some(pt) == self.config.rtx_payload_type
                && self.config.rtx_ssrc.is_none_or(|s| s == packet.ssrc)
            {
                let Some(original) = self
                    .ssrc
                    .and_then(|ssrc| packet.unwrap_rtx(ssrc, self.config.payload_type))
                else {
                    return true;
                };
                self.stats.retransmissions += 1;
                (original, true)
            } else {
                return false;
            };
        self.stats.packets += 1;
        self.stats.payload_bytes += packet.payload.len() as u64;
        self.last_packet_us = Some(now_us);
        if let Some(id) = self.config.playout_delay_ext_id
            && let Some(delay) = packet.playout_delay(id)
        {
            self.playout_delay = Some(delay);
        }
        let inserted = self.jitter.insert(
            packet.seq,
            packet.timestamp,
            packet.marker,
            packet.payload,
            retransmission,
            now_us,
        );
        if matches!(inserted, Insert::Overflow | Insert::Restarted) {
            self.depacketizer.notify_loss();
        }
        self.drain();
        true
    }

    /// Moves every in-order packet into the depacketizer.
    fn drain(&mut self) {
        while let Some(p) = self.jitter.pop() {
            let Some(frame) = self
                .depacketizer
                .push(p.seq, p.timestamp, p.marker, p.payload)
            else {
                continue;
            };
            if self.frames.len() >= MAX_READY_FRAMES {
                // Dropping frames breaks the reference chain.
                self.frames.clear();
                if !frame.keyframe {
                    self.depacketizer.request_keyframe();
                    continue;
                }
            }
            self.stats.frames += 1;
            self.frames.push_back(frame);
        }
    }

    /// The next frame to decode, in order.
    pub fn next_frame(&mut self) -> Option<AccessUnit> {
        self.frames.pop_front()
    }

    fn keyframe_interval_us(&self) -> u64 {
        MIN_KEYFRAME_INTERVAL_US.max(self.jitter.rtt_us().saturating_mul(2))
    }

    fn stall_deadline_us(&self) -> Option<u64> {
        let stall = MIN_STALL_US.max(self.jitter.rtt_us().saturating_mul(3));
        self.last_packet_us
            .filter(|_| self.depacketizer.is_assembling())
            .map(|t| t.saturating_add(stall))
    }

    /// Runs the timers and returns the feedback to send now.
    pub fn poll(&mut self, now_us: u64) -> Feedback {
        let jitter = self.jitter.poll(now_us);
        if jitter.gave_up {
            self.depacketizer.notify_loss();
            self.drain();
        }
        let stalled = self.stall_deadline_us().is_some_and(|t| now_us >= t);
        let wanted = stalled
            || (self.last_packet_us.is_some()
                && self.depacketizer.needs_keyframe()
                && !self.depacketizer.may_complete_keyframe());
        let due = self
            .last_request_us
            .is_none_or(|t| now_us >= t.saturating_add(self.keyframe_interval_us()));
        let request_keyframe = wanted && due;
        if request_keyframe {
            self.last_request_us = Some(now_us);
            self.stats.keyframe_requests += 1;
        }
        self.stats.nacked += jitter.nacks.len() as u64;
        Feedback {
            nacks: jitter.nacks,
            request_keyframe,
        }
    }

    /// When [`poll`](Self::poll) should next be called, if no packet arrives
    /// first. A time in the past means now.
    pub fn next_timeout_us(&self) -> Option<u64> {
        let keyframe_due = self
            .last_request_us
            .map_or(0, |t| t.saturating_add(self.keyframe_interval_us()));
        let keyframe = if self.last_packet_us.is_some()
            && self.depacketizer.needs_keyframe()
            && !self.depacketizer.may_complete_keyframe()
        {
            Some(keyframe_due)
        } else {
            self.stall_deadline_us().map(|t| t.max(keyframe_due))
        };
        self.jitter
            .next_timeout_us()
            .into_iter()
            .chain(keyframe)
            .min()
    }

    pub fn handle_sender_report(&mut self, sr: &SenderReport, now_us: u64) {
        if self.ssrc == Some(sr.ssrc) {
            self.reception.on_sender_report(sr, now_us);
        }
    }

    /// The block to put in the next receiver report.
    pub fn report_block(&mut self, now_us: u64) -> Option<ReportBlock> {
        self.reception.report_block(self.ssrc?, now_us)
    }
}
