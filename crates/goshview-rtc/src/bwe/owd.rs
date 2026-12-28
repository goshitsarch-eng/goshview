//! Relative one-way delay tracking: the queuing delay above the path's
//! baseline, and the cases in which the baseline itself has moved
//! (`bwe/owd.h`).

use super::{BandwidthEstimator, BandwidthUsage};

const WIN_US: i64 = 10_000_000;
const FLOOR_EPOCH_US: i64 = 800_000;
/// A gap in feedback this long means the history no longer describes the path.
pub(super) const SILENCE_US: i64 = 1_200_000;

impl BandwidthEstimator {
    fn owd_reset_baseline(&mut self, now_us: i64, owd_us: i64) {
        self.owd_win_cur_us = owd_us;
        self.owd_win_prev_us = owd_us;
        self.owd_win_start_us = now_us;
        self.owd_anchor_us = owd_us;
        self.owd_anchor_sent_bps = self.sent_bps;
        self.owd_anchor_acked_bps = self.acked_bps;
        self.last_owd_change_us = now_us;
        self.owd_floor_cur_us = owd_us;
        self.owd_floor_prev_us = owd_us;
        self.owd_floor_start_us = now_us;
        self.owd_floor_ref_sent_bps = 0.0;
        self.owd_step_jump_us = 0;
        self.last_fb_min_owd_us = owd_us;
        self.owd_floor_flat_epochs = 0;
        self.qdelay_high_since_us = 0;
        self.qdelay_elev_since_us = 0;
        self.rev_shift_since_us = 0;
        self.overuse_ep_start_us = 0;
    }

