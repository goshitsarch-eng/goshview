//! How many pictures a second to ask a host for.
//!
//! A host spreads the bits its network carries over the pictures it sends. When
//! they are too few for the pictures asked for, every picture turns coarse
//! while much of the screen changes. Fewer pictures with more bits each look
//! better than that, so the rate asked for follows what the host can send.

use goshview_rtc::VideoCodec;

/// The rates asked for, as parts of the full one. Hosts keep their encoder
/// through a change to no less than half, so most steps cost no keyframe.
const STEPS: [(u32, u32); 5] = [(1, 4), (1, 3), (1, 2), (3, 4), (1, 1)];

/// How much more than a faster rate needs there must be before it is asked
/// for, so that a rate is not taken up only to be given up again.
const ROOM: f64 = 1.25;

/// The checks in a row that must find that room.
const PATIENCE: u8 = 3;

/// The bits a pixel of each picture needs for a changing screen to stay sharp.
fn needed(codec: VideoCodec) -> f64 {
    match codec {
        VideoCodec::H264 => 0.04,
        VideoCodec::H265 => 0.028,
    }
}

/// The rate to ask a host for, kept as low as its network makes necessary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pace {
    /// The rate asked for when there are bits enough.
    full: u32,
    step: usize,
    /// Checks in a row that found room for the next rate up.
    roomy: u8,
}

impl Pace {
    pub fn new(full: u32) -> Self {
        Self {
            full,
            step: STEPS.len() - 1,
            roomy: 0,
        }
    }

    /// Pictures a second to ask for now.
    pub fn rate(&self) -> u32 {
        self.rate_at(self.step)
    }

    pub fn is_full(&self) -> bool {
        self.step == STEPS.len() - 1
    }

    fn rate_at(&self, step: usize) -> u32 {
        let (part, of) = STEPS[step];
        (self.full * part / of).max(1)
    }

    /// Takes the bits a second a host sends, and the size of its pictures.
    /// Gives the rate to ask for, when that has changed.
    ///
    /// Down at once, as far as needed; up a step at a time, and only after the
    /// room for it has lasted.
    pub fn check(&mut self, bits: u64, width: u32, height: u32, codec: VideoCodec) -> Option<u32> {
        let pixels = f64::from(width) * f64::from(height);
        if bits == 0 || pixels == 0.0 {
            // A host that does not say is left alone.
            return None;
        }
        let affordable = bits as f64 / (pixels * needed(codec));
        let fits = (0..STEPS.len())
            .rev()
            .find(|&step| f64::from(self.rate_at(step)) <= affordable)
            .unwrap_or(0);
        if fits < self.step {
            self.roomy = 0;
            self.step = fits;
            return Some(self.rate());
        }
        let next = self.step + 1;
        if next < STEPS.len() && f64::from(self.rate_at(next)) * ROOM <= affordable {
            self.roomy += 1;
            if self.roomy >= PATIENCE {
                self.roomy = 0;
                self.step = next;
                return Some(self.rate());
            }
        } else {
            self.roomy = 0;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: (u32, u32) = (2560, 1440);

    fn check(pace: &mut Pace, megabits: f64, codec: VideoCodec) -> Option<u32> {
        pace.check((megabits * 1e6) as u64, WIDE.0, WIDE.1, codec)
    }

    #[test]
    fn a_fast_network_keeps_the_full_rate() {
        let mut pace = Pace::new(60);
        for _ in 0..20 {
            assert_eq!(check(&mut pace, 50.0, VideoCodec::H264), None);
        }
        assert!(pace.is_full());
        assert_eq!(pace.rate(), 60);
    }

    #[test]
    fn a_slow_network_gets_fewer_pictures_at_once() {
        let mut pace = Pace::new(60);
        // 5 Mbit/s over 3.7 million pixels pays for 33 pictures a second.
        assert_eq!(check(&mut pace, 5.0, VideoCodec::H264), Some(30));
        assert!(!pace.is_full());
        assert_eq!(check(&mut pace, 5.0, VideoCodec::H264), None);
        // And far too few bits for anything gets the slowest rate, no slower.
        assert_eq!(check(&mut pace, 0.3, VideoCodec::H264), Some(15));
        assert_eq!(check(&mut pace, 0.1, VideoCodec::H264), None);
        assert_eq!(pace.rate(), 15);
    }

    #[test]
    fn h265_needs_fewer_bits_for_the_same_rate() {
        let (mut h264, mut h265) = (Pace::new(60), Pace::new(60));
        assert_eq!(check(&mut h264, 7.0, VideoCodec::H264), Some(45));
        assert_eq!(check(&mut h265, 7.0, VideoCodec::H265), None);
    }

    #[test]
    fn the_rate_comes_back_a_step_at_a_time_once_room_has_lasted() {
        let mut pace = Pace::new(60);
        assert_eq!(check(&mut pace, 1.0, VideoCodec::H264), Some(15));
        // Room that comes and goes changes nothing.
        for _ in 0..4 {
            assert_eq!(check(&mut pace, 50.0, VideoCodec::H264), None);
            assert_eq!(check(&mut pace, 50.0, VideoCodec::H264), None);
            assert_eq!(check(&mut pace, 2.5, VideoCodec::H264), None);
        }
        let mut rates = Vec::new();
        for _ in 0..12 {
            rates.extend(check(&mut pace, 50.0, VideoCodec::H264));
        }
        assert_eq!(rates, [20, 30, 45, 60]);
        assert!(pace.is_full());
    }

    #[test]
    fn just_enough_for_a_rate_does_not_go_back_and_forth() {
        let mut pace = Pace::new(60);
        // 8.8 Mbit/s is what 60 a second needs; a little under gives 45.
        assert_eq!(check(&mut pace, 8.7, VideoCodec::H264), Some(45));
        for _ in 0..10 {
            assert_eq!(check(&mut pace, 9.0, VideoCodec::H264), None);
            assert_eq!(check(&mut pace, 8.7, VideoCodec::H264), None);
        }
    }

    #[test]
    fn a_host_that_says_nothing_is_left_alone() {
        let mut pace = Pace::new(60);
        assert_eq!(pace.check(0, 2560, 1440, VideoCodec::H264), None);
        assert_eq!(pace.check(1_000_000, 0, 0, VideoCodec::H264), None);
        assert!(pace.is_full());
        // Other full rates keep their own steps.
        let mut slow = Pace::new(30);
        assert_eq!(slow.check(1_000_000, 2560, 1440, VideoCodec::H264), Some(7));
    }
}
