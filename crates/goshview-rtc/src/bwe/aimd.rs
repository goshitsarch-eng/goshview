//! Delay-based additive-increase, multiplicative-decrease rate controller
//! (`aimd_update` in `bwe.c`).

use super::trend::OVERUSE_TIME_MS;
use super::{BandwidthEstimator, BandwidthUsage, RateState};

/// What the overuse handling needs to know about this update.
struct Conditions {
    idle_alr: bool,
    semi_idle: bool,
    owd_active: bool,
    sustained_qdelay: bool,
    recent_idle: bool,
    roam_pause: bool,
    rate_mismatch: bool,
    /// No overuse was acted on during the second before this update.
    isolated_overuse: bool,
}

impl BandwidthEstimator {
    pub(super) fn aimd_update(&mut self, now_us: i64) {
        if self.last_rate_update_us == 0 {
            self.last_rate_update_us = now_us;
        }
        let dt_sec = ((now_us - self.last_rate_update_us) as f64 / 1e6).clamp(0.0, 1.0);
        let wan_t = self.wan_factor();

        let idle_alr = self.is_idle_alr();
        if self.is_low_idle() {
            self.was_idle_alr = true;
            self.burst_ramp_until_us = 0;
        } else if self.was_idle_alr
            && (self.sent_bps >= 1_000_000.0
                || self.sent_bps >= 0.40 * f64::from(self.delay_target_bps))
        {
            self.was_idle_alr = false;
            self.idle_exit_us = now_us;
            if self.last_loss_rate < 0.02 && self.qdelay_ms < 25.0 {
                self.burst_ramp_until_us = now_us + 2_800_000;
            }
        }
        let idle_age_us = if self.idle_exit_us > 0 {
            now_us - self.idle_exit_us
        } else {
            -1
        };
        let recent_idle = (0..750_000).contains(&idle_age_us)
            && self.qdelay_ms <= 135.0
            && self.last_loss_rate < 0.05;
        let mismatch_grace = (0..250_000).contains(&idle_age_us) && self.qdelay_ms <= 135.0;
        let roam_pause = self.roam_pause_until_us > now_us && self.last_loss_rate < 0.05;
        let owd_active = self.has_owd && now_us - self.last_owd_change_us < 500_000;
        let sustained_qdelay = owd_active
            && self.qdelay_high_since_us > 0
            && now_us - self.qdelay_high_since_us >= 1_000_000;
        let semi_idle = self.is_semi_idle_healthy() && !sustained_qdelay;
        let rate_mismatch =
            owd_active && !mismatch_grace && !roam_pause && self.is_severe_mismatch();
        let sym_delay = self.is_sym_osc_delay();

        // Correct the detector's verdict with what else is known.
        if self.trend.bw_state == BandwidthUsage::Overuse
            && !rate_mismatch
            && self.has_owd
            && self.qdelay_ms < 8.0
        {
            self.trend.bw_state = BandwidthUsage::Normal;
        }
        if self.trend.bw_state == BandwidthUsage::Overuse
            && !rate_mismatch
            && self.has_owd
            && self.last_loss_rate < 0.03
            && self.loss_win_lost < 2
            && sym_delay
        {
            self.trend.bw_state = BandwidthUsage::Normal;
        }
        if self.trend.bw_state != BandwidthUsage::Overuse
            && !idle_alr
            && owd_active
            && ((!semi_idle && self.qdelay_ms > 95.0) || rate_mismatch)
        {
            self.trend.bw_state = BandwidthUsage::Overuse;
        }

        let isolated_overuse =
            self.last_overuse_us == 0 || now_us - self.last_overuse_us >= 1_000_000;
        if self.trend.bw_state == BandwidthUsage::Overuse {
            if self.last_overuse_us == 0 || now_us - self.last_overuse_us > 200_000 {
                self.transient_overuse_since_us = now_us;
            }
            self.last_overuse_us = now_us;
        }
        if self.trend.bw_state == BandwidthUsage::Overuse
            && self.qdelay_ms > 75.0
            && !rate_mismatch
            && self.has_owd
            && self.last_loss_rate < 0.05
            && self.sent_bps > 0.0
            && self.sent_bps < 0.70 * f64::from(self.delay_target_bps)
            && self.acked_bps >= 0.50 * self.sent_bps
            && now_us - self.transient_overuse_since_us < (OVERUSE_TIME_MS * 1000.0) as i64
        {
            self.trend.bw_state = BandwidthUsage::Normal;
        }

        if self.trend.bw_state == BandwidthUsage::Overuse {
            self.trend.bw_state = BandwidthUsage::Normal;
            self.on_overuse(
                now_us,
                &Conditions {
                    idle_alr,
                    semi_idle,
                    owd_active,
                    sustained_qdelay,
                    recent_idle,
                    roam_pause,
                    rate_mismatch,
                    isolated_overuse,
                },
            );
            return;
        }

        let hold_underuse = self.trend.bw_state == BandwidthUsage::Underuse
            && self.qdelay_ms >= 8.0
            && !self.owd_base_dropped;
        let hold_queue = !idle_alr && owd_active && self.qdelay_ms > 75.0;
        let hold_loss_queue = !idle_alr && self.last_loss_rate >= 0.06 && self.qdelay_ms >= 30.0;
        if hold_underuse || hold_queue || hold_loss_queue {
            self.rate_state = RateState::Hold;
            self.last_rate_update_us = now_us;
            return;
        }

        let eff_q = if owd_active { self.qdelay_ms } else { 0.0 };
        let quiet = eff_q < 25.0 && self.last_loss_rate < 0.03;
        let hold_us: i64 = if quiet { 250_000 } else { 400_000 };
        if self.rate_state == RateState::Decrease
            && self.last_decrease_us > 0
            && now_us - self.last_decrease_us < hold_us
        {
            self.last_rate_update_us = now_us;
            return;
        }
        self.rate_state = RateState::Increase;
        let reset_us: i64 = if quiet { 1_400_000 } else { 3_500_000 };
        if self.had_overuse
            && self.last_decrease_us > 0
            && now_us > self.last_decrease_us + reset_us
            && self.last_loss_rate < 0.04
        {
            self.had_overuse = false;
        }
        if dt_sec >= 0.02 {
            self.increase(now_us, dt_sec, eff_q, wan_t);
        }
    }

