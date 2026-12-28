//! Applying a feedback message to the estimator (`bwe.c`).

use super::feedback::REFERENCE_US;
use super::owd::SILENCE_US;
use super::{
    BandwidthEstimator, FB_WIN, FeedbackError, PKT_MASK, PacketStatus, RateState, Report,
    START_BPS, TransportFeedback,
};

/// Keeps a peer that sends absurd reference times from overflowing later
/// arithmetic. Far beyond anything a real clock reaches.
const MAX_REMOTE_TIME_US: i64 = 1 << 60;

/// Totals gathered while walking the packets of one feedback message.
#[derive(Default)]
struct Tally {
    acked_bytes: u32,
    burst_bytes: u32,
    burst_us: i64,
    recv_cnt: u32,
    lost_cnt: u32,
    /// Smallest and latest one-way delay.
    owd: Option<(i64, i64)>,
    max_send_us: Option<i64>,
}

impl BandwidthEstimator {
    /// Processes one RTCP transport-cc feedback message received at `now_us`.
    ///
    /// Returns the new target when it should be passed on to the encoder:
    /// after a change of 5% or more, or, for smaller changes, at most every
    /// 200 ms. A malformed message leaves the estimator untouched.
    pub fn on_twcc_feedback(
        &mut self,
        pkt: &[u8],
        now_us: i64,
    ) -> Result<Option<u32>, FeedbackError> {
        let feedback = TransportFeedback::parse(pkt)?;
        self.unwrap_reference_time(feedback.reference_time);
        let silence_restarted = self.handle_silence(now_us);
        let tally = self.apply_statuses(&feedback, now_us, silence_restarted);

        if tally.burst_bytes >= 16384 {
            self.burst_delivery_bps = f64::from(tally.burst_bytes) * 8_000_000.0
                / tally.burst_us.saturating_add(250) as f64;
        }
        if let Some((min_owd_us, last_owd_us)) = tally.owd {
            self.owd_update(now_us, min_owd_us, last_owd_us, silence_restarted);
        }
        if let Some(max_send_us) = tally.max_send_us {
            self.fb_max_send_us = max_send_us;
            self.has_fb_max_send = true;
        }
        self.ack_estimator_update(now_us, tally.acked_bytes);
        self.aimd_update(now_us);
        self.loss_controller_update(now_us, tally.recv_cnt, tally.lost_cnt);
        self.update_target(now_us);
        Ok(self.notification(now_us))
    }

    /// Extends the 24-bit reference time into a continuous receive clock that
    /// starts at zero.
    fn unwrap_reference_time(&mut self, reference_time: u32) {
        if !self.has_ref_time {
            self.has_ref_time = true;
            self.ref_time_base_us = 0;
        } else {
            let diff = reference_time.wrapping_sub(self.last_ref_time_24) & 0xFF_FFFF;
            // Sign-extend from 24 bits.
            let diff = (diff << 8) as i32 >> 8;
            self.ref_time_base_us = self
                .ref_time_base_us
                .saturating_add(i64::from(diff) * REFERENCE_US)
                .clamp(-MAX_REMOTE_TIME_US, MAX_REMOTE_TIME_US);
        }
        self.last_ref_time_24 = reference_time;
    }

    /// Discards stale measurements after a long gap between feedback messages.
    /// Returns true if the gap was because nothing was being sent, in which
    /// case the controller restarts.
    fn handle_silence(&mut self, now_us: i64) -> bool {
        if !(self.has_owd && now_us > self.last_owd_us && now_us - self.last_owd_us >= SILENCE_US) {
            return false;
        }
        self.burst_delivery_bps = 0.0;
        let sender_was_idle = self.sender_idle_gap_us > self.last_owd_us
            || (self.last_send_us > 0
                && now_us > self.last_send_us
                && now_us - self.last_send_us >= SILENCE_US);
        if sender_was_idle {
            self.restart_after_silence(now_us);
            return true;
        }
        self.trend.reset_bursts();
        self.ack_window.clear();
        self.acked_bps = 0.0;
        self.fast_acked_bps = 0.0;
        self.last_rate_update_us = now_us;
        self.roam_pause_until_us = 0;
        self.last_pkt_recv_us = 0;
        self.last_pkt_send_us = 0;
        if self.last_delay_max_us > 0 {
            self.last_delay_max_us = now_us;
        }
        false
    }

