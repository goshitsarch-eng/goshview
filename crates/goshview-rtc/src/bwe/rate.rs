//! Sliding-window bitrate measurement and the predicates built on it
//! (`bwe/rate.h`).

use super::BandwidthEstimator;

const ACK_WINDOW_US: i64 = 350_000;
const FAST_ACK_WINDOW_US: i64 = 120_000;
const SENT_BUCKET_US: i64 = 20_000;
const WINDOW_SAMPLES: usize = 64;

/// Clamps a bitrate computed in floating point. `lo` must not exceed `hi`.
pub(super) fn clamp_u32(v: f64, lo: u32, hi: u32) -> u32 {
    if v < f64::from(lo) {
        lo
    } else if v > f64::from(hi) {
        hi
    } else {
        v as u32
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Sample {
    pub(super) time_us: i64,
    pub(super) bytes: u32,
}

/// The last [`WINDOW_SAMPLES`] byte counts, as a ring.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct RateWindow {
    pub(super) ring: [Sample; WINDOW_SAMPLES],
    head: usize,
    pub(super) count: usize,
}

impl Default for RateWindow {
    fn default() -> Self {
        Self {
            ring: [Sample::default(); WINDOW_SAMPLES],
            head: 0,
            count: 0,
        }
    }
}

impl RateWindow {
    pub(super) fn clear(&mut self) {
        self.head = 0;
        self.count = 0;
    }

    fn push(&mut self, time_us: i64, bytes: u32) {
        self.ring[self.head] = Sample { time_us, bytes };
        self.head = (self.head + 1) % WINDOW_SAMPLES;
        if self.count < WINDOW_SAMPLES {
            self.count += 1;
        }
    }

    /// The most recently pushed sample. Only meaningful when `count > 0`.
    fn newest(&mut self) -> &mut Sample {
        &mut self.ring[(self.head + WINDOW_SAMPLES - 1) % WINDOW_SAMPLES]
    }

    /// Updates `bps` from the samples in the last `window_us`. With `use_ema`
    /// the result is smoothed and kept when there is too little data; without
    /// it, too little data reads as zero.
    fn estimate(&self, now_us: i64, window_us: i64, use_ema: bool, bps: &mut f64) {
        let samples = &self.ring[..self.count];
        let mut win_start_us = now_us;
        let mut fallback_start_us: Option<i64> = None;
        for t in samples.iter().map(|s| s.time_us) {
            if now_us > t {
                let age = now_us - t;
                if age <= window_us {
                    win_start_us = win_start_us.min(t);
                } else if age <= 1_000_000 && fallback_start_us.is_none_or(|f| t > f) {
                    fallback_start_us = Some(t);
                }
            }
        }
        if win_start_us == now_us && !use_ema {
            *bps = 0.0;
            return;
        }
        if win_start_us == now_us
            && let Some(fallback) = fallback_start_us
        {
            win_start_us = fallback;
        }
        if now_us <= win_start_us {
            return;
        }

        let span_us = now_us - win_start_us;
        if span_us < 40_000 {
            return;
        }

        let sum_bytes: u64 = samples
            .iter()
            .filter(|s| s.time_us > win_start_us && s.time_us <= now_us)
            .map(|s| u64::from(s.bytes))
            .sum();
        if sum_bytes > 0 {
            if !use_ema && sum_bytes < 2400 {
                *bps = 0.0;
                return;
            }
            let inst_bps = (sum_bytes as f64 * 8.0 * 1e6) / span_us as f64;
            if !use_ema || *bps <= 0.0 {
                *bps = inst_bps;
            } else {
                let alpha = if inst_bps < *bps { 0.55 } else { 0.35 };
                *bps = (1.0 - alpha) * (*bps) + alpha * inst_bps;
            }
        }
    }
}

impl BandwidthEstimator {
    pub(super) fn sent_estimator_update(&mut self, send_time_us: i64, sent_bytes: u32) {
        if sent_bytes == 0 {
            return;
        }
        if self.sent_window.count > 0
            && send_time_us >= self.sent_bucket_start_us
            && send_time_us - self.sent_bucket_start_us < SENT_BUCKET_US
        {
            let last = self.sent_window.newest();
            last.bytes = last.bytes.wrapping_add(sent_bytes);
            last.time_us = send_time_us;
            return;
        }
        self.sent_window.push(send_time_us, sent_bytes);
        self.sent_bucket_start_us = send_time_us;
        self.sent_window
            .estimate(send_time_us, ACK_WINDOW_US, true, &mut self.sent_bps);
    }

    pub(super) fn ack_estimator_update(&mut self, now_us: i64, acked_bytes: u32) {
        if acked_bytes == 0 {
            return;
        }
        self.ack_window.push(now_us, acked_bytes);
        self.ack_window
            .estimate(now_us, ACK_WINDOW_US, true, &mut self.acked_bps);
        self.ack_window
            .estimate(now_us, FAST_ACK_WINDOW_US, false, &mut self.fast_acked_bps);
    }

    /// Application-limited: the encoder is producing far less than allowed.
    pub(super) fn is_idle_alr(&self) -> bool {
        self.sent_bps > 0.0
            && self.sent_bps < 500_000.0
            && self.sent_bps < 0.5 * f64::from(self.delay_target_bps)
            && self.sent_bps < 0.5 * f64::from(self.target_bps)
    }

    pub(super) fn is_low_idle(&self) -> bool {
        self.is_idle_alr()
            || (self.sent_bps > 0.0
                && self.sent_bps < 1_000_000.0
                && self.sent_bps < 0.25 * f64::from(self.delay_target_bps)
                && self.acked_bps >= 0.50 * self.sent_bps
                && self.last_loss_rate < 0.02)
    }

    pub(super) fn is_semi_idle_healthy(&self) -> bool {
        self.sent_bps > 0.0
            && self.sent_bps < 2_500_000.0
            && self.sent_bps < 0.20 * f64::from(self.delay_target_bps)
            && self.acked_bps >= 0.50 * self.sent_bps
            && self.last_loss_rate < 0.02
    }

    /// Deep queue with delivery far behind what is being sent.
    pub(super) fn is_severe_mismatch(&self) -> bool {
        self.qdelay_ms > 75.0
            && self.fast_acked_bps > 0.0
            && self.sent_bps >= 2_500_000.0
            && self.fast_acked_bps < 0.55 * self.sent_bps
            && (self.acked_bps <= 0.0 || self.acked_bps < 0.72 * self.sent_bps)
    }

    /// 0 on a LAN-like path up to 1 on a long one, from the round-trip time.
    pub(super) fn wan_factor(&self) -> f64 {
        let rtt_ms = if self.min_rtt_ms > 0.0 {
            self.min_rtt_ms
        } else {
            self.rtt_ms
        };
        if rtt_ms <= 20.0 {
            0.0
        } else if rtt_ms >= 80.0 {
            1.0
        } else {
            (rtt_ms - 20.0) / 60.0
        }
    }
}
