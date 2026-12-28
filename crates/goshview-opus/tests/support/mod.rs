//! Helpers shared by the integration tests.

#![allow(dead_code)]

use goshview_opus::{CHANNELS, FRAME_SAMPLES, FRAME_SIZE};
use opus_pure::OpusDecoder;

pub const TOC: u8 = 0xFC;
/// Samples per channel by which the decoded signal trails the input.
pub const DELAY: usize = 120;

/// A decoder that checks every packet it is given.
pub struct Oracle(OpusDecoder);

impl Oracle {
    pub fn new() -> Self {
        Self(OpusDecoder::new(48_000, CHANNELS).unwrap())
    }

    /// Decodes one packet, asserting that it yields a sane 20 ms frame.
    pub fn decode(&mut self, packet: &[u8]) -> [f32; FRAME_SAMPLES] {
        let mut pcm = [0.0; FRAME_SAMPLES];
        let samples = self.0.decode(packet, FRAME_SIZE, &mut pcm).unwrap();
        assert_eq!(samples, FRAME_SIZE);
        for v in pcm {
            assert!(v.is_finite() && v.abs() < 16.0, "decoded sample {v}");
        }
        pcm
    }
}

/// Signal to noise ratio of one channel of `decoded` against `input`, both
/// interleaved, after allowing for the codec delay and skipping the first
/// `skip_frames` frames.
pub fn snr_db(input: &[f32], decoded: &[f32], channel: usize, skip_frames: usize) -> f64 {
    let mut signal = 1e-12;
    let mut error = 1e-12;
    for i in skip_frames * FRAME_SIZE..input.len() / CHANNELS - DELAY {
        let r = f64::from(input[i * CHANNELS + channel]);
        let d = f64::from(decoded[(i + DELAY) * CHANNELS + channel]);
        signal += r * r;
        error += (r - d) * (r - d);
    }
    10.0 * (signal / error).log10()
}
