//! Port of `windows/tests/test_tailopus.cpp`.
//!
//! The C tests for null pointers and for unsupported sample rates and channel
//! counts have no counterpart: the types rule them out.

mod support;

use std::f64::consts::PI;

use goshview_opus::{
    CHANNELS, EncodeError, Encoder, FRAME_SAMPLES, FRAME_SIZE, MAX_PACKET_LEN, MIN_BITRATE,
    SAMPLE_RATE,
};
use support::{Oracle, TOC, snr_db};

type Frame = [i16; FRAME_SAMPLES];

/// Builds a frame from left and right as a function of the sample index.
fn frame(f: impl Fn(usize) -> (i16, i16)) -> Frame {
    let mut pcm = [0; FRAME_SAMPLES];
    for (i, pair) in pcm.as_chunks_mut::<CHANNELS>().0.iter_mut().enumerate() {
        (pair[0], pair[1]) = f(i);
    }
    pcm
}

fn sine(amplitude: f64, hz: f64, n: usize) -> i16 {
    (amplitude * (2.0 * PI * hz * n as f64 / f64::from(SAMPLE_RATE)).sin()) as i16
}

/// The frame starting at `number * FRAME_SIZE` of a stereo pair of tones.
fn tones(number: usize, amplitude: f64, left_hz: f64, right_hz: f64) -> Frame {
    frame(|i| {
        let n = number * FRAME_SIZE + i;
        (sine(amplitude, left_hz, n), sine(amplitude, right_hz, n))
    })
}

fn to_float(pcm: &[i16]) -> impl Iterator<Item = f32> {
    pcm.iter().map(|&s| f32::from(s) / 32768.0)
}

#[test]
fn bitrate_is_clamped() {
    for (requested, expected) in [
        (0, MIN_BITRATE),
        (8_000, 16_000),
        (16_000, 16_000),
        (64_000, 64_000),
        (128_000, 128_000),
        (192_000, 192_000),
        (512_000, 192_000),
        (u32::MAX, 192_000),
    ] {
        assert_eq!(Encoder::new(requested).bitrate_bps(), expected);
    }
}

#[test]
fn invalid_frame_lengths_and_small_buffers_are_rejected() {
    let mut encoder = Encoder::new(64_000);
    let pcm_i16 = [0i16; FRAME_SAMPLES * 2];
    let pcm_f32 = [0.0f32; FRAME_SAMPLES * 2];
    let mut out = [0u8; MAX_PACKET_LEN];

    for samples in [0, 1, 2, 480, 960, 1918, 1919, 1921, 1922, 3840] {
        let error = Err(EncodeError::FrameSize { samples });
        assert_eq!(encoder.encode_i16(&pcm_i16[..samples], &mut out), error);
        assert_eq!(encoder.encode_f32(&pcm_f32[..samples], &mut out), error);
    }
    for len in 0..4 {
        let error = Err(EncodeError::BufferTooSmall { len });
        let pcm = &pcm_i16[..FRAME_SAMPLES];
        assert_eq!(encoder.encode_i16(pcm, &mut out[..len]), error);
        let pcm = &pcm_f32[..FRAME_SAMPLES];
        assert_eq!(encoder.encode_f32(pcm, &mut out[..len]), error);
    }
}

#[test]
fn rejected_calls_leave_the_stream_unchanged() {
    let mut disturbed = Encoder::new(64_000);
    let mut clean = Encoder::new(64_000);
    let mut a = [0u8; MAX_PACKET_LEN];
    let mut b = [0u8; MAX_PACKET_LEN];
    for number in 0..10 {
        let pcm = tones(number, 20000.0, 440.0, 660.0);
        let loud = frame(|_| (i16::MAX, i16::MIN));
        assert!(disturbed.encode_i16(&loud[1..], &mut a).is_err());
        assert!(disturbed.encode_i16(&loud, &mut a[..3]).is_err());
        let n = disturbed.encode_i16(&pcm, &mut a).unwrap();
        let m = clean.encode_i16(&pcm, &mut b).unwrap();
        assert_eq!(a[..n], b[..m]);
    }
}

