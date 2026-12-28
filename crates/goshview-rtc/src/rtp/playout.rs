//! The host's policy for the playout delay it asks of the viewer, ported from
//! `tailrtc_update_playout_delay` in TailRTC's `tailrtc_media.c`.

use super::packetizer::RtpSender;

/// Largest bound requested, in units of 10 ms.
const MAX_10MS: u32 = 35;

/// The congestion estimator's view of the path, as far as this policy and the
/// pacer care.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PathState {
    pub queue_delay_ms: f64,
    /// The estimator currently signals overuse.
    pub overuse: bool,
    pub loss_rate: f64,
    pub had_overuse: bool,
    /// Time of the last rate decrease; 0 or less if unknown.
    pub last_decrease_us: i64,
}

impl PathState {
    pub fn actively_impaired(&self) -> bool {
        self.overuse || self.queue_delay_ms >= 35.0 || self.loss_rate >= 0.02
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayoutDelayPolicy {
    /// Set by the session on NACK bursts, PLI/FIR and congestion; 0 if never.
    pub last_impairment_us: u64,
    /// Set by the session when audio goes on the wire. Cleared here once audio
    /// stops.
    pub last_audio_send_us: u64,
    pub(super) elevated: bool,
}

fn bound_for_target(target_ms: f64) -> u32 {
    (((target_ms + 9.999) / 10.0) as u32).min(MAX_10MS)
}

impl PlayoutDelayPolicy {
    /// Whether the path is impaired now or was within the last `hold_us`.
    pub fn impaired_within(&self, path: &PathState, now_us: u64, hold_us: u64) -> bool {
        path.actively_impaired()
            || (self.last_impairment_us > 0
                && now_us <= self.last_impairment_us.saturating_add(hold_us))
            || (path.had_overuse
                && (path.last_decrease_us <= 0
                    || now_us as i64 <= path.last_decrease_us.saturating_add(hold_us as i64)))
    }

    /// Updates `video`'s playout delay bounds. `rtt_ms` is the latest round
    /// trip estimate, 0 or less if unknown.
    pub fn update(
        &mut self,
        video: &mut RtpSender,
        path: &PathState,
        audio_enabled: bool,
        rtt_ms: f64,
        now_us: u64,
    ) {
        let queue_ms = if path.queue_delay_ms > 0.0 {
            path.queue_delay_ms
        } else {
            0.0
        };
        if audio_enabled
            && self.last_audio_send_us > 0
            && now_us.wrapping_sub(self.last_audio_send_us) <= 2_000_000
        {
            // Audio and video stay in step, so leave room for audio jitter.
            if path.queue_delay_ms >= 20.0 || self.impaired_within(path, now_us, 10_000_000) {
                self.elevated = true;
                video.set_playout_delay_bounds(0, MAX_10MS);
                return;
            }
            let rtt = if rtt_ms > 0.0 { rtt_ms } else { 20.0 };
            let target = (75.0 + 2.0 * rtt + queue_ms).clamp(80.0, 350.0);
            video.set_playout_delay_bounds(0, bound_for_target(target));
            return;
        }
        if self.last_audio_send_us > 0 {
            self.last_audio_send_us = 0;
            self.elevated = false;
            video.set_playout_delay_bounds(0, 0);
        }
        if rtt_ms.is_nan() || rtt_ms <= 0.0 {
            return;
        }
        if !self.impaired_within(path, now_us, 3_000_000) {
            if self.elevated {
                self.elevated = false;
                let base = if rtt_ms < 3.0 {
                    0
                } else if rtt_ms < 20.0 {
                    2
                } else {
                    10
                };
                video.set_playout_delay_bounds(0, base);
                return;
            }
            video.update_playout_delay(rtt_ms);
            return;
        }
        self.elevated = true;
        let target = (3.0 * rtt_ms + queue_ms + 60.0).clamp(100.0, 350.0);
        video.set_playout_delay_bounds(0, bound_for_target(target));
    }
}
