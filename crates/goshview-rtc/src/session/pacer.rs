//! The host's token-bucket pacer, ported from `compute_pacer_params` and
//! `refill_pacer_tokens` in TailRTC's `tailrtc_media.c`.

use crate::bwe::BandwidthEstimator;
use crate::rtp::PathState;

/// Most video that may go out in one pass while audio is flowing, so an audio
/// packet never waits behind a large burst.
pub(super) const AUDIO_VIDEO_BURST_LIMIT: usize = 16384;

pub(super) fn path_state(bwe: &BandwidthEstimator) -> PathState {
    PathState {
        queue_delay_ms: bwe.qdelay_ms(),
        overuse: bwe.in_overuse(),
        loss_rate: bwe.last_loss_rate(),
        had_overuse: bwe.had_overuse(),
        last_decrease_us: bwe.last_decrease_us(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct PacerParams {
    pub pacing_bps: f64,
    pub max_burst_bytes: f64,
    /// How far into the negative the bucket may go.
    pub max_debt_bytes: f64,
}

impl PacerParams {
    pub fn new(bwe: &BandwidthEstimator, clean_lan: bool, audio_flowing: bool) -> Self {
        let target = match bwe.target_bps() {
            0 => 4_000_000.0,
            bps => f64::from(bps),
        };
        let overuse = bwe.in_overuse();
        let multiplier = if overuse {
            1.4
        } else if clean_lan {
            2.5
        } else {
            1.75
        };
        let floor = if overuse {
            1_200_000.0
        } else if clean_lan {
            2_500_000.0
        } else {
            1_800_000.0
        };
        let pace_for_audio = clean_lan && audio_flowing;
        let mut pacing_bps = target * multiplier;
        if pace_for_audio {
            let delivery = bwe.burst_delivery_bps();
            pacing_bps = if delivery > 0.0 {
                (delivery * 0.85).max(target * 1.1).min(240_000_000.0)
            } else {
                240_000_000.0
            };
        }
        pacing_bps = pacing_bps.max(floor);

        let bytes_per_s = pacing_bps / 8.0;
        let (max_burst_bytes, max_debt_bytes) = if clean_lan {
            let debt = (bytes_per_s * 0.004).clamp(1500.0, 32768.0);
            let burst = if pace_for_audio {
                (bytes_per_s * 0.001).clamp(1500.0, AUDIO_VIDEO_BURST_LIMIT as f64)
            } else {
                (bytes_per_s * 0.040).max(262_144.0)
            };
            (burst, debt)
        } else if overuse {
            let burst = (bytes_per_s * 0.010).clamp(4096.0, 8192.0);
            (burst, burst)
        } else {
            let burst = (bytes_per_s * 0.012).clamp(6144.0, 49152.0);
            (burst, burst)
        };
        Self {
            pacing_bps,
            max_burst_bytes,
            max_debt_bytes,
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct TokenBucket {
    pub tokens: f64,
    last_us: u64,
}

impl TokenBucket {
    pub fn refill(&mut self, params: &PacerParams, now_us: u64) {
        if self.last_us == 0 {
            self.last_us = now_us;
            self.tokens = params.max_burst_bytes;
        }
        let elapsed_us = now_us.saturating_sub(self.last_us).min(50_000);
        self.last_us = now_us;
        self.tokens += (params.pacing_bps / 8.0) * (elapsed_us as f64 / 1e6);
        self.tokens = self.tokens.min(params.max_burst_bytes);
    }

    /// Microseconds until the bucket is no longer in debt.
    pub fn wait_us(&self, params: &PacerParams) -> u64 {
        let bytes_per_us = (params.pacing_bps / 8.0) / 1e6;
        let wait = if bytes_per_us > 0.0 {
            (-self.tokens / bytes_per_us) as u64 + 1
        } else {
            1000
        };
        wait.clamp(50, 15_000)
    }
}
