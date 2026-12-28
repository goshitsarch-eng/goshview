//! Capture timestamps to media clocks (port of `shared/media_clock.h`). These
//! smooth over capture jitter so that audio advances by exact frame steps and
//! video timestamps never repeat.

/// Largest drift of capture timestamps tolerated before re-anchoring (50 ms).
pub const AUDIO_MAX_DRIFT_SAMPLES: i32 = 2400;
pub const AUDIO_MAX_DRIFT_US: i64 = 50_000;

/// Sample-counted audio presentation time in microseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioClock {
    anchor_pts_us: i64,
    frames_since_anchor: u64,
    anchored: bool,
}

impl AudioClock {
    pub fn anchored_at(pts_us: i64) -> Self {
        Self {
            anchor_pts_us: pts_us,
            frames_since_anchor: 0,
            anchored: true,
        }
    }

    fn elapsed_us(&self, sample_rate: u32) -> i64 {
        (self.frames_since_anchor.wrapping_mul(1_000_000) / u64::from(sample_rate.max(1))) as i64
    }

    /// The presentation time of the next `frames` samples, which are consumed.
    pub fn take(&mut self, frames: u64, sample_rate: u32) -> i64 {
        let pts = self
            .anchor_pts_us
            .wrapping_add(self.elapsed_us(sample_rate));
        self.frames_since_anchor = self.frames_since_anchor.wrapping_add(frames);
        pts
    }

    /// Checks a capture buffer against the clock and returns `true` if the
    /// clock was re-anchored (the caller then drops any partial frame).
    /// `buffer_pts_us` seeds an unanchored clock even if `has_buffer_pts` is
    /// false.
    #[allow(clippy::too_many_arguments)]
    pub fn sync(
        &mut self,
        buffer_pts_us: i64,
        has_buffer_pts: bool,
        last_sent_pts_us: Option<i64>,
        sample_rate: u32,
        frame_samples: u32,
        discontinuity: bool,
    ) -> bool {
        let min_step_us =
            (u64::from(frame_samples) * 1_000_000 / u64::from(sample_rate.max(1))) as i64;
        // Never step back over audio already sent.
        let monotonic = |pts: i64| match last_sent_pts_us {
            Some(last) => pts.max(last.wrapping_add(min_step_us)),
            None => pts,
        };
        if !self.anchored || discontinuity {
            *self = Self::anchored_at(monotonic(buffer_pts_us));
            return true;
        }
        if has_buffer_pts {
            let expected = self
                .anchor_pts_us
                .wrapping_add(self.elapsed_us(sample_rate));
            let drift = buffer_pts_us.wrapping_sub(expected);
            // Once sending, running ahead of capture is left alone.
            if drift > AUDIO_MAX_DRIFT_US
                || (last_sent_pts_us.is_none() && drift < -AUDIO_MAX_DRIFT_US)
            {
                *self = Self::anchored_at(monotonic(buffer_pts_us));
                return true;
            }
        }
        false
    }
}

/// The 48 kHz RTP timestamp of the audio stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioRtpClock {
    rtp_ts: u32,
    last_sent_ts: Option<u32>,
    anchored: bool,
}

impl AudioRtpClock {
    fn not_before_next(&self, ts: u32, frame_samples: u32) -> u32 {
        match self.last_sent_ts {
            Some(last) if (ts.wrapping_sub(last) as i32) < frame_samples as i32 => {
                last.wrapping_add(frame_samples)
            }
            _ => ts,
        }
    }

    /// Like [`AudioClock::sync`]; `accumulated_frames` is what the current
    /// partial frame already holds.
    pub fn sync(
        &mut self,
        buffer_ts: u32,
        has_buffer_ts: bool,
        accumulated_frames: u32,
        frame_samples: u32,
        discontinuity: bool,
    ) -> bool {
        if !self.anchored || discontinuity {
            self.rtp_ts = self.not_before_next(buffer_ts, frame_samples);
            self.anchored = true;
            return true;
        }
        if has_buffer_ts {
            let expected = self.rtp_ts.wrapping_add(accumulated_frames);
            let drift = buffer_ts.wrapping_sub(expected) as i32;
            if drift > AUDIO_MAX_DRIFT_SAMPLES
                || (self.last_sent_ts.is_none() && drift < -AUDIO_MAX_DRIFT_SAMPLES)
            {
                self.rtp_ts = self.not_before_next(buffer_ts, frame_samples);
                return true;
            }
        }
        false
    }

    /// The timestamp of the frame about to be sent; advances past it.
    pub fn commit(&mut self, frame_samples: u32) -> u32 {
        let sent = self.rtp_ts;
        self.last_sent_ts = Some(sent);
        self.rtp_ts = self.rtp_ts.wrapping_add(frame_samples);
        sent
    }
}

/// Keeps video presentation times at least one 90 kHz tick apart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoClock {
    last_pts_us: u64,
}

impl VideoClock {
    pub fn next_pts_us(&mut self, pts_us: u64) -> u64 {
        let ticks = |us: u64| us.wrapping_mul(9) / 100;
        let last_tick = ticks(self.last_pts_us);
        let pts = if ticks(pts_us) <= last_tick {
            (last_tick + 1).wrapping_mul(100).wrapping_add(8) / 9
        } else {
            pts_us
        };
        self.last_pts_us = pts;
        pts
    }
}
