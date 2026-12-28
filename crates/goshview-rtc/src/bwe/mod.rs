//! Congestion control: transport-wide-cc feedback, the trendline delay
//! estimator and the loss and rate controllers.
//!
//! The sending side owns a [`BandwidthEstimator`]; the receiving side owns a
//! [`TwccFeedbackGenerator`], which produces the RTCP packets the estimator
//! consumes (a job the browser did for TailRemote).
//!
//! Nothing here does I/O or reads a clock. Times are microseconds from a
//! monotonic clock that starts at or above zero; zero doubles as "never" in
//! several places, as it does in the C original.
//!
//! The estimator is a port of `tailrtc/src/bwe.c` and `tailrtc/src/bwe/*.h`
//! and computes the same numbers, so keep the order of floating-point
//! operations when editing it.

mod aimd;
mod estimator;
mod feedback;
mod generator;
mod loss;
mod owd;
mod rate;
mod trend;

#[cfg(test)]
mod golden;
#[cfg(test)]
mod tests;

pub use feedback::{FeedbackError, MAX_STATUS_COUNT, PacketStatus, TransportFeedback};
pub use generator::{
    DEFAULT_FEEDBACK_INTERVAL_US, DEFAULT_MAX_FEEDBACK_LEN, TwccFeedbackGenerator,
};

use rate::{RateWindow, clamp_u32};
use trend::Trendline;

const DEFAULT_MIN_BPS: u32 = 300_000;
const DEFAULT_MAX_BPS: u32 = 25_000_000;
const START_BPS: f64 = 4_000_000.0;

/// Sent packets remembered for matching against feedback.
const PKT_RING: usize = 4096;
const PKT_MASK: usize = PKT_RING - 1;
/// Span of sequence numbers for which the estimator remembers that a packet
/// has already been counted, even after it left the packet ring.
const FB_WIN: usize = 16384;
const FB_MASK: usize = FB_WIN - 1;

/// What the delay detector currently believes about the path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BandwidthUsage {
    #[default]
    Normal,
    Underuse,
    Overuse,
}

/// State of the delay-based rate controller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RateState {
    #[default]
    Increase,
    Hold,
    Decrease,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Report {
    #[default]
    None,
    Lost,
    Received,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct SentPacket {
    twcc_seq: u16,
    size_bytes: u16,
    valid: bool,
    reported: Report,
    loss_win_id: u32,
    send_time_us: i64,
}

/// Send-side bandwidth estimator driven by transport-wide-cc feedback.
#[derive(Clone, PartialEq)]
pub struct BandwidthEstimator {
    min_bps: u32,
    max_bps: u32,
    delay_target_bps: u32,
    loss_target_bps: u32,
    target_bps: u32,
    last_notified_bps: u32,
    last_notify_us: i64,

    sent_ring: Box<[SentPacket; PKT_RING]>,
    fb_reported: [u64; FB_WIN / 64],
    last_sent_seq: u16,
    has_sent_seq: bool,

    // Unwrapping of the 24-bit reference time (64 ms units).
    has_ref_time: bool,
    last_ref_time_24: u32,
    ref_time_base_us: i64,

    trend: Trendline,

    // AIMD rate controller.
    rate_state: RateState,
    last_rate_update_us: i64,
    last_overuse_us: i64,
    transient_overuse_since_us: i64,
    last_decrease_us: i64,
    fb_max_send_us: i64,
    has_fb_max_send: bool,
    had_overuse: bool,
    was_idle_alr: bool,
    idle_exit_us: i64,
    burst_ramp_until_us: i64,
    roam_pause_until_us: i64,
    last_pkt_recv_us: i64,
    last_pkt_send_us: i64,
    last_send_us: i64,
    sender_idle_gap_us: i64,
    last_pkt_seq: u16,
    overuse_ep_start_us: i64,
    overuse_ep_owd_us: i64,
    overuse_ep_min_owd_us: i64,
    overuse_ep_max_owd_us: i64,
    last_fb_min_owd_us: i64,
    overuse_ep_sent_bps: f64,
    last_delay_max_bps: u32,
    last_delay_max_us: i64,

    // Acknowledged bitrate (350 ms sliding window plus a 120 ms fast window).
    ack_window: RateWindow,
    acked_bps: f64,
    fast_acked_bps: f64,
    burst_delivery_bps: f64,

    // Relative one-way queuing delay (two-bucket windowed minimum).
    has_owd: bool,
    last_owd_us: i64,
    owd_win_cur_us: i64,
    owd_win_prev_us: i64,
    owd_win_start_us: i64,
    owd_anchor_us: i64,
    owd_anchor_sent_bps: f64,
    owd_anchor_acked_bps: f64,
    last_owd_change_us: i64,
    owd_floor_cur_us: i64,
    owd_floor_prev_us: i64,
    owd_floor_start_us: i64,
    owd_floor_ref_sent_bps: f64,
    owd_step_jump_us: i64,
    owd_floor_flat_epochs: i32,
    owd_base_dropped: bool,
    owd_drop_us: i64,
    qdelay_high_since_us: i64,
    qdelay_elev_since_us: i64,
    rev_shift_since_us: i64,
    rev_shift_owd_us: i64,
    rev_shift_rtt_ms: f64,
    last_min_q_ms: f64,
    qdelay_ms: f64,

    // Sent bitrate (350 ms sliding window, 20 ms buckets).
    sent_window: RateWindow,
    sent_bucket_start_us: i64,
    sent_bps: f64,

    // Loss-based controller.
    loss_win_id: u32,
    loss_win_recv: u32,
    loss_win_lost: u32,
    loss_win_start_us: i64,
    last_loss_decrease_us: i64,
    last_loss_rate: f64,

    // Propagation RTT (two-bucket windowed minimum, 0 while unmeasured).
    rtt_ms: f64,
    min_rtt_ms: f64,
    rtt_win_cur_ms: f64,
    rtt_win_prev_ms: f64,
    rtt_win_start_us: i64,
}

impl std::fmt::Debug for BandwidthEstimator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BandwidthEstimator")
            .field("target_bps", &self.target_bps)
            .field("delay_target_bps", &self.delay_target_bps)
            .field("loss_target_bps", &self.loss_target_bps)
            .field("rate_state", &self.rate_state)
            .field("bw_state", &self.trend.bw_state)
            .field("qdelay_ms", &self.qdelay_ms)
            .field("sent_bps", &self.sent_bps)
            .field("acked_bps", &self.acked_bps)
            .field("last_loss_rate", &self.last_loss_rate)
            .field("min_rtt_ms", &self.min_rtt_ms)
            .finish_non_exhaustive()
    }
}

