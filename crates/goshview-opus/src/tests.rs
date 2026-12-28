//! Checks that need the encoder's internals.

use crate::{Encoder, FRAME_SAMPLES, MAX_PACKET_LEN};

/// A decoder that read every symbol as the encoder wrote it ends with the same
/// range register. This is the conformance check libopus itself uses.
#[test]
fn decoder_range_state_matches_after_every_packet() {
    let mut seed = 0x2545_f491_u32;
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed >> 16) as i16
    };

    for bitrate in [16_000, 24_000, 48_000, 64_000, 128_000, 192_000] {
        let mut encoder = Encoder::new(bitrate);
        let mut decoder = opus_pure::OpusDecoder::new(48_000, 2).unwrap();
        let mut pcm = [0i16; FRAME_SAMPLES];
        let mut packet = [0u8; MAX_PACKET_LEN];
        let mut decoded = [0.0f32; FRAME_SAMPLES];

        for frame in 0..400 {
            let kind = (frame / 7) % 6;
            let shift = frame % 11;
            for (i, sample) in pcm.iter_mut().enumerate() {
                let (n, channel) = (i / 2, i % 2);
                *sample = match kind {
                    // Noise from full scale down to a few LSB.
                    0 => noise() >> shift,
                    // Attack halfway through the frame.
                    1 if n >= 480 => noise(),
                    1 => noise() >> 12,
                    // Periodic, one channel silent.
                    2 if channel == 1 => 0,
                    2 => ((n % 109) as i16 - 54) * 300,
                    // Identical and opposite channels.
                    3 => ((n % 61) as i16 - 30) * (900 - 1800 * channel as i16),
                    4 => 0,
                    _ => {
                        if (n + frame).is_multiple_of(2) {
                            i16::MAX
                        } else {
                            i16::MIN
                        }
                    }
                };
            }
            // Cut the output buffer short now and then.
            let max = if frame % 13 == 0 {
                4 + frame % 60
            } else {
                MAX_PACKET_LEN
            };
            let len = encoder.encode_i16(&pcm, &mut packet[..max]).unwrap();
            let samples = decoder.decode(&packet[..len], 960, &mut decoded).unwrap();
            assert_eq!(samples, 960);
            assert_eq!(
                decoder.final_range(),
                encoder.final_range,
                "bitrate {bitrate}, frame {frame}, {len} bytes"
            );
        }
    }
}
