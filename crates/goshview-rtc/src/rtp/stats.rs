//! Reception statistics for receiver reports (RFC 3550 appendix A).

use super::rtcp::{ReportBlock, SenderReport};

const MAX_DROPOUT: u16 = 3000;
const MAX_MISORDER: u16 = 100;

/// Statistics of one received media stream. Retransmissions arrive on their
/// own SSRC and are not fed here.
#[derive(Debug, Clone)]
pub struct ReceptionStats {
    clock_rate_hz: u32,
    started: bool,
    base_seq: u16,
    max_seq: u16,
    cycles: u32,
    bad_seq: Option<u16>,
    received: u64,
    expected_prior: u64,
    received_prior: u64,
    transit: Option<u32>,
    /// Jitter scaled by 16.
    jitter: u32,
    last_sr: Option<(u32, u64)>,
}

impl ReceptionStats {
    /// `clock_rate_hz` is the RTP clock: 90000 for video, 48000 for Opus.
    pub fn new(clock_rate_hz: u32) -> Self {
        Self {
            clock_rate_hz,
            started: false,
            base_seq: 0,
            max_seq: 0,
            cycles: 0,
            bad_seq: None,
            received: 0,
            expected_prior: 0,
            received_prior: 0,
            transit: None,
            jitter: 0,
            last_sr: None,
        }
    }

    fn restart(&mut self, seq: u16) {
        *self = Self {
            started: true,
            base_seq: seq,
            max_seq: seq,
            last_sr: self.last_sr,
            ..Self::new(self.clock_rate_hz)
        };
    }

    pub fn on_packet(&mut self, seq: u16, rtp_timestamp: u32, arrival_us: u64) {
        let delta = seq.wrapping_sub(self.max_seq);
        if !self.started {
            self.restart(seq);
        } else if delta < MAX_DROPOUT {
            if seq < self.max_seq {
                self.cycles = self.cycles.wrapping_add(1 << 16);
            }
            self.max_seq = seq;
        } else if delta <= u16::MAX - MAX_MISORDER {
            if self.bad_seq != Some(seq) {
                self.bad_seq = Some(seq.wrapping_add(1));
                return;
            }
            self.restart(seq);
        }
        self.received += 1;

        let rate = u64::from(self.clock_rate_hz);
        let arrival = (arrival_us / 1_000_000)
            .wrapping_mul(rate)
            .wrapping_add(arrival_us % 1_000_000 * rate / 1_000_000) as u32;
        let transit = arrival.wrapping_sub(rtp_timestamp);
        if let Some(previous) = self.transit {
            let d = (transit.wrapping_sub(previous) as i32).unsigned_abs();
            let decay = self.jitter.wrapping_add(8) >> 4;
            self.jitter = self.jitter.saturating_add(d).saturating_sub(decay);
        }
        self.transit = Some(transit);
    }

    pub fn on_sender_report(&mut self, sr: &SenderReport, now_us: u64) {
        self.last_sr = Some((sr.lsr(), now_us));
    }

    fn expected(&self) -> u64 {
        u64::from(self.cycles) + u64::from(self.max_seq) + 1 - u64::from(self.base_seq)
    }

    pub fn packets_received(&self) -> u64 {
        self.received
    }

    /// Expected minus received; duplicates can make it negative.
    pub fn packets_lost(&self) -> i64 {
        if self.started {
            self.expected() as i64 - self.received as i64
        } else {
            0
        }
    }

    /// The block describing stream `ssrc`, or `None` before its first packet.
    /// Each call starts a new interval for the loss fraction.
    pub fn report_block(&mut self, ssrc: u32, now_us: u64) -> Option<ReportBlock> {
        if !self.started {
            return None;
        }
        let expected = self.expected();
        let expected_interval = expected.saturating_sub(self.expected_prior);
        let received_interval = self.received - self.received_prior;
        self.expected_prior = expected;
        self.received_prior = self.received;
        let lost_interval = expected_interval.saturating_sub(received_interval);
        let fraction_lost = (lost_interval << 8)
            .checked_div(expected_interval)
            .map_or(0, |f| f.min(255) as u8);
        let (lsr, dlsr) = self.last_sr.map_or((0, 0), |(lsr, at)| {
            let elapsed = u128::from(now_us.saturating_sub(at));
            let dlsr = elapsed * 65536 / 1_000_000;
            (lsr, u32::try_from(dlsr).unwrap_or(u32::MAX))
        });
        Some(ReportBlock {
            ssrc,
            fraction_lost,
            cumulative_lost: self.packets_lost().clamp(-0x80_0000, 0x7F_FFFF) as i32,
            highest_seq: self.cycles.wrapping_add(u32::from(self.max_seq)),
            jitter: self.jitter >> 4,
            lsr,
            dlsr,
        })
    }
}