impl Default for BandwidthEstimator {
    fn default() -> Self {
        Self::new(0, 0)
    }
}

impl BandwidthEstimator {
    /// Creates an estimator bounded to `min_bps..=max_bps`. Zero selects the
    /// default bound (300 kbit/s and 25 Mbit/s).
    pub fn new(min_bps: u32, max_bps: u32) -> Self {
        let min_bps = if min_bps > 0 {
            min_bps
        } else {
            DEFAULT_MIN_BPS
        };
        let max_bps = if max_bps > 0 {
            max_bps
        } else {
            DEFAULT_MAX_BPS
        }
        .max(min_bps);
        let start_bps = clamp_u32(START_BPS, min_bps, max_bps);
        let sent_ring = vec![SentPacket::default(); PKT_RING]
            .into_boxed_slice()
            .try_into()
            .expect("the slice has PKT_RING elements");

        Self {
            min_bps,
            max_bps,
            delay_target_bps: start_bps,
            loss_target_bps: max_bps,
            target_bps: start_bps,
            last_notified_bps: start_bps,
            last_notify_us: 0,
            sent_ring,
            fb_reported: [0; FB_WIN / 64],
            last_sent_seq: 0,
            has_sent_seq: false,
            has_ref_time: false,
            last_ref_time_24: 0,
            ref_time_base_us: 0,
            trend: Trendline::new(),
            rate_state: RateState::Increase,
            last_rate_update_us: 0,
            last_overuse_us: 0,
            transient_overuse_since_us: 0,
            last_decrease_us: 0,
            fb_max_send_us: 0,
            has_fb_max_send: false,
            had_overuse: false,
            was_idle_alr: false,
            idle_exit_us: 0,
            burst_ramp_until_us: 0,
            roam_pause_until_us: 0,
            last_pkt_recv_us: 0,
            last_pkt_send_us: 0,
            last_send_us: 0,
            sender_idle_gap_us: 0,
            last_pkt_seq: 0,
            overuse_ep_start_us: 0,
            overuse_ep_owd_us: 0,
            overuse_ep_min_owd_us: 0,
            overuse_ep_max_owd_us: 0,
            last_fb_min_owd_us: 0,
            overuse_ep_sent_bps: 0.0,
            last_delay_max_bps: 0,
            last_delay_max_us: 0,
            ack_window: RateWindow::default(),
            acked_bps: 0.0,
            fast_acked_bps: 0.0,
            burst_delivery_bps: 0.0,
            has_owd: false,
            last_owd_us: 0,
            owd_win_cur_us: 0,
            owd_win_prev_us: 0,
            owd_win_start_us: 0,
            owd_anchor_us: 0,
            owd_anchor_sent_bps: 0.0,
            owd_anchor_acked_bps: 0.0,
            last_owd_change_us: 0,
            owd_floor_cur_us: 0,
            owd_floor_prev_us: 0,
            owd_floor_start_us: 0,
            owd_floor_ref_sent_bps: 0.0,
            owd_step_jump_us: 0,
            owd_floor_flat_epochs: 0,
            owd_base_dropped: false,
            owd_drop_us: 0,
            qdelay_high_since_us: 0,
            qdelay_elev_since_us: 0,
            rev_shift_since_us: 0,
            rev_shift_owd_us: 0,
            rev_shift_rtt_ms: 0.0,
            last_min_q_ms: 0.0,
            qdelay_ms: 0.0,
            sent_window: RateWindow::default(),
            sent_bucket_start_us: 0,
            sent_bps: 0.0,
            loss_win_id: 1,
            loss_win_recv: 0,
            loss_win_lost: 0,
            loss_win_start_us: 0,
            last_loss_decrease_us: 0,
            last_loss_rate: 0.0,
            rtt_ms: 0.0,
            min_rtt_ms: 0.0,
            rtt_win_cur_ms: 0.0,
            rtt_win_prev_ms: 0.0,
            rtt_win_start_us: 0,
        }
    }