#[test]
fn four_byte_buffer_is_enough_and_not_overrun() {
    let mut encoder = Encoder::new(64_000);

    let mut buffer = [0xA5u8; 8];
    let silent = frame(|_| (0, 0));
    assert_eq!(encoder.encode_i16(&silent, &mut buffer[..4]), Ok(3));
    assert_eq!(buffer[0], TOC);
    assert_eq!(buffer[4..], [0xA5; 4]);

    let mut buffer = [0x5Au8; 8];
    let tone = frame(|i| (sine(16000.0, 440.0, i), sine(16000.0, 440.0, i)));
    assert_eq!(encoder.encode_i16(&tone, &mut buffer[..4]), Ok(4));
    assert_eq!(buffer[0], TOC);
    assert_eq!(buffer[4..], [0x5A; 4]);
}

#[test]
fn silence_uses_the_short_packet() {
    let mut encoder = Encoder::new(64_000);
    let silent = frame(|_| (0, 0));
    let tone = frame(|i| (sine(12000.0, 440.0, i), sine(12000.0, 440.0, i)));
    let mut out = [0u8; MAX_PACKET_LEN];

    for _ in 0..5 {
        assert_eq!(encoder.encode_i16(&silent, &mut out), Ok(3));
        assert_eq!(out[0], TOC);
    }
    assert_eq!(encoder.encode_i16(&tone, &mut out), Ok(161));
    assert_eq!(out[0], TOC);
    // The first silent frame still carries the tail of the tone.
    let mut last = 0;
    for _ in 0..5 {
        last = encoder.encode_i16(&silent, &mut out).unwrap();
        assert_eq!(out[0], TOC);
    }
    assert_eq!(last, 3);
}

#[test]
fn extreme_and_non_finite_input() {
    let mut encoder = Encoder::new(64_000);
    let mut out = [0u8; MAX_PACKET_LEN];

    let rails = [
        frame(|_| (i16::MIN, i16::MIN)),
        frame(|_| (i16::MAX, i16::MAX)),
        frame(|i| {
            if i % 2 == 1 {
                (i16::MAX, i16::MIN)
            } else {
                (i16::MIN, i16::MAX)
            }
        }),
        frame(|_| (i16::MIN, i16::MAX)),
    ];
    for pcm in &rails {
        assert_eq!(encoder.encode_i16(pcm, &mut out), Ok(161));
        assert_eq!(out[0], TOC);
    }
    assert!(encoder.encode_i16(&frame(|_| (0, 0)), &mut out).is_ok());

    let mut bad = [0.0f32; FRAME_SAMPLES];
    bad[..5].copy_from_slice(&[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 1e6, -1e6]);
    let n = encoder.encode_f32(&bad, &mut out).unwrap();
    assert!((3..=161).contains(&n));
    assert_eq!(out[0], TOC);

    for value in [
        f32::NAN,
        f32::INFINITY,
        f32::MAX,
        f32::MIN,
        f32::MIN_POSITIVE,
    ] {
        let n = encoder
            .encode_f32(&[value; FRAME_SAMPLES], &mut out)
            .unwrap();
        assert!((3..=161).contains(&n));
    }
}

#[test]
fn float_and_i16_input_give_the_same_packets() {
    let mut from_i16 = Encoder::new(64_000);
    let mut from_f32 = Encoder::new(64_000);
    let mut a = [0u8; MAX_PACKET_LEN];
    let mut b = [0u8; MAX_PACKET_LEN];

    for number in 0..25 {
        let pcm = tones(number, 20000.0, 440.0, 660.0);
        let float: Vec<f32> = to_float(&pcm).collect();
        assert_eq!(from_i16.encode_i16(&pcm, &mut a), Ok(161));
        assert_eq!(from_f32.encode_f32(&float, &mut b), Ok(161));
        assert_eq!(a[0], TOC);
        assert_eq!(a[..161], b[..161]);
    }
}