    fn restart_after_silence(&mut self, now_us: i64) {
        self.trend.reset_bursts();
        self.ack_window.clear();
        self.acked_bps = 0.0;
        self.fast_acked_bps = 0.0;
        self.sent_window.clear();
        self.sent_bps = 0.0;
        self.loss_win_recv = 0;
        self.loss_win_lost = 0;
        self.loss_win_start_us = now_us;
        self.advance_loss_win();
        self.last_loss_rate = 0.0;
        self.loss_target_bps = self.max_bps;
        self.had_overuse = false;
        self.last_delay_max_us = 0;
        self.rate_state = RateState::Increase;
        self.last_rate_update_us = now_us;
        let restart_bps = self.clamp_bps(START_BPS);
        if self.delay_target_bps < restart_bps {
            self.delay_target_bps = restart_bps;
        }
        self.idle_exit_us = now_us;
        self.burst_ramp_until_us = now_us + 2_800_000;
        self.roam_pause_until_us = 0;
        self.last_pkt_recv_us = 0;
        self.last_pkt_send_us = 0;
    }

    fn apply_statuses(
        &mut self,
        feedback: &TransportFeedback,
        now_us: i64,
        silence_restarted: bool,
    ) -> Tally {
        let mut tally = Tally::default();
        let mut recv_time_us = self.ref_time_base_us;
        let mut seq = feedback.base_seq;

        for &status in &feedback.packets {
            // The receive clock advances whether or not the packet is known.
            let arrival_us = status.delta_us().map(|delta_us| {
                recv_time_us += delta_us;
                recv_time_us
            });

            let slot = usize::from(seq) & PKT_MASK;
            let sent = self.sent_ring[slot];
            if !sent.valid || sent.twcc_seq != seq {
                if sent.valid && self.has_sent_seq {
                    self.count_forgotten_packet(seq, status, &mut tally);
                }
            } else if status == PacketStatus::NotReceived {
                if sent.reported == Report::None {
                    self.sent_ring[slot].reported = Report::Lost;
                    self.sent_ring[slot].loss_win_id = 0;
                    self.fb_bitmap_set(seq);
                    // Old losses say nothing about the path as it is now.
                    if !silence_restarted
                        && (now_us <= sent.send_time_us || now_us - sent.send_time_us < 1_500_000)
                    {
                        self.sent_ring[slot].loss_win_id = self.loss_win_id;
                        tally.lost_cnt += 1;
                    }
                }
            } else if sent.reported != Report::Received {
                // A late arrival takes back the loss counted for it.
                if sent.reported == Report::Lost
                    && sent.loss_win_id == self.loss_win_id
                    && self.loss_win_lost > 0
                {
                    self.loss_win_lost -= 1;
                }
                self.sent_ring[slot].reported = Report::Received;
                self.sent_ring[slot].loss_win_id = 0;
                self.fb_bitmap_set(seq);
                tally.acked_bytes = tally.acked_bytes.wrapping_add(u32::from(sent.size_bytes));
                tally.recv_cnt += 1;
                if let Some(arrival_us) = arrival_us {
                    self.on_arrival(
                        seq,
                        sent.send_time_us,
                        sent.size_bytes,
                        arrival_us,
                        now_us,
                        &mut tally,
                    );
                }
            }
            seq = seq.wrapping_add(1);
        }
        tally
    }

    /// A packet that has left the send history still counts towards the loss
    /// rate, once.
    fn count_forgotten_packet(&mut self, seq: u16, status: PacketStatus, tally: &mut Tally) {
        let age = self.last_sent_seq.wrapping_sub(seq);
        let is_recent = age as i16 >= 0 && usize::from(age) < FB_WIN;
        if is_recent && !self.fb_bitmap_test(seq) {
            self.fb_bitmap_set(seq);
            if status.is_received() {
                tally.recv_cnt += 1;
            } else {
                tally.lost_cnt += 1;
            }
        }
    }