    /// Changes the bounds; zero leaves a bound as it is.
    ///
    /// This does not count as a notification. A caller that passes a changed
    /// [`target_bps`](Self::target_bps) on to the encoder follows up with
    /// [`mark_notified`](Self::mark_notified).
    pub fn set_limits(&mut self, min_bps: u32, max_bps: u32) {
        if min_bps > 0 {
            self.min_bps = min_bps;
        }
        if max_bps > 0 {
            self.max_bps = max_bps;
        }
        if self.max_bps < self.min_bps {
            self.max_bps = self.min_bps;
        }
        self.delay_target_bps = self.clamp_bps(f64::from(self.delay_target_bps));
        self.loss_target_bps = self.clamp_bps(f64::from(self.loss_target_bps));
        self.combine_targets();
    }

    /// Records that the current target was handed to the encoder outside of
    /// [`on_twcc_feedback`](Self::on_twcc_feedback).
    pub fn mark_notified(&mut self, now_us: i64) {
        self.last_notified_bps = self.target_bps;
        self.last_notify_us = now_us;
    }

    /// Cuts the target by a quarter, for when the encoder produced a frame too
    /// large to queue. Returns the new target if it went down; the caller
    /// passes it to the encoder.
    pub fn step_down(&mut self, now_us: i64) -> Option<u32> {
        let current = self.target_bps;
        // Three quarters of a u32 fits in a u32.
        let stepped = ((u64::from(current) * 3 / 4) as u32).max(self.min_bps);
        if stepped >= current {
            return None;
        }
        self.target_bps = stepped;
        self.delay_target_bps = self.delay_target_bps.min(stepped);
        self.loss_target_bps = self.loss_target_bps.min(stepped);
        self.mark_notified(now_us);
        Some(stepped)
    }

    /// Feeds a round-trip time measurement, in milliseconds. Values that are
    /// not finite and positive are ignored.
    pub fn on_rtt(&mut self, rtt_ms: f64, now_us: i64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        self.rtt_ms = rtt_ms;
        if self.rtt_win_cur_ms <= 0.0 {
            self.rtt_win_cur_ms = rtt_ms;
            self.rtt_win_prev_ms = rtt_ms;
            self.rtt_win_start_us = now_us;
        } else if now_us > 0 && self.rtt_win_start_us == 0 {
            self.rtt_win_start_us = now_us;
            if rtt_ms < self.rtt_win_cur_ms {
                self.rtt_win_cur_ms = rtt_ms;
            }
        } else if now_us > self.rtt_win_start_us && now_us - self.rtt_win_start_us >= 5_000_000 {
            if now_us - self.rtt_win_start_us >= 10_000_000 {
                self.rtt_win_prev_ms = rtt_ms;
            } else {
                self.rtt_win_prev_ms = self.rtt_win_cur_ms;
            }
            self.rtt_win_cur_ms = rtt_ms;
            self.rtt_win_start_us = now_us;
        } else if rtt_ms < self.rtt_win_cur_ms {
            self.rtt_win_cur_ms = rtt_ms;
        }
        self.min_rtt_ms =
            if self.rtt_win_prev_ms > 0.0 && self.rtt_win_prev_ms < self.rtt_win_cur_ms {
                self.rtt_win_prev_ms
            } else {
                self.rtt_win_cur_ms
            };
    }

