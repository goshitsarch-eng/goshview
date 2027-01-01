//! The GPU must give the very pictures OpenH264 gives: H.264 leaves a decoder
//! no freedom. Skipped where VA-API cannot decode.

mod support;

use std::time::Instant;

use goshview_codec::decode::{Decoder, Picture};
use goshview_codec::{Backend, Encoder};
use goshview_media::{Codec, Frame, PixelFormat, Pixels, VideoEncoder};

/// The GPU decoder, or `None` after saying why. `GOSHVIEW_REQUIRE_VAAPI` turns
/// its absence into a failure.
fn hardware() -> Option<Decoder> {
    let decoder = Decoder::new().expect("libopenh264 is needed");
    if decoder.is_hardware() {
        return Some(decoder);
    }
    assert!(
        std::env::var_os("GOSHVIEW_REQUIRE_VAAPI").is_none(),
        "GOSHVIEW_REQUIRE_VAAPI is set but VA-API cannot decode H.264"
    );
    eprintln!("skipping: VA-API cannot decode H.264 here");
    None
}

/// A desktop of sorts: flat areas, hard edges, noise and a moving block.
fn draw(pixels: &mut [u8], width: u32, height: u32, n: u32) {
    for (i, pixel) in pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i as u32 % width, i as u32 / width);
        let mut value = [(x / 64 * 40) as u8, (y / 48 * 30) as u8, 200, 0];
        if y > height / 2 && x < width / 2 {
            let noise = (x.wrapping_mul(7919) ^ (y + n / 4).wrapping_mul(104_729)) as u8;
            value = [noise, noise.wrapping_add(x as u8), noise ^ 0x5a, 0];
        }
        let (left, top) = ((n * 7) % width, (n * 3) % height);
        if x.wrapping_sub(left) < width / 6 && y.wrapping_sub(top) < height / 6 {
            value = [255, (x ^ y) as u8, 0, 0];
        }
        *pixel = value;
    }
}

/// `count` access units as a host would send them, with a keyframe forced at
/// every `keyframe_every`th.
fn encode(width: u32, height: u32, profile: u8, count: u32, keyframe_every: u32) -> Vec<Vec<u8>> {
    let mut config = support::config(width, height, 6_000_000);
    config.h264_profile_idc = profile;
    config.h264_profile_iop = if profile == 66 { 0xe0 } else { 0 };
    let mut encoder = Encoder::with_backends(config, &[Backend::OpenH264])
        .or_else(|_| Encoder::new(config))
        .unwrap();
    let mut pixels = vec![0; (width * height * 4) as usize];
    (0..count)
        .filter_map(|n| {
            draw(&mut pixels, width, height, n);
            let frame = Frame {
                width,
                height,
                pixels: Pixels::Memory {
                    data: &pixels,
                    stride: width * 4,
                    format: PixelFormat::Xrgb8888,
                },
                captured: Instant::now(),
                y_invert: false,
                settle: false,
                cursor_shape: None,
            };
            encoder
                .encode(&frame, n % keyframe_every == 0)
                .unwrap()
                .map(|encoded| encoded.data.to_vec())
        })
        .collect()
}

fn planes(picture: Picture<'_>) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let y = picture.y_rows().flatten().copied().collect();
    let (mut u, mut v) = (Vec::new(), Vec::new());
    picture.chroma(&mut u, &mut v);
    (y, u, v)
}

/// Decodes `units` both ways and returns how many pictures matched.
fn compare(gpu: &mut Decoder, units: &[Vec<u8>], name: &str) -> usize {
    let mut software = Decoder::software_for(Codec::H264).unwrap();
    let mut matched = 0;
    for (n, unit) in units.iter().enumerate() {
        let expected = software.decode(unit).unwrap().map(planes);
        let got = gpu.decode(unit).unwrap().map(planes);
        assert!(gpu.is_hardware(), "{name}: the GPU gave up at unit {n}");
        // Main and High come out of OpenH264 one behind.
        let Some(expected) = expected else {
            continue;
        };
        let got = got.expect("a picture from the GPU");
        assert_eq!(got.0.len(), expected.0.len(), "{name}: size at {n}");
        for (plane, (got, expected)) in [
            (got.0, expected.0),
            (got.1, expected.1),
            (got.2, expected.2),
        ]
        .into_iter()
        .enumerate()
        {
            let wrong = got.iter().zip(&expected).filter(|(a, b)| a != b).count();
            assert_eq!(wrong, 0, "{name}: plane {plane} of picture {n}");
        }
        matched += 1;
    }
    matched
}

#[test]
fn baseline_pictures_are_identical() {
    let Some(mut gpu) = hardware() else { return };
    // Sizes that need cropping, and a change of size part way.
    for (width, height) in [(320, 180), (1280, 720), (1920, 1080), (642, 362)] {
        let units = encode(width, height, 66, 90, 40);
        let name = format!("{width}x{height}");
        assert_eq!(compare(&mut gpu, &units, &name), units.len(), "{name}");
    }
}

#[test]
fn a_missing_picture_is_reported_and_a_keyframe_recovers() {
    let Some(mut gpu) = hardware() else { return };
    let units = encode(320, 180, 66, 12, 6);
    assert!(gpu.decode(&units[1]).is_err(), "no keyframe yet");
    gpu.decode(&units[0]).unwrap();
    assert!(gpu.decode(&units[2]).is_err(), "unit 1 never arrived");
    gpu.reset().unwrap();
    assert!(gpu.decode(&units[3]).is_err(), "still no keyframe");
    for unit in &units[6..] {
        assert!(gpu.decode(unit).unwrap().is_some());
    }
    assert!(gpu.is_hardware());
}

#[test]
fn noise_and_truncation_do_no_harm() {
    let Some(mut gpu) = hardware() else { return };
    let units = encode(320, 180, 66, 3, 3);
    let mut seed = 1u32;
    for length in (0..2000).step_by(3) {
        let noise: Vec<u8> = (0..length)
            .map(|_| {
                seed = seed.wrapping_mul(48271) % 0x7fff_ffff;
                (seed >> 8) as u8
            })
            .collect();
        // Framed as each kind of unit the decoder reads.
        for kind in [0x67, 0x68, 0x65, 0x41] {
            let mut framed = vec![0, 0, 0, 1, kind];
            framed.extend(&noise);
            let _ = gpu.decode(&framed);
        }
    }
    for unit in &units {
        for cut in (0..unit.len()).step_by(11) {
            let _ = gpu.decode(&unit[..cut]);
        }
    }
    // Whatever that left behind, a keyframe on a fresh start decodes.
    let mut gpu = hardware().unwrap();
    assert!(gpu.decode(&units[0]).unwrap().is_some());
}
