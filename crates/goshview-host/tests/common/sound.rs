//! Listening to what a viewer receives.

use std::f64::consts::TAU;

use goshview_opus::{FRAME_SAMPLES, FRAME_SIZE};
use opus_pure::OpusDecoder;

use super::Viewer;

/// One decoder, as a viewer has for its session.
pub struct Listener(OpusDecoder);

impl Listener {
    pub fn new() -> Self {
        Self(OpusDecoder::new(48_000, 2).unwrap())
    }

    /// Decodes the next packet: its timestamp and 20 ms of interleaved stereo.
    pub fn next(&mut self, viewer: &Viewer) -> (u32, [f32; FRAME_SAMPLES]) {
        let (opus, timestamp) = viewer.audio();
        let mut pcm = [0.0; FRAME_SAMPLES];
        let samples = self.0.decode(&opus, FRAME_SIZE, &mut pcm).unwrap();
        assert_eq!(samples, FRAME_SIZE);
        (timestamp, pcm)
    }
}

/// The share of one channel's energy that is at `hz`: 1 for that tone alone.
fn share(samples: &[f32], channel: usize, hz: f64) -> f64 {
    let coefficient = 2.0 * (TAU * hz / 48_000.0).cos();
    let (mut previous, mut before, mut energy, mut count) = (0.0, 0.0, 0.0, 0.0);
    for pair in samples.as_chunks::<2>().0 {
        let x = f64::from(pair[channel]);
        (previous, before) = (x + coefficient * previous - before, previous);
        energy += x * x;
        count += 1.0;
    }
    let power = previous * previous + before * before - coefficient * previous * before;
    2.0 * power / (count * energy)
}

fn loud(pcm: &[f32]) -> bool {
    pcm.iter().any(|s| s.abs() > 0.1)
}

/// Hears half a second of sound and requires 440 Hz on the left, 880 Hz on the
/// right, and timestamps a frame apart. Silence before the tone is skipped.
pub fn assert_tones(listener: &mut Listener, viewer: &Viewer) {
    let mut skipped = 0;
    while !loud(&listener.next(viewer).1) {
        skipped += 1;
        assert!(skipped < 250, "nothing but silence");
    }
    // Let the codec settle.
    for _ in 0..5 {
        listener.next(viewer);
    }
    let (timestamps, frames): (Vec<_>, Vec<_>) = (0..25).map(|_| listener.next(viewer)).unzip();
    // A frame each, except where a busy machine made capture skip.
    let steps: Vec<_> = timestamps
        .windows(2)
        .map(|w| w[1].wrapping_sub(w[0]))
        .collect();
    assert!(steps.iter().all(|&s| s >= 960), "{steps:?}");
    let regular = steps.iter().filter(|&&s| s == 960).count();
    assert!(regular >= steps.len() - 2, "{steps:?}");
    // Most frames, not all: a player that underruns leaves a moment of silence.
    for (channel, hz) in [(0, 440.0), (1, 880.0)] {
        let shares: Vec<f64> = frames.iter().map(|pcm| share(pcm, channel, hz)).collect();
        let pure = shares.iter().filter(|&&share| share > 0.95).count();
        assert!(pure >= 22, "channel {channel} at {hz} Hz: {shares:.3?}");
    }
}