    fn on_overuse(&mut self, now_us: i64, c: &Conditions) {
        if c.idle_alr
            || (c.isolated_overuse && c.semi_idle)
            || (c.roam_pause && self.qdelay_ms <= 260.0)
        {
            self.last_rate_update_us = now_us;
            return;
        }
        self.rate_state = RateState::Decrease;
        self.had_overuse = true;
        self.burst_ramp_until_us = 0;
        let mut ref_bps = if self.acked_bps > 0.0 {
            self.acked_bps
        } else {
            f64::from(self.delay_target_bps)
        };
        let high_queue = !c.semi_idle && c.owd_active && self.qdelay_ms > 75.0;
        let since_dec_us = if self.last_decrease_us > 0 {
            now_us - self.last_decrease_us
        } else {
            1_000_000
        };
        if c.rate_mismatch && self.fast_acked_bps > 0.0 && self.fast_acked_bps < ref_bps {
            ref_bps = self.fast_acked_bps;
        } else if high_queue
            && !c.roam_pause
            && self.fast_acked_bps > 0.0
            && self.fast_acked_bps < ref_bps
        {
            let floor_ref = 0.60 * ref_bps;
            ref_bps = if self.fast_acked_bps > floor_ref {
                self.fast_acked_bps
            } else {
                floor_ref
            };
        }
        let post_cut_feedback = !self.has_fb_max_send
            || self.last_decrease_us == 0
            || self.fb_max_send_us >= self.last_decrease_us;
        let urgent_cut = c.rate_mismatch
            && since_dec_us >= 120_000
            && 0.80 * ref_bps < 0.70 * f64::from(self.delay_target_bps);
        if !((since_dec_us >= 220_000 && post_cut_feedback)
            || since_dec_us >= 450_000
            || urgent_cut)
        {
            return;
        }

        let sustained_overuse = since_dec_us < 1_000_000;
        let app_limited = !c.rate_mismatch
            && !high_queue
            && self.sent_bps > 0.0
            && self.sent_bps < 0.75 * f64::from(self.delay_target_bps)
            && (self.acked_bps <= 0.0 || self.acked_bps >= 0.50 * self.sent_bps)
            && ((!sustained_overuse
                && (self.qdelay_ms <= 75.0 || c.semi_idle)
                && self.last_loss_rate < 0.06)
                || (self.qdelay_ms <= 75.0
                    && self.last_loss_rate < 0.05
                    && self.acked_bps >= 0.70 * self.sent_bps));
        let candidate = if app_limited {
            0.80 * f64::from(self.delay_target_bps)
        } else {
            let mut candidate = 0.80 * ref_bps;
            let floor_ok = (!c.rate_mismatch
                && self.last_loss_rate < 0.05
                && (c.recent_idle
                    || c.roam_pause
                    || (self.qdelay_ms <= 95.0
                        && self.sent_bps > 0.0
                        && self.acked_bps < 0.35 * self.sent_bps)))
                || (self.target_bps < self.delay_target_bps
                    && !c.rate_mismatch
                    && !c.sustained_qdelay);
            if floor_ok && candidate < 0.75 * f64::from(self.delay_target_bps) {
                candidate = 0.75 * f64::from(self.delay_target_bps);
            }
            if candidate > 0.80 * f64::from(self.delay_target_bps) {
                candidate = 0.80 * f64::from(self.delay_target_bps);
            }
            candidate
        };
        if self.overuse_ep_start_us == 0 {
            self.overuse_ep_start_us = now_us;
            self.overuse_ep_sent_bps = self.sent_bps;
            self.overuse_ep_owd_us = self.last_fb_min_owd_us;
            self.overuse_ep_min_owd_us = self.last_fb_min_owd_us;
            self.overuse_ep_max_owd_us = self.last_fb_min_owd_us;
        }
        let mut est_ceil = if self.acked_bps > 0.0 {
            self.clamp_bps(self.acked_bps * 1.15)
        } else {
            self.delay_target_bps
        };
        if self.last_delay_max_us > 0
            && now_us - self.last_delay_max_us < 1_000_000
            && self.last_delay_max_bps > est_ceil
        {
            est_ceil = self.last_delay_max_bps;
        }
        self.last_delay_max_bps = est_ceil;
        self.last_delay_max_us = now_us;
        self.delay_target_bps = self.clamp_bps(candidate);
        self.last_decrease_us = now_us;
        self.last_rate_update_us = now_us;
    }