#[test]
fn sharp_transients() {
    let mut encoder = Encoder::new(64_000);
    let mut out = [0u8; MAX_PACKET_LEN];
    assert_eq!(encoder.encode_i16(&frame(|_| (0, 0)), &mut out), Ok(3));

    // Consecutive attacks, to reach the consecutive-transient state.
    for number in 0..4 {
        let attack = 400 + number * 40;
        let pcm = frame(|i| {
            if !(attack..attack + 32).contains(&i) {
                return (0, 0);
            }
            let envelope = (-0.15 * (i - attack) as f64).exp();
            let sign = if i % 2 == 1 { 1.0 } else { -1.0 };
            let v = (30000.0 * envelope * sign) as i16;
            (v, v / 2)
        });
        assert_eq!(encoder.encode_i16(&pcm, &mut out), Ok(161));
        assert_eq!(out[0], TOC);
    }
}

#[test]
fn packet_length_follows_the_bitrate() {
    let pcm = frame(|i| {
        let t = i as f64 / f64::from(SAMPLE_RATE);
        (
            (18000.0 * (2.0 * PI * 440.0 * t).sin()) as i16,
            (18000.0 * (2.0 * PI * 880.0 * t).cos()) as i16,
        )
    });
    let mut out = [0u8; MAX_PACKET_LEN];
    for bitrate in [16_000, 32_000, 64_000, 96_000, 128_000, 192_000] {
        let n = Encoder::new(bitrate).encode_i16(&pcm, &mut out).unwrap();
        assert_eq!(n, bitrate as usize / 400 + 1);
        assert_eq!(out[0], TOC);
    }
}

#[test]
fn full_scale_nyquist_square_wave() {
    let mut encoder = Encoder::new(64_000);
    let mut oracle = Oracle::new();
    let pcm = frame(|i| {
        let v = if i % 2 == 1 { i16::MIN } else { i16::MAX };
        (v, v)
    });
    let mut out = [0u8; MAX_PACKET_LEN];
    for _ in 0..50 {
        assert_eq!(encoder.encode_i16(&pcm, &mut out), Ok(161));
        oracle.decode(&out[..161]);
    }
}

#[test]
fn alternating_tone_and_transient() {
    let mut encoder = Encoder::new(64_000);
    let mut oracle = Oracle::new();
    let quiet = frame(|i| (sine(2000.0, 440.0, i), sine(2000.0, 440.0, i)));
    let transient = frame(|i| {
        if !(480..512).contains(&i) {
            return (0, 0);
        }
        let envelope = (-0.2 * (i - 480) as f64).exp();
        let sign = if i % 2 == 1 { 1.0 } else { -1.0 };
        let v = (31000.0 * envelope * sign) as i16;
        (v, -v)
    });
    let mut out = [0u8; MAX_PACKET_LEN];
    for number in 0..500 {
        let pcm = if number % 2 == 1 { &transient } else { &quiet };
        assert_eq!(encoder.encode_i16(pcm, &mut out), Ok(161));
        assert_eq!(out[0], TOC);
        oracle.decode(&out[..161]);
    }
}

#[test]
fn ten_minute_stream() {
    let mut encoder = Encoder::new(64_000);
    let mut oracle = Oracle::new();
    let tone = tones(0, 18000.0, 440.0, 880.0);
    let chord = frame(|i| {
        let t = i as f64 / f64::from(SAMPLE_RATE);
        let pair = |a: f64, b: f64| {
            (10000.0 * ((2.0 * PI * a * t).sin() + (2.0 * PI * b * t).sin())) as i16
        };
        (pair(261.63, 329.63), pair(392.0, 523.25))
    });
    let transient = frame(|i| {
        if !(300..332).contains(&i) {
            return (0, 0);
        }
        let sign = if i % 2 == 1 { 1.0 } else { -1.0 };
        let v = (30000.0 * (-0.18 * (i - 300) as f64).exp() * sign) as i16;
        (v, v)
    });
    let silent = frame(|_| (0, 0));

    let mut out = [0u8; MAX_PACKET_LEN];
    let mut silences = 0;
    // 30,000 frames of 20 ms.
    for number in 0..30_000 {
        let pcm = match (number / 25) % 4 {
            0 => &tone,
            1 => &chord,
            2 if number % 5 == 0 => &transient,
            2 => &tone,
            _ => &silent,
        };
        let n = encoder.encode_i16(pcm, &mut out).unwrap();
        assert!((3..=161).contains(&n));
        assert_eq!(out[0], TOC);
        silences += usize::from(n == 3);
        oracle.decode(&out[..n]);
    }
    assert!(silences > 5000, "{silences} silent packets");
    assert_eq!(encoder.encode_i16(&tone, &mut out), Ok(161));
    oracle.decode(&out[..161]);
}