    /// Timing of a newly acknowledged packet.
    fn on_arrival(
        &mut self,
        seq: u16,
        send_us: i64,
        size_bytes: u16,
        arrival_us: i64,
        now_us: i64,
        tally: &mut Tally,
    ) {
        let owd_us = arrival_us - send_us;
        if self.last_pkt_recv_us != 0 && send_us >= self.last_pkt_send_us {
            let send_gap = send_us - self.last_pkt_send_us;
            let recv_gap = arrival_us - self.last_pkt_recv_us;
            let seq_gap = seq.wrapping_sub(self.last_pkt_seq);
            if seq_gap == 1 && send_gap < 250 && recv_gap >= 0 {
                tally.burst_bytes = tally.burst_bytes.wrapping_add(u32::from(size_bytes));
                tally.burst_us = tally.burst_us.saturating_add(recv_gap);
            }
            // A stall in arrivals that the sender did not cause, as when a
            // wireless client roams, is not congestion.
            let consec = seq_gap <= 2;
            if (send_gap < 100_000
                && recv_gap >= 95_000
                && recv_gap - send_gap >= 85_000
                && (consec || self.sent_bps >= 400_000.0))
                || (consec
                    && self.sent_bps >= 600_000.0
                    && send_gap < 80_000
                    && recv_gap >= 75_000
                    && recv_gap - send_gap >= 65_000)
            {
                self.roam_pause_until_us = now_us + 500_000;
            }
        }
        if self.last_pkt_recv_us == 0 || send_us > self.last_pkt_send_us {
            self.last_pkt_recv_us = arrival_us;
            self.last_pkt_send_us = send_us;
            self.last_pkt_seq = seq;
        }
        if !self.has_fb_max_send || send_us >= self.fb_max_send_us {
            let min_owd_us = tally.owd.map_or(owd_us, |(min, _)| min.min(owd_us));
            tally.owd = Some((min_owd_us, owd_us));
        }
        tally.max_send_us = Some(tally.max_send_us.map_or(send_us, |max| max.max(send_us)));
        self.trend.add_packet(send_us, arrival_us);
    }

    /// Combines the two controllers and drains a standing queue.
    fn update_target(&mut self, now_us: i64) {
        let mut combined = self.delay_target_bps.min(self.loss_target_bps);
        let sustained_qdelay = self.has_owd
            && now_us - self.last_owd_change_us < 500_000
            && self.qdelay_high_since_us > 0
            && now_us - self.qdelay_high_since_us >= 1_000_000;
        let roam_pause = self.roam_pause_until_us > now_us && self.last_loss_rate < 0.05;
        if !self.is_idle_alr()
            && !roam_pause
            && (!self.is_semi_idle_healthy() || sustained_qdelay)
            && self.had_overuse
            && now_us - self.last_owd_change_us < 500_000
            && (self.qdelay_ms > 130.0 || self.is_severe_mismatch())
        {
            let drain_factor = if self.qdelay_ms > 150.0 { 0.35 } else { 0.55 };
            let mut drain_ref = if self.acked_bps > 0.0 {
                self.acked_bps
            } else {
                f64::from(combined)
            };
            if self.fast_acked_bps > 0.0
                && self.fast_acked_bps < drain_ref
                && self.sent_bps >= 2_500_000.0
                && self.fast_acked_bps < 0.38 * self.sent_bps
            {
                drain_ref = self.fast_acked_bps;
            }
            let drain_floor = self.clamp_bps(0.55 * f64::from(self.delay_target_bps));
            let drain_bps = self.clamp_bps(drain_ref * drain_factor).max(drain_floor);
            combined = combined.min(drain_bps);
        }
        self.target_bps = self.clamp_bps(f64::from(combined));
    }

    fn notification(&mut self, now_us: i64) -> Option<u32> {
        let prev = self.last_notified_bps;
        let diff = self.target_bps.abs_diff(prev);
        // Wraps like the C, which only matters above 214 Mbit/s of change.
        let significant = prev == 0 || diff.wrapping_mul(20) >= prev;
        let periodic = self.target_bps != prev
            && (self.last_notify_us == 0 || now_us - self.last_notify_us >= 200_000);
        if significant || periodic {
            self.mark_notified(now_us);
            Some(self.target_bps)
        } else {
            None
        }
    }
}
