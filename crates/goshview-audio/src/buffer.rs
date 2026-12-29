//! Evens out the gaps between sound arriving from a network and a sound server
//! asking for it.

use std::collections::VecDeque;

use crate::{CHANNELS, SAMPLE_RATE};

const fn milliseconds(ms: usize) -> usize {
    SAMPLE_RATE as usize * ms / 1000 * CHANNELS
}

/// What is held before playing, so that a late packet is not heard as a gap.
const CUSHION: usize = milliseconds(40);
/// More than this and the sound lags the picture: the excess is dropped.
const LIMIT: usize = milliseconds(200);

/// Interleaved stereo waiting to be played.
#[derive(Debug, Default)]
pub struct JitterBuffer {
    samples: VecDeque<f32>,
    /// The cushion has been filled and is being played from.
    playing: bool,
}

impl JitterBuffer {
    /// Adds sound. A trailing half of a pair is ignored.
    pub fn push(&mut self, samples: &[f32]) {
        let (pairs, _) = samples.as_chunks::<CHANNELS>();
        self.samples.extend(pairs.as_flattened());
        if self.samples.len() > LIMIT {
            self.samples.drain(..self.samples.len() - CUSHION);
        }
    }

    /// Fills `out` with what is next, and with silence where there is nothing.
    pub fn fill(&mut self, out: &mut [f32]) {
        self.playing |= self.samples.len() >= CUSHION;
        if !self.playing {
            out.fill(0.0);
            return;
        }
        for sample in out {
            *sample = self.samples.pop_front().unwrap_or(0.0);
        }
        // Run dry: build the cushion again before going on.
        self.playing = !self.samples.is_empty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taken(buffer: &mut JitterBuffer, count: usize) -> Vec<f32> {
        let mut out = vec![9.0; count];
        buffer.fill(&mut out);
        out
    }

    #[test]
    fn waits_for_a_cushion_and_again_after_running_dry() {
        let mut buffer = JitterBuffer::default();
        buffer.push(&vec![0.5; CUSHION - 2]);
        assert!(taken(&mut buffer, 4).iter().all(|&s| s == 0.0));
        buffer.push(&[0.5, 0.5]);
        assert!(taken(&mut buffer, 4).iter().all(|&s| s == 0.5));
        let rest = taken(&mut buffer, CUSHION);
        assert_eq!(rest.iter().filter(|&&s| s == 0.5).count(), CUSHION - 4);
        assert_eq!(rest[CUSHION - 4..], [0.0; 4]);
        buffer.push(&[0.5, 0.5]);
        assert_eq!(taken(&mut buffer, 2), [0.0, 0.0]);
    }

    #[test]
    fn drops_the_oldest_rather_than_falling_behind() {
        let mut buffer = JitterBuffer::default();
        for block in 0..30 {
            buffer.push(&vec![block as f32; milliseconds(20)]);
        }
        assert!(buffer.samples.len() <= LIMIT);
        assert!(taken(&mut buffer, 2)[0] >= 20.0);
    }

    #[test]
    fn keeps_left_and_right_in_step() {
        let mut buffer = JitterBuffer::default();
        buffer.push(&[1.0, -1.0, 1.0]);
        assert_eq!(buffer.samples.len(), 2);
    }
}
