//! `opus-pure`, the decoder chosen for the viewer, recovers the input signal
//! from this encoder's packets.

mod support;

use std::f64::consts::PI;

use goshview_opus::{CHANNELS, Encoder, FRAME_SAMPLES, FRAME_SIZE, MAX_PACKET_LEN, SAMPLE_RATE};
use support::{Oracle, snr_db};

const FRAMES: usize = 50;

/// Encodes and decodes an interleaved signal, returning the decoded samples.
fn round_trip(bitrate: u32, input: &[f32]) -> Vec<f32> {
    let mut encoder = Encoder::new(bitrate);
    let mut oracle = Oracle::new();
    let mut packet = [0u8; MAX_PACKET_LEN];
    let mut decoded = Vec::with_capacity(input.len());
    for frame in input.as_chunks::<FRAME_SAMPLES>().0 {
        let len = encoder.encode_f32(frame, &mut packet).unwrap();
        decoded.extend(oracle.decode(&packet[..len]));
    }
    decoded
}

fn signal(f: impl Fn(f64) -> (f64, f64)) -> Vec<f32> {
    (0..FRAMES * FRAME_SIZE)
        .flat_map(|n| {
            let (l, r) = f(n as f64 / f64::from(SAMPLE_RATE));
            [l as f32, r as f32]
        })
        .collect()
}

fn sin(hz: f64, t: f64) -> f64 {
    (2.0 * PI * hz * t).sin()
}

/// Several partials, different in each channel.
fn music() -> Vec<f32> {
    signal(|t| {
        (
            0.3 * sin(220.0, t) + 0.2 * sin(1245.0, t) + 0.1 * sin(5300.0, t),
            0.3 * sin(330.0, t) + 0.2 * sin(2093.0, t) + 0.1 * sin(7902.0, t),
        )
    })
}

/// Level of one channel after the codec has settled.
fn rms_db(samples: &[f32], channel: usize) -> f64 {
    let tail = &samples[3 * FRAME_SAMPLES..];
    let power: f64 = tail
        .iter()
        .skip(channel)
        .step_by(CHANNELS)
        .map(|&v| f64::from(v) * f64::from(v))
        .sum();
    10.0 * (power / (tail.len() / CHANNELS) as f64 + 1e-20).log10()
}

#[test]
fn music_is_recovered_at_every_bitrate() {
    let input = music();
    // (bitrate, least acceptable SNR in dB), a few dB under what it achieves.
    for (bitrate, floor) in [
        (16_000, 0.0),
        (32_000, 9.0),
        (64_000, 16.0),
        (128_000, 23.0),
        (192_000, 27.0),
    ] {
        let decoded = round_trip(bitrate, &input);
        for channel in 0..CHANNELS {
            let snr = snr_db(&input, &decoded, channel, 3);
            assert!(snr >= floor, "{bitrate} b/s channel {channel}: {snr:.1} dB");
        }
    }
}

#[test]
fn noise_keeps_its_level() {
    let mut seed = 0x1234_5678u32;
    let input: Vec<f32> = (0..FRAMES * FRAME_SAMPLES)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            f32::from((seed >> 16) as i16) / 65536.0
        })
        .collect();
    // White noise is the worst case for waveform accuracy, so judge the level
    // and only loosely the waveform.
    for (bitrate, floor) in [(64_000, 0.0), (128_000, 2.0), (192_000, 4.0)] {
        let decoded = round_trip(bitrate, &input);
        for channel in 0..CHANNELS {
            let change = rms_db(&decoded, channel) - rms_db(&input, channel);
            assert!(change.abs() < 1.5, "{bitrate} b/s: level {change:.1} dB");
            let snr = snr_db(&input, &decoded, channel, 3);
            assert!(snr >= floor, "{bitrate} b/s channel {channel}: {snr:.1} dB");
        }
    }
}

#[test]
fn silence_decodes_to_silence_and_signal_resumes() {
    // 20 frames of music, 20 of silence, 10 of music.
    let mut input = music();
    input[20 * FRAME_SAMPLES..40 * FRAME_SAMPLES].fill(0.0);
    let decoded = round_trip(128_000, &input);

    let quiet = &decoded[23 * FRAME_SAMPLES..40 * FRAME_SAMPLES];
    let peak = quiet.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    assert!(peak < 1e-4, "peak {peak}");

    let after = 43 * FRAME_SAMPLES;
    for channel in 0..CHANNELS {
        let snr = snr_db(&input[after..], &decoded[after..], channel, 0);
        assert!(snr >= 20.0, "channel {channel}: {snr:.1} dB");
    }
}
