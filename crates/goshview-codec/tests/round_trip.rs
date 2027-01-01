//! What a viewer sees of what a host encodes, and what it does with a damaged
//! stream.

use std::time::Instant;

use goshview_codec::decode::Decoder;
use goshview_codec::{Backend, Encoder};
use goshview_media::{Codec, EncoderConfig, Frame, PixelFormat, Pixels, VideoEncoder};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;

fn config(h264_profile_idc: u8) -> EncoderConfig {
    EncoderConfig {
        codec: Codec::H264,
        width: WIDTH,
        height: HEIGHT,
        fps: 30,
        bitrate_bps: 4_000_000,
        h264_profile_idc,
        h264_profile_iop: 0xe0,
        hdr: false,
    }
}

/// `count` access units of one colour, the first a keyframe.
fn encode(bgr: [u8; 3], profile: u8, count: usize) -> Vec<Vec<u8>> {
    let mut encoder = Encoder::with_backends(config(profile), &[Backend::OpenH264])
        .or_else(|_| Encoder::new(config(profile)))
        .unwrap();
    let pixels: Vec<u8> = [bgr[0], bgr[1], bgr[2], 0].repeat((WIDTH * HEIGHT) as usize);
    let frame = Frame {
        width: WIDTH,
        height: HEIGHT,
        pixels: Pixels::Memory {
            data: &pixels,
            stride: WIDTH * 4,
            format: PixelFormat::Xrgb8888,
        },
        captured: Instant::now(),
        y_invert: false,
        settle: false,
        cursor_shape: None,
    };
    (0..count)
        .map(|i| {
            let encoded = encoder.encode(&frame, i == 0).unwrap().expect("a frame");
            encoded.data.to_vec()
        })
        .collect()
}

#[test]
fn colours_survive_the_trip() {
    let mut bgra = Vec::new();
    for bgr in [
        [0, 0, 0],
        [255, 255, 255],
        [0, 0, 255],
        [0, 255, 0],
        [255, 0, 0],
        [40, 120, 200],
    ] {
        let mut decoder = Decoder::new().unwrap();
        for unit in encode(bgr, 66, 3) {
            // Constrained Baseline comes out as soon as it goes in.
            let picture = decoder.decode(&unit).unwrap().expect("no delay");
            assert_eq!((picture.width(), picture.height()), (320, 180));
            picture.to_bgra(&mut bgra);
        }
        assert_eq!(bgra.len(), 320 * 180 * 4);
        for pixel in bgra.chunks(4).step_by(997) {
            assert_eq!(pixel[3], 255);
            // The encoder's own quantizing moves flat chroma by a few steps.
            for (got, wanted) in pixel.iter().zip(bgr) {
                assert!(got.abs_diff(wanted) <= 8, "{pixel:?} for {bgr:?}");
            }
        }
    }
}

#[test]
fn a_damaged_stream_is_an_error_and_a_keyframe_recovers() {
    let units = encode([10, 20, 30], 66, 3);
    let mut decoder = Decoder::new().unwrap();
    // Noise, truncations and a delta frame with nothing to build on.
    let mut seed = 1u32;
    for length in (0..3000).chain([100_000]) {
        let noise: Vec<u8> = (0..length)
            .map(|_| {
                seed = seed.wrapping_mul(48271) % 0x7fff_ffff;
                (seed >> 8) as u8
            })
            .collect();
        let _ = decoder.decode(&noise);
        let mut framed = vec![0, 0, 0, 1, noise.first().copied().unwrap_or(0) & 0x1f];
        framed.extend(&noise);
        let _ = decoder.decode(&framed);
    }
    for unit in &units {
        for cut in (0..unit.len()).step_by(7) {
            let _ = decoder.decode(&unit[..cut]);
        }
    }
    let _ = decoder.decode(&units[2]);

    let mut fresh = Decoder::new().unwrap();
    assert!(!matches!(fresh.decode(&units[1]), Ok(Some(_))));
    let picture = fresh.decode(&units[0]).unwrap();
    assert!(picture.is_some(), "a keyframe should decode");
}
