//! When to ask for the next frame, and when to repeat the last one.
//!
//! Shared by every capture, so that a still screen is treated the same however
//! it is captured.

use std::time::{Duration, Instant};

/// How long after each frame of a still screen the next repeat follows. The
/// encoder uses them to sharpen the picture, then capture goes quiet.
pub(crate) const SETTLE_STEPS: [Duration; 6] = [
    Duration::from_millis(35),
    Duration::from_millis(50),
    Duration::from_millis(70),
    Duration::from_millis(95),
    Duration::from_millis(120),
    Duration::from_millis(150),
];

/// How long a request for damage must go unanswered before the screen counts
/// as still.
const QUIET: Duration = Duration::from_millis(35);

/// A request is sent this much early, so that it is waiting when the
/// compositor next draws.
const SLACK: Duration = Duration::from_millis(2);

/// Holds frames to a maximum rate.
#[derive(Debug)]
pub struct Pacer {
    fps: u32,
    /// When the next frame belongs on an ideal schedule at `fps`.
    next: Option<Instant>,
}

impl Pacer {
    pub fn new(fps: u32) -> Self {
        Self { fps, next: None }
    }

    pub fn interval(&self) -> Duration {
        Duration::from_secs(1) / self.fps.max(1)
    }

    /// Returns whether the rate changed.
    pub fn set_fps(&mut self, fps: u32) -> bool {
        let changed = fps != self.fps;
        if changed {
            self.fps = fps;
            self.next = None;
        }
        changed
    }

    /// A new frame arrived. Returns when to ask for the one after it.
    /// `monitor_hz` is 0 when the output reports no refresh rate.
    pub fn frame_ready(&mut self, now: Instant, monitor_hz: u32) -> Instant {
        // The compositor already holds frames to the refresh rate.
        if monitor_hz > 0 && self.fps >= monitor_hz {
            self.next = None;
            return now;
        }
        // The schedule advances by whole intervals, so that a rate that does
        // not divide the refresh rate still averages out. A frame may be up to
        // a refresh late without moving the schedule; later than that, say
        // after the screen was still, the schedule restarts.
        let refresh = Duration::from_secs(1) / if monitor_hz > 0 { monitor_hz } else { 60 };
        let late = refresh.min(self.interval());
        let earliest = now.checked_sub(late).unwrap_or(now);
        let this = self.next.map_or(now, |next| next.max(earliest));
        let next = this + self.interval();
        self.next = Some(next);
        next.checked_sub(SLACK).unwrap_or(next).max(now)
    }
}

/// The repeats that follow the last change of the screen.
#[derive(Debug)]
pub struct Settle {
    left: usize,
    last: Instant,
    /// Repeat at once, whether or not the screen is still.
    forced: bool,
}

impl Settle {
    pub fn new(now: Instant) -> Self {
        Self {
            left: 0,
            last: now,
            forced: false,
        }
    }

    /// A new frame arrived: start over.
    pub fn frame_ready(&mut self, now: Instant) {
        *self = Self {
            left: SETTLE_STEPS.len(),
            last: now,
            forced: false,
        };
    }

    /// Someone wants the picture again now, say for a keyframe.
    pub fn request(&mut self, now: Instant) {
        *self = Self {
            left: SETTLE_STEPS.len(),
            last: now,
            forced: true,
        };
    }

    /// When the next repeat is due. `interval` is the shortest time allowed
    /// between frames. `quiet_since` is when the screen was last seen to
    /// change, or `None` while that is unknown.
    pub fn due(&self, interval: Duration, quiet_since: Option<Instant>) -> Option<Instant> {
        if self.left == 0 {
            return None;
        }
        if self.forced {
            return Some(self.last);
        }
        let step = SETTLE_STEPS[SETTLE_STEPS.len() - self.left];
        Some((self.last + step.max(interval)).max(quiet_since? + QUIET))
    }

