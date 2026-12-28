//! Loss-based controller (`bwe/loss.h`).

use super::{BandwidthEstimator, RateState};

impl BandwidthEstimator {
    pub(super) fn advance_loss_win(&mut self) {
        self.loss_win_id = self.loss_win_id.wrapping_add(1);
        if self.loss_win_id == 0 {
            self.loss_win_id = 1;
        }
    }

    /// Round trip grew by about twice the forward queuing delay, so the delay
    /// is on both directions alike.
    pub(super) fn is_sym_osc_delay(&self) -> bool {
        if self.rtt_ms <= 0.0 || self.min_rtt_ms <= 0.0 {
            return false;
        }
        let rtt_delta_ms = self.rtt_ms - self.min_rtt_ms;
        self.last_min_q_ms > 15.0
            && self.last_min_q_ms < 48.0
            && rtt_delta_ms >= 1.65 * self.last_min_q_ms
            && rtt_delta_ms <= 2.35 * self.last_min_q_ms
            && (rtt_delta_ms - self.last_min_q_ms) >= 20.0
            && (self.acked_bps <= 0.0 || self.acked_bps >= 0.80 * self.sent_bps)
    }

    pub(super) fn loss_controller_update(&mut self, now_us: i64, recv_cnt: u32, lost_cnt: u32) {
        if self.loss_win_start_us == 0 {
            self.loss_win_start_us = now_us;
        }
        self.loss_win_recv = self.loss_win_recv.wrapping_add(recv_cnt);
        self.loss_win_lost = self.loss_win_lost.wrapping_add(lost_cnt);

        let total = self.loss_win_recv.wrapping_add(self.loss_win_lost);
        let elapsed_us = now_us - self.loss_win_start_us;
        let ready = total >= 100
            || (total >= 20 && elapsed_us >= 250_000)
            || (total >= 20 && self.loss_win_lost >= 10)
            || (self.loss_target_bps < self.max_bps
                && total >= 8
                && self.loss_win_lost == 0
                && elapsed_us >= 250_000)
            || elapsed_us >= 500_000;
        if !ready {
            return;
        }

        if total > 0 {
            self.judge_loss_window(now_us, total);
        }

        self.loss_win_recv = 0;
        self.loss_win_lost = 0;
        self.loss_win_start_us = now_us;
        self.advance_loss_win();
    }

    fn judge_loss_window(&mut self, now_us: i64, total: u32) {
        let loss_rate = f64::from(self.loss_win_lost) / f64::from(total);
        let sparse_sample = total < 15 || self.loss_win_lost < 3;
        let is_idle_alr = self.is_idle_alr();
        if !sparse_sample || loss_rate < self.last_loss_rate || loss_rate < 0.02 {
            self.last_loss_rate = loss_rate;
        }
        let queue_loss = loss_rate > 0.06
            && self.qdelay_ms >= 30.0
            && self.sent_bps >= 0.55 * f64::from(self.target_bps);
        let empty_queue_sparse = self.has_owd
            && self.qdelay_ms < 10.0
            && self.acked_bps >= 0.55 * self.sent_bps
            && self.loss_win_lost < 5
            && total < 25;
        let rtt_drop_reorder =
            self.owd_drop_us > 0 && now_us - self.owd_drop_us < 350_000 && self.qdelay_ms < 15.0;
        if (loss_rate > 0.10 || queue_loss)
            && !sparse_sample
            && !empty_queue_sparse
            && !rtt_drop_reorder
            && !is_idle_alr
        {
            let since_any_dec = if self.last_decrease_us > 0 {
                now_us - self.last_decrease_us
            } else {
                1_000_000
            };
            if (self.last_loss_decrease_us == 0 || now_us - self.last_loss_decrease_us >= 300_000)
                && since_any_dec >= 200_000
            {
                let factor = (1.0 - 0.5 * loss_rate).clamp(0.72, 0.88);
                let asym_fwd_q = self.qdelay_ms >= 15.0
                    && self.rtt_ms > 0.0
                    && self.min_rtt_ms > 0.0
                    && (self.rtt_ms - self.min_rtt_ms) < 1.50 * self.qdelay_ms;
                let saturated = self.acked_bps > 0.0
                    && self.sent_bps >= 0.55 * f64::from(self.target_bps)
                    && (self.qdelay_ms >= 30.0
                        || (loss_rate >= 0.15 && asym_fwd_q)
                        || (loss_rate >= 0.30 && self.acked_bps < 0.55 * self.sent_bps));
                let base = if saturated && self.acked_bps < f64::from(self.target_bps) {
                    self.acked_bps
                } else {
                    f64::from(self.target_bps)
                };
                self.loss_target_bps = self.clamp_bps(base * factor);
                if self.loss_target_bps < self.delay_target_bps {
                    self.delay_target_bps = self.loss_target_bps;
                }
                self.had_overuse = true;
                self.overuse_ep_start_us = 0;
                self.rate_state = RateState::Decrease;
                self.last_decrease_us = now_us;
                self.last_loss_decrease_us = now_us;
            }
        } else if loss_rate < 0.02 {
            if self.qdelay_ms < 30.0 {
                let was_loss_limited = self.loss_target_bps < self.max_bps;
                self.loss_target_bps = self.max_bps;
                if was_loss_limited
                    && self.qdelay_ms < 25.0
                    && (self.last_delay_max_us == 0 || now_us - self.last_delay_max_us >= 2_500_000)
                {
                    self.had_overuse = false;
                    self.rate_state = RateState::Increase;
                }
            } else if self.loss_target_bps < self.max_bps {
                self.recover_loss_target();
            }
        } else if loss_rate <= 0.05 && self.loss_target_bps < self.max_bps && self.qdelay_ms < 25.0
        {
            self.recover_loss_target();
        }
    }

    fn recover_loss_target(&mut self) {
        let recovered = f64::from(self.loss_target_bps) * 1.35 + 500_000.0;
        self.loss_target_bps = self.clamp_bps(recovered);
    }
}