    /// Feeds the round-trip time measured while connecting and, on a short
    /// path with no feedback yet, raises the starting bitrate. Returns the new
    /// target when it was raised.
    pub fn on_initial_rtt(&mut self, rtt_ms: f64) -> Option<u32> {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return None;
        }
        self.on_rtt(rtt_ms, self.last_rate_update_us);
        if rtt_ms >= 20.0 {
            return None;
        }
        if self.had_overuse || self.trend.num_deltas != 0 {
            return None;
        }
        let start_bps = if rtt_ms < 15.0 {
            if self.max_bps >= 30_000_000 {
                18_000_000.0
            } else {
                12_000_000.0
            }
        } else {
            10_000_000.0
        };
        let start_bps = self.clamp_bps(start_bps);
        if start_bps <= self.delay_target_bps {
            return None;
        }
        self.delay_target_bps = start_bps;
        self.combine_targets();
        self.last_notified_bps = self.target_bps;
        Some(self.target_bps)
    }

    /// Records a packet that left the socket carrying `twcc_seq`.
    pub fn on_packet_sent(&mut self, twcc_seq: u16, send_time_us: i64, size_bytes: u16) {
        self.sent_ring[usize::from(twcc_seq) & PKT_MASK] = SentPacket {
            twcc_seq,
            size_bytes,
            valid: true,
            reported: Report::None,
            loss_win_id: 0,
            send_time_us,
        };
        if self.last_send_us > 0
            && send_time_us > self.last_send_us
            && send_time_us - self.last_send_us >= owd::SILENCE_US
        {
            self.sender_idle_gap_us = send_time_us;
        }
        if send_time_us > self.last_send_us {
            self.last_send_us = send_time_us;
        }
        self.fb_bitmap_clear(twcc_seq);
        if !self.has_sent_seq || (twcc_seq.wrapping_sub(self.last_sent_seq) as i16) > 0 {
            self.has_sent_seq = true;
            self.last_sent_seq = twcc_seq;
        }
        self.sent_estimator_update(send_time_us, u32::from(size_bytes));
    }

    /// The bitrate the encoder and pacer should aim for.
    pub fn target_bps(&self) -> u32 {
        self.target_bps
    }

    pub fn min_bps(&self) -> u32 {
        self.min_bps
    }

    pub fn max_bps(&self) -> u32 {
        self.max_bps
    }

    pub fn delay_target_bps(&self) -> u32 {
        self.delay_target_bps
    }

    pub fn loss_target_bps(&self) -> u32 {
        self.loss_target_bps
    }

    /// The target last handed to the encoder.
    pub fn last_notified_bps(&self) -> u32 {
        self.last_notified_bps
    }

    pub fn rate_state(&self) -> RateState {
        self.rate_state
    }

    pub fn bandwidth_usage(&self) -> BandwidthUsage {
        self.trend.bw_state
    }

    /// Whether the detector sees overuse or the controller is backing off.
    pub fn in_overuse(&self) -> bool {
        self.trend.bw_state == BandwidthUsage::Overuse || self.rate_state == RateState::Decrease
    }

    /// Estimated queuing delay above the path's baseline, in milliseconds.
    pub fn qdelay_ms(&self) -> f64 {
        self.qdelay_ms
    }

    /// Whether the controller has backed off recently.
    pub fn had_overuse(&self) -> bool {
        self.had_overuse
    }

    /// When the controller last lowered the target, or 0 if it never has.
    pub fn last_decrease_us(&self) -> i64 {
        self.last_decrease_us
    }

    /// Fraction of packets lost in the last judged window.
    pub fn last_loss_rate(&self) -> f64 {
        self.last_loss_rate
    }

    /// The latest round-trip time, or 0 if unmeasured.
    pub fn rtt_ms(&self) -> f64 {
        self.rtt_ms
    }

    /// The windowed minimum round-trip time, or 0 if unmeasured.
    pub fn min_rtt_ms(&self) -> f64 {
        self.min_rtt_ms
    }

    pub fn sent_bps(&self) -> f64 {
        self.sent_bps
    }

    pub fn acked_bps(&self) -> f64 {
        self.acked_bps
    }

    /// Delivery rate measured over back-to-back packets, or 0 if unknown.
    pub fn burst_delivery_bps(&self) -> f64 {
        self.burst_delivery_bps
    }

    fn clamp_bps(&self, bps: f64) -> u32 {
        clamp_u32(bps, self.min_bps, self.max_bps)
    }

    fn combine_targets(&mut self) {
        let combined = self.delay_target_bps.min(self.loss_target_bps);
        self.target_bps = self.clamp_bps(f64::from(combined));
    }

    fn fb_bitmap_test(&self, seq: u16) -> bool {
        let idx = usize::from(seq) & FB_MASK;
        self.fb_reported[idx >> 6] & (1u64 << (idx & 63)) != 0
    }

    fn fb_bitmap_set(&mut self, seq: u16) {
        let idx = usize::from(seq) & FB_MASK;
        self.fb_reported[idx >> 6] |= 1u64 << (idx & 63);
    }

    fn fb_bitmap_clear(&mut self, seq: u16) {
        let idx = usize::from(seq) & FB_MASK;
        self.fb_reported[idx >> 6] &= !(1u64 << (idx & 63));
    }
}