    /// The repeat that was due has been dealt with.
    pub fn step(&mut self, now: Instant) {
        self.left = self.left.saturating_sub(1);
        self.last = now;
        self.forced = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Frame times from a compositor that draws a changing screen `hz` times a
    /// second and answers each request at its next draw.
    fn animate(fps: u32, hz: u32, monitor_hz: u32, seconds: u32) -> Vec<Duration> {
        let start = Instant::now();
        let period = Duration::from_secs(1) / hz;
        let mut pacer = Pacer::new(fps);
        let mut frames = Vec::new();
        let mut draw = start;
        let mut ask = start;
        while draw + period / 2 < start + Duration::from_secs(seconds.into()) {
            if ask <= draw {
                frames.push(draw - start);
                ask = pacer.frame_ready(draw, monitor_hz);
            }
            draw += period;
        }
        frames
    }

    #[test]
    fn never_exceeds_the_requested_rate() {
        for fps in [1, 5, 10, 15, 24, 30, 45, 50, 59] {
            for monitor_hz in [0, 60] {
                let got = animate(fps, 60, monitor_hz, 10).len() as u32;
                let want = fps * 10;
                assert!(got <= want + 2, "{fps} fps: {got} frames in 10 s");
                assert!(got + 2 >= want * 9 / 10, "{fps} fps: only {got}");
            }
        }
    }

    #[test]
    fn spaces_frames_evenly_when_the_rate_divides_the_refresh_rate() {
        for fps in [10, 15, 30] {
            let frames = animate(fps, 60, 60, 2);
            for pair in frames.windows(2) {
                let gap = pair[1] - pair[0];
                assert!(
                    gap.abs_diff(Duration::from_secs(1) / fps) < ms(1),
                    "{fps} fps: {gap:?}"
                );
            }
        }
    }

    #[test]
    fn does_not_burst_after_the_screen_was_still() {
        let start = Instant::now();
        let mut pacer = Pacer::new(10);
        pacer.frame_ready(start, 60);
        let after_idle = start + ms(5000);
        assert!(pacer.frame_ready(after_idle, 60) - after_idle >= ms(80));
    }

    #[test]
    fn follows_the_compositor_at_or_above_its_refresh_rate() {
        assert_eq!(animate(60, 60, 60, 1).len(), 60);
        assert_eq!(animate(120, 60, 60, 1).len(), 60);
        assert_eq!(animate(120, 60, 0, 1).len(), 60);
    }

    #[test]
    fn repeats_a_still_screen_at_growing_intervals() {
        let start = Instant::now();
        let mut settle = Settle::new(start);
        assert_eq!(settle.due(ms(16), Some(start)), None);

        settle.frame_ready(start);
        let mut times = Vec::new();
        while let Some(due) = settle.due(ms(16), Some(start)) {
            times.push((due - start).as_millis());
            settle.step(due);
        }
        assert_eq!(times, [35, 85, 155, 250, 370, 520]);
    }

    #[test]
    fn repeats_do_not_exceed_the_frame_rate() {
        let start = Instant::now();
        let mut settle = Settle::new(start);
        settle.frame_ready(start);
        let mut last = start;
        while let Some(due) = settle.due(ms(100), Some(start)) {
            assert!(due - last >= ms(100));
            last = due;
            settle.step(due);
        }
    }

    #[test]
    fn a_low_frame_rate_does_not_repeat_a_moving_screen() {
        let start = Instant::now();
        let mut settle = Settle::new(start);
        settle.frame_ready(start);
        // Nothing asked for yet, so nothing is known about the screen.
        assert_eq!(settle.due(ms(200), None), None);
        // Asked at 198 ms; a change would arrive with the next draw.
        let due = settle.due(ms(200), Some(start + ms(198))).unwrap();
        assert_eq!(due - start, ms(233));
    }

    #[test]
    fn a_requested_repeat_comes_at_once() {
        let start = Instant::now();
        let mut settle = Settle::new(start);
        settle.request(start);
        assert_eq!(settle.due(ms(200), None), Some(start));
        settle.step(start);
        assert_eq!(settle.due(ms(16), Some(start)), Some(start + ms(50)));
    }
}