#[test]
fn tight_bit_budgets() {
    // Broadband content with a transient, to stress the range coder.
    let pcm = frame(|i| {
        let t = i as f64 / f64::from(SAMPLE_RATE);
        let mut s = 0.5 * (2.0 * PI * 440.0 * t).sin()
            + 0.3 * (2.0 * PI * 2700.0 * t).sin()
            + 0.2 * (2.0 * PI * 9100.0 * t).sin();
        if (400..424).contains(&i) {
            s = if i % 2 == 1 { 0.95 } else { -0.95 };
        }
        ((s * 30000.0) as i16, (-s * 28000.0) as i16)
    });

    for bitrate in (24_000..=32_000).step_by(2000) {
        let mut encoder = Encoder::new(bitrate);
        let mut oracle = Oracle::new();
        let mut out = [0u8; MAX_PACKET_LEN];
        for _ in 0..20 {
            let n = encoder.encode_i16(&pcm, &mut out).unwrap();
            assert_eq!(n, bitrate as usize / 400 + 1);
            assert_eq!(out[0], TOC);
            oracle.decode(&out[..n]);
        }
    }

    let mut encoder = Encoder::new(64_000);
    let mut oracle = Oracle::new();
    for max in 4..=64 {
        let mut out = [0xCCu8; 80];
        assert_eq!(encoder.encode_i16(&pcm, &mut out[..max]), Ok(max));
        assert_eq!(out[0], TOC);
        assert!(out[max..].iter().all(|&b| b == 0xCC));
        oracle.decode(&out[..max]);
    }
}

/// Encodes `frames` frames and returns the interleaved input and output.
fn round_trip(
    bitrate: u32,
    frames: usize,
    signal: impl Fn(usize) -> Frame,
) -> (Vec<f32>, Vec<f32>) {
    let mut encoder = Encoder::new(bitrate);
    let mut oracle = Oracle::new();
    let mut out = [0u8; MAX_PACKET_LEN];
    let mut input = Vec::new();
    let mut decoded = Vec::new();
    for number in 0..frames {
        let pcm = signal(number);
        let n = encoder.encode_i16(&pcm, &mut out).unwrap();
        assert_eq!(out[0], TOC);
        input.extend(to_float(&pcm));
        decoded.extend(oracle.decode(&out[..n]));
    }
    (input, decoded)
}

#[test]
fn decoded_tones_match_the_input() {
    let (input, decoded) = round_trip(64_000, 30, |k| tones(k, 20000.0, 440.0, 660.0));
    for channel in 0..CHANNELS {
        let snr = snr_db(&input, &decoded, channel, 3);
        assert!(snr >= 12.0, "channel {channel}: {snr:.1} dB");
    }
}

#[test]
fn decoded_clicks_match_the_input() {
    let (input, decoded) = round_trip(128_000, 30, |k| {
        frame(|i| {
            if k < 3 || k % 4 != 0 || !(400..464).contains(&i) {
                return (0, 0);
            }
            let envelope = (-0.08 * (i - 400) as f64).exp();
            let v = (envelope * f64::from(sine(0.8 * 32767.0, 1500.0, i - 400))) as i16;
            (v, v)
        })
    });
    for channel in 0..CHANNELS {
        let snr = snr_db(&input, &decoded, channel, 3);
        assert!(snr >= 18.0, "channel {channel}: {snr:.1} dB");
    }
}

#[test]
fn decoded_stereo_stays_separated() {
    let (_, decoded) = round_trip(64_000, 25, |k| {
        frame(|i| (sine(20000.0, 440.0, k * FRAME_SIZE + i), 0))
    });
    let power = |channel: usize| {
        decoded[5 * FRAME_SAMPLES..]
            .iter()
            .skip(channel)
            .step_by(CHANNELS)
            .map(|&v| f64::from(v) * f64::from(v))
            .sum::<f64>()
    };
    let separation = 10.0 * ((power(0) + 1e-12) / (power(1) + 1e-12)).log10();
    assert!(separation >= 30.0, "{separation:.1} dB");
}