    /// Takes the smallest and the latest one-way delay of one feedback packet.
    /// The delays include an arbitrary clock offset, so only differences mean
    /// anything.
    pub(super) fn owd_update(
        &mut self,
        now_us: i64,
        fb_min_owd_us: i64,
        fb_last_owd_us: i64,
        reset_baseline: bool,
    ) {
        self.owd_base_dropped = false;
        if !self.has_owd || reset_baseline {
            self.has_owd = true;
            self.last_owd_us = now_us;
            self.owd_reset_baseline(now_us, fb_min_owd_us);
            self.last_min_q_ms = 0.0;
            self.qdelay_ms = 0.0;
            return;
        }
        let prev_owd_us = self.last_owd_us;
        self.last_owd_us = now_us;

        let prev_base_us = self.owd_win_cur_us.min(self.owd_win_prev_us);

        if now_us - self.owd_win_start_us >= 2 * WIN_US {
            self.owd_win_prev_us = fb_min_owd_us;
            self.owd_win_cur_us = fb_min_owd_us;
            self.owd_win_start_us = now_us;
        } else if now_us - self.owd_win_start_us >= WIN_US {
            self.owd_win_prev_us = self.owd_win_cur_us;
            self.owd_win_cur_us = fb_min_owd_us;
            self.owd_win_start_us = now_us;
        } else if fb_min_owd_us < self.owd_win_cur_us {
            self.owd_win_cur_us = fb_min_owd_us;
        }

        let base_us = self.owd_win_cur_us.min(self.owd_win_prev_us);
        if base_us < prev_base_us - 25_000 {
            self.owd_base_dropped = true;
            self.owd_drop_us = now_us;
            if self.last_delay_max_us == 0 || now_us - self.last_delay_max_us >= 1_500_000 {
                self.trend.reset_bursts();
            }
        }

        let mut new_q = (fb_last_owd_us - base_us) as f64 / 1000.0;
        if new_q < 0.0 {
            new_q = 0.0;
        }

        let win_tot = self.loss_win_recv.wrapping_add(self.loss_win_lost);
        let cur_win_loss = self.loss_win_lost >= 3
            && win_tot > 0
            && self.loss_win_lost.wrapping_mul(25) >= win_tot;
        let congested_delivery = self.last_loss_rate >= 0.025
            || cur_win_loss
            || (self.acked_bps > 0.0
                && self.sent_bps >= 600_000.0
                && self.sent_bps > 1.25 * self.acked_bps);

        let fb_dt_us = now_us - prev_owd_us;
        if fb_dt_us > 0 && fb_dt_us <= 350_000 {
            let step_us = fb_min_owd_us - self.last_fb_min_owd_us;
            if step_us >= 25_000
                && step_us.saturating_mul(4) >= fb_dt_us
                && self.last_loss_rate < 0.025
                && !cur_win_loss
            {
                self.owd_step_jump_us = now_us;
            }
        }
        let step_onset = self.owd_step_jump_us > 0 && now_us - self.owd_step_jump_us <= 1_500_000;
        let step_recent = self.owd_step_jump_us > 0 && now_us - self.owd_step_jump_us <= 3_000_000;

        // A queue that stays flat while the send rate moves is not a queue.
        let anchor_diff = (fb_last_owd_us - self.owd_anchor_us).saturating_abs();
        if anchor_diff >= 3_000 {
            self.owd_anchor_us = fb_last_owd_us;
            self.owd_anchor_sent_bps = self.sent_bps;
            self.owd_anchor_acked_bps = self.acked_bps;
            self.last_owd_change_us = now_us;
        } else {
            if self.owd_anchor_sent_bps <= 0.0 && self.sent_bps > 0.0 {
                self.owd_anchor_sent_bps = self.sent_bps;
            }
            if self.owd_anchor_acked_bps <= 0.0 && self.acked_bps > 0.0 {
                self.owd_anchor_acked_bps = self.acked_bps;
            }
            let rate_invariant_flat = self.owd_anchor_sent_bps > 0.0
                && self.owd_anchor_acked_bps > 0.0
                && ((self.sent_bps > 1.25 * self.owd_anchor_sent_bps
                    && self.acked_bps > 1.25 * self.owd_anchor_acked_bps)
                    || self.sent_bps < 0.75 * self.owd_anchor_sent_bps);
            if !congested_delivery
                && (step_onset || rate_invariant_flat)
                && new_q > 30.0
                && now_us - self.last_owd_change_us >= 600_000
            {
                self.owd_reset_baseline(now_us, fb_min_owd_us);
                new_q = 0.0;
            }
        }

        // The reverse path got longer too: a route change, not a queue.
        let rev_uncongested = self.last_loss_rate < 0.025
            && !cur_win_loss
            && (self.acked_bps <= 0.0
                || self.sent_bps < 600_000.0
                || self.sent_bps <= 1.20 * self.acked_bps);
        let rev_owd_drift_us: i64 = if self.sent_bps >= 1_500_000.0 {
            24_000
        } else {
            28_000
        };
        let rev_rtt_drift_ms = if self.sent_bps >= 1_500_000.0 {
            28.0
        } else {
            32.0
        };
        let mut min_q = (fb_min_owd_us - base_us) as f64 / 1000.0;
        if min_q < 0.0 {
            min_q = 0.0;
        }
        let sym_lo = if self.sent_bps >= 1_500_000.0 {
            1.55
        } else {
            1.40
        };
        let sym_hi = if self.sent_bps >= 1_500_000.0 {
            2.40
        } else {
            2.55
        };
        if self.rtt_ms > 0.0 && self.min_rtt_ms > 0.0 && rev_uncongested && min_q > 42.0 {
            let rtt_delta_ms = self.rtt_ms - self.min_rtt_ms;
            let rev_delta_ms = rtt_delta_ms - min_q;
            if rtt_delta_ms >= sym_lo * min_q
                && rtt_delta_ms <= sym_hi * min_q
                && rev_delta_ms >= 22.0
            {
                if self.rev_shift_since_us == 0 {
                    if step_onset {
                        self.rev_shift_since_us = now_us;
                        self.rev_shift_owd_us = fb_min_owd_us;
                        self.rev_shift_rtt_ms = self.rtt_ms;
                    }
                } else if fb_min_owd_us > self.rev_shift_owd_us + rev_owd_drift_us
                    || self.rtt_ms > self.rev_shift_rtt_ms + rev_rtt_drift_ms
                {
                    self.rev_shift_since_us = 0;
                } else {
                    if fb_min_owd_us < self.rev_shift_owd_us {
                        self.rev_shift_owd_us = fb_min_owd_us;
                    }
                    if self.rtt_ms < self.rev_shift_rtt_ms {
                        self.rev_shift_rtt_ms = self.rtt_ms;
                    }
                    if now_us - self.rev_shift_since_us >= 350_000 {
                        let new_base = self.rev_shift_owd_us;
                        let new_min_rtt = self.rev_shift_rtt_ms;
                        self.owd_reset_baseline(now_us, new_base);
                        self.trend.reset_bursts();
                        self.rtt_win_cur_ms = new_min_rtt;
                        self.rtt_win_prev_ms = new_min_rtt;
                        self.rtt_win_start_us = now_us;
                        self.min_rtt_ms = new_min_rtt;
                        self.had_overuse = false;
                        self.last_delay_max_us = 0;
                        new_q = (fb_last_owd_us - new_base) as f64 / 1000.0;
                        if new_q < 0.0 {
                            new_q = 0.0;
                        }
                        min_q = (fb_min_owd_us - new_base) as f64 / 1000.0;
                        if min_q < 0.0 {
                            min_q = 0.0;
                        }
                    }
                }
            } else {
                self.rev_shift_since_us = 0;
            }
        } else {
            self.rev_shift_since_us = 0;
        }

        if fb_min_owd_us < self.owd_floor_cur_us {
            self.owd_floor_cur_us = fb_min_owd_us;
        }
        self.last_fb_min_owd_us = fb_min_owd_us;
        if self.overuse_ep_start_us > 0 {
            if fb_min_owd_us < self.overuse_ep_min_owd_us {
                self.overuse_ep_min_owd_us = fb_min_owd_us;
            }
            if fb_last_owd_us > self.overuse_ep_max_owd_us {
                self.overuse_ep_max_owd_us = fb_last_owd_us;
            }
            if !congested_delivery
                && self.trend.bw_state != BandwidthUsage::Underuse
                && now_us - self.overuse_ep_start_us >= 750_000
            {
                let ep_min = self.overuse_ep_min_owd_us;
                let floor_q_ms = (ep_min - base_us) as f64 / 1000.0;
                let rate_reduced = (self.overuse_ep_sent_bps > 0.0
                    && self.sent_bps < 0.80 * self.overuse_ep_sent_bps)
                    || (self.sent_bps > 0.0
                        && self.sent_bps < 400_000.0
                        && self.delay_target_bps <= self.min_bps.wrapping_mul(2));
                let not_draining = ep_min >= self.overuse_ep_owd_us - 20_000
                    && ep_min <= self.overuse_ep_owd_us + 25_000
                    && fb_last_owd_us >= self.overuse_ep_max_owd_us - 30_000;
                if step_onset && floor_q_ms > 30.0 && rate_reduced && not_draining {
                    self.owd_reset_baseline(now_us, ep_min);
                    self.trend.reset_bursts();
                    self.had_overuse = false;
                    self.last_delay_max_us = 0;
                    new_q = (fb_last_owd_us - ep_min) as f64 / 1000.0;
                    if new_q < 0.0 {
                        new_q = 0.0;
                    }
                }
            }
        }

        // A delay floor that holds across two epochs while little is being
        // sent is the new baseline.
        if min_q > 30.0 && self.owd_floor_ref_sent_bps <= 0.0 && self.sent_bps > 0.0 {
            let ref_bps = if self.acked_bps > 0.0 && self.acked_bps < self.sent_bps {
                self.acked_bps
            } else {
                self.sent_bps
            };
            self.owd_floor_ref_sent_bps = ref_bps;
            self.owd_floor_cur_us = fb_min_owd_us;
            self.owd_floor_start_us = now_us;
        }
        if now_us - self.owd_floor_start_us >= FLOOR_EPOCH_US {
            let cur_floor = self.owd_floor_cur_us;
            let prev_floor = self.owd_floor_prev_us;
            let floor_q_ms = (cur_floor - base_us) as f64 / 1000.0;
            let floor_flat = cur_floor <= prev_floor + 12_000 && cur_floor >= prev_floor - 15_000;
            let floor_not_draining =
                cur_floor <= prev_floor + 25_000 && cur_floor >= prev_floor - 15_000;
            let low_rate_or_idle = self.sent_bps < 3_000_000.0 || self.is_semi_idle_healthy();
            let floor_rate_dropped = self.owd_floor_ref_sent_bps > 0.0
                && self.sent_bps < 0.65 * self.owd_floor_ref_sent_bps;

            let rate_drop_ok =
                floor_rate_dropped && (self.owd_floor_flat_epochs == 0 || floor_not_draining);
            if !congested_delivery
                && ((step_recent && low_rate_or_idle && floor_flat) || rate_drop_ok)
                && floor_q_ms > 30.0
            {
                self.owd_floor_flat_epochs = self.owd_floor_flat_epochs.saturating_add(1);
                if self.owd_floor_flat_epochs >= 2 {
                    let reset_owd = prev_floor.min(cur_floor);
                    self.owd_reset_baseline(now_us, reset_owd);
                    self.trend.reset_bursts();
                    self.had_overuse = false;
                    self.last_delay_max_us = 0;
                    new_q = (fb_last_owd_us - reset_owd) as f64 / 1000.0;
                    if new_q < 0.0 {
                        new_q = 0.0;
                    }
                }
            } else {
                self.owd_floor_flat_epochs = 0;
            }
            self.owd_floor_prev_us = cur_floor;
            self.owd_floor_cur_us = fb_min_owd_us;
            self.owd_floor_start_us = now_us;
        }

        if new_q <= 25.0 {
            self.overuse_ep_start_us = 0;
            self.owd_floor_flat_epochs = 0;
            self.owd_floor_ref_sent_bps = 0.0;
        }
        if new_q > 95.0 {
            if self.qdelay_high_since_us == 0 {
                self.qdelay_high_since_us = now_us;
            }
        } else if new_q <= 75.0 {
            self.qdelay_high_since_us = 0;
        }
        if new_q > 125.0 {
            if self.qdelay_elev_since_us == 0 {
                self.qdelay_elev_since_us = now_us;
            }
        } else if new_q <= 85.0 {
            self.qdelay_elev_since_us = 0;
        }
        self.last_min_q_ms = min_q;
        self.qdelay_ms = new_q;
    }
}