    fn increase(&mut self, now_us: i64, dt_sec: f64, eff_q: f64, wan_t: f64) {
        let near_max_us: i64 = if eff_q < 25.0 && self.last_loss_rate < 0.03 {
            350_000
        } else {
            750_000
        };
        let near_max = self.had_overuse
            && self.last_decrease_us > 0
            && now_us - self.last_decrease_us < near_max_us;
        let ceil_fresh = self.last_delay_max_us > 0 && now_us - self.last_delay_max_us < 2_500_000;
        let bottleneck_cleared = ceil_fresh
            && eff_q < 45.0
            && self.last_loss_rate < 0.03
            && self.acked_bps > 1.05 * f64::from(self.last_delay_max_bps);
        let near_ceiling = ceil_fresh
            && !bottleneck_cleared
            && f64::from(self.delay_target_bps) >= 0.50 * f64::from(self.last_delay_max_bps)
            && f64::from(self.delay_target_bps) <= 1.50 * f64::from(self.last_delay_max_bps);
        let clean_link = (eff_q < 25.0 && self.last_loss_rate < 0.05)
            || (eff_q < 45.0 && self.last_loss_rate < 0.03);
        let mut next_bps = if near_max && (ceil_fresh || !clean_link) {
            f64::from(self.delay_target_bps) + 60_000.0 * dt_sec
        } else {
            let mut growth_per_sec;
            let mut add_bps_sec = 150_000.0;
            if near_ceiling {
                if self.delay_target_bps < 4_000_000 && eff_q < 20.0 && self.last_loss_rate < 0.03 {
                    growth_per_sec = 1.60;
                } else {
                    growth_per_sec = if eff_q < 45.0 && self.last_loss_rate < 0.03 {
                        1.48
                    } else {
                        1.40
                    };
                }
                add_bps_sec = 120_000.0;
            } else if !self.had_overuse || clean_link {
                if self.delay_target_bps < 4_000_000 {
                    growth_per_sec = 3.20;
                    add_bps_sec = 350_000.0;
                } else if self.delay_target_bps < 12_000_000 {
                    growth_per_sec = if self.had_overuse { 2.55 } else { 2.30 };
                    add_bps_sec = 240_000.0;
                } else {
                    growth_per_sec = 1.65 - 0.20 * wan_t;
                }
                if self.burst_ramp_until_us > now_us
                    && self.last_loss_rate < 0.02
                    && eff_q < 35.0
                    && self.delay_target_bps < 18_000_000
                {
                    if growth_per_sec < 2.65 {
                        growth_per_sec = 2.65;
                    }
                    add_bps_sec = 300_000.0;
                }
            } else {
                growth_per_sec = if eff_q < 25.0 && self.last_loss_rate < 0.05 {
                    1.55
                } else {
                    1.40
                };
                add_bps_sec = 120_000.0;
            }
            let mult = f64::powf(growth_per_sec, dt_sec);
            f64::from(self.delay_target_bps) * mult + add_bps_sec * dt_sec
        };

        // Do not run far ahead of what has actually been delivered.
        if self.acked_bps > 0.0 {
            let mut clean_cap =
                (4.0 - 2.25 * wan_t) * self.acked_bps + (2_000_000.0 - 1_000_000.0 * wan_t);
            let low_cap_ceil = if self.burst_ramp_until_us > now_us {
                18_000_000.0
            } else {
                13_500_000.0
            };
            let mut low_rate_cap = 4.0 * self.acked_bps + 2_000_000.0;
            if low_rate_cap > low_cap_ceil {
                low_rate_cap = low_cap_ceil;
            }
            if clean_cap < low_rate_cap {
                clean_cap = low_rate_cap;
            }
            let app_cap = if !self.had_overuse && self.last_loss_rate < 0.04 {
                clean_cap
            } else if self.last_loss_rate < 0.05 {
                let post_cap = 2.50 * self.acked_bps + 1_200_000.0;
                if post_cap < clean_cap {
                    post_cap
                } else {
                    clean_cap
                }
            } else {
                1.50 * self.acked_bps + 500_000.0
            };
            if next_bps > app_cap {
                next_bps = if app_cap > f64::from(self.delay_target_bps) {
                    app_cap
                } else {
                    f64::from(self.delay_target_bps)
                };
            }
        }
        self.delay_target_bps = self.clamp_bps(next_bps);
        self.last_rate_update_us = now_us;
    }
}
