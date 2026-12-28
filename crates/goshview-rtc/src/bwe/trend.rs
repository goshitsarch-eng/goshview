//! Burst grouping and the trendline delay-gradient detector (`bwe/trend.h`).

use super::BandwidthUsage;

const BURST_GROUP_US: i64 = 5_000;
const BURST_MAX_RECV_US: i64 = 35_000;
const TREND_GAIN: f64 = 4.0;
const TREND_SMOOTH: f64 = 0.9;
const K_UP: f64 = 0.0087;
const K_DOWN: f64 = 0.00018;
const MIN_THRESH_MS: f64 = 6.0;
const MAX_THRESH_MS: f64 = 600.0;
const MAX_THRESH_DT_MS: f64 = 100.0;
pub(super) const OVERUSE_TIME_MS: f64 = 85.0;
const INITIAL_THRESH_MS: f64 = 12.5;
const WINDOW: usize = 20;

/// Packets sent within a few milliseconds of each other, timed as one.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Burst {
    first_send_us: i64,
    last_send_us: i64,
    first_recv_us: i64,
    last_recv_us: i64,
}

impl Burst {
    fn new(send_us: i64, recv_us: i64) -> Self {
        Self {
            first_send_us: send_us,
            last_send_us: send_us,
            first_recv_us: recv_us,
            last_recv_us: recv_us,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct TrendPoint {
    arrival_ms: f64,
    smoothed_delay_ms: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Trendline {
    prev_burst: Option<Burst>,
    cur_burst: Option<Burst>,
    accumulated_delay_ms: f64,
    smoothed_delay_ms: f64,
    first_arrival_ms: Option<f64>,
    last_trend_arrival_ms: f64,
    prev_modified_trend: f64,
    pub(super) threshold_ms: f64,
    overuse_time_ms: f64,
    overuse_counter: u32,
    pub(super) num_deltas: u32,
    hist: [TrendPoint; WINDOW],
    count: usize,
    head: usize,
    pub(super) bw_state: BandwidthUsage,
}

impl Trendline {
    pub(super) fn new() -> Self {
        Self {
            prev_burst: None,
            cur_burst: None,
            accumulated_delay_ms: 0.0,
            smoothed_delay_ms: 0.0,
            first_arrival_ms: None,
            last_trend_arrival_ms: 0.0,
            prev_modified_trend: 0.0,
            threshold_ms: INITIAL_THRESH_MS,
            overuse_time_ms: 0.0,
            overuse_counter: 0,
            num_deltas: 0,
            hist: [TrendPoint::default(); WINDOW],
            count: 0,
            head: 0,
            bw_state: BandwidthUsage::Normal,
        }
    }

    /// Forgets the delay history, keeping the count of deltas seen.
    pub(super) fn reset_bursts(&mut self) {
        self.prev_burst = None;
        self.cur_burst = None;
        self.accumulated_delay_ms = 0.0;
        self.smoothed_delay_ms = 0.0;
        self.first_arrival_ms = None;
        self.prev_modified_trend = 0.0;
        self.threshold_ms = INITIAL_THRESH_MS;
        self.count = 0;
        self.head = 0;
        self.overuse_time_ms = -1.0;
        self.overuse_counter = 0;
        self.bw_state = BandwidthUsage::Normal;
    }

    /// Least-squares slope of smoothed delay over arrival time.
    fn linear_fit(&self) -> f64 {
        if self.count < 2 {
            return 0.0;
        }
        // Summed in slot order, not arrival order, to match the C rounding.
        let points = &self.hist[..self.count];
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        for p in points {
            sum_x += p.arrival_ms;
            sum_y += p.smoothed_delay_ms;
        }
        let x_avg = sum_x / self.count as f64;
        let y_avg = sum_y / self.count as f64;
        let mut num = 0.0;
        let mut den = 0.0;
        for p in points {
            let dx = p.arrival_ms - x_avg;
            let dy = p.smoothed_delay_ms - y_avg;
            num += dx * dy;
            den += dx * dx;
        }
        if den <= 1e-9 {
            return 0.0;
        }
        num / den
    }

    fn update(&mut self, recv_time_ms: f64, delay_delta_ms: f64) {
        let first_arrival_ms = match self.first_arrival_ms {
            Some(first) => first,
            None => {
                self.first_arrival_ms = Some(recv_time_ms);
                self.last_trend_arrival_ms = recv_time_ms;
                recv_time_ms
            }
        };

        let delta_t_ms = (recv_time_ms - self.last_trend_arrival_ms).clamp(0.0, 500.0);
        self.last_trend_arrival_ms = recv_time_ms;

        self.num_deltas += 1;
        if self.num_deltas > 1000 {
            self.num_deltas = 1000;
        }

        self.accumulated_delay_ms += delay_delta_ms;
        self.smoothed_delay_ms = TREND_SMOOTH * self.smoothed_delay_ms
            + (1.0 - TREND_SMOOTH) * self.accumulated_delay_ms;

        self.hist[self.head] = TrendPoint {
            arrival_ms: recv_time_ms - first_arrival_ms,
            smoothed_delay_ms: self.smoothed_delay_ms,
        };
        self.head = (self.head + 1) % WINDOW;
        if self.count < WINDOW {
            self.count += 1;
        }

        let mut trend = 0.0;
        if self.count >= 5 {
            trend = self.linear_fit();
        }

        let min_deltas = if self.num_deltas < 60 {
            f64::from(self.num_deltas)
        } else {
            60.0
        };
        let modified_trend = min_deltas * trend * TREND_GAIN;

        if modified_trend > self.threshold_ms {
            if self.overuse_time_ms < 0.0 {
                self.overuse_time_ms = delta_t_ms * 0.5;
            } else {
                self.overuse_time_ms += delta_t_ms;
            }
            self.overuse_counter = self.overuse_counter.saturating_add(1);
            if self.overuse_time_ms > OVERUSE_TIME_MS
                && self.overuse_counter > 1
                && modified_trend >= self.prev_modified_trend
            {
                self.overuse_time_ms = 0.0;
                self.overuse_counter = 0;
                self.bw_state = BandwidthUsage::Overuse;
            }
        } else if modified_trend < -self.threshold_ms {
            self.overuse_time_ms = -1.0;
            self.overuse_counter = 0;
            self.bw_state = BandwidthUsage::Underuse;
        } else {
            self.overuse_time_ms = -1.0;
            self.overuse_counter = 0;
            self.bw_state = BandwidthUsage::Normal;
        }

        let abs_trend = modified_trend.abs();
        if abs_trend <= self.threshold_ms + 15.0 {
            let thresh_dt_ms = if delta_t_ms > MAX_THRESH_DT_MS {
                MAX_THRESH_DT_MS
            } else {
                delta_t_ms
            };
            if abs_trend < self.threshold_ms {
                self.threshold_ms -= K_DOWN * self.threshold_ms * thresh_dt_ms;
            } else {
                self.threshold_ms += K_UP * (abs_trend - self.threshold_ms) * thresh_dt_ms;
            }
            self.threshold_ms = self.threshold_ms.clamp(MIN_THRESH_MS, MAX_THRESH_MS);
        }

        self.prev_modified_trend = modified_trend;
    }

    /// Adds an acknowledged packet; a packet that opens a new burst closes the
    /// previous one and feeds the detector.
    pub(super) fn add_packet(&mut self, send_us: i64, recv_us: i64) {
        let Some(cur) = self.cur_burst.as_mut() else {
            self.cur_burst = Some(Burst::new(send_us, recv_us));
            return;
        };

        if send_us < cur.first_send_us {
            return;
        }

        if send_us - cur.first_send_us <= BURST_GROUP_US
            && recv_us - cur.first_recv_us <= BURST_MAX_RECV_US
        {
            if send_us >= cur.last_send_us {
                cur.last_send_us = send_us;
                cur.last_recv_us = recv_us;
            }
            return;
        }

        let cur = *cur;
        if let Some(prev) = self.prev_burst {
            let send_delta_ms = (cur.last_send_us - prev.last_send_us) as f64 / 1000.0;
            let recv_delta_ms = (cur.last_recv_us - prev.last_recv_us) as f64 / 1000.0;
            if (0.0..1000.0).contains(&send_delta_ms)
                && (send_delta_ms > 0.0 || recv_delta_ms > 5.0)
                && recv_delta_ms > -1000.0
                && recv_delta_ms < 2000.0
            {
                let delay_delta_ms = recv_delta_ms - send_delta_ms;
                let recv_time_ms = cur.last_recv_us as f64 / 1000.0;
                self.update(recv_time_ms, delay_delta_ms);
            }
        }

        self.prev_burst = Some(cur);
        self.cur_burst = Some(Burst::new(send_us, recv_us));
    }
}
