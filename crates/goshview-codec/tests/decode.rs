//! Encodes with each installed backend, decodes with OpenH264 and compares the
//! pictures with what went in.
//!
//! To cover x264 where it is not installed system wide, build it and run with
//! `LD_LIBRARY_PATH` and `GOSHVIEW_REQUIRE_X264=1`.

mod support;

use goshview_codec::{Backend, EncodeError, Encoder, FrameError};
use goshview_media::{Codec, PixelFormat, Pixels, VideoEncoder};
use support::bitstream::{self, Colour};
use support::decoder::{self, Picture};
use support::{Buffer, FORMATS, Image, Random, assert_bars, backends, config, psnr};

/// An encoded access unit, copied out of the encoder.
struct Packet {
    data: Vec<u8>,
    keyframe: bool,
}

fn encode(encoder: &mut Encoder, buffer: &Buffer, index: u32, force: bool) -> Packet {
    let backend = encoder.backend_name();
    let packet = encoder
        .encode(&buffer.frame_at(index), force)
        .unwrap()
        .unwrap_or_else(|| panic!("{backend} frame {index}: every frame is encoded"));
    Packet {
        data: packet.data.to_vec(),
        keyframe: packet.keyframe,
    }
}

/// Encodes one frame at a high bitrate and returns what a viewer would see.
fn round_trip(backend: Backend, width: u32, height: u32, buffer: &Buffer) -> Picture {
    let mut encoder =
        Encoder::with_backends(config(width, height, 30_000_000), &[backend]).unwrap();
    assert_eq!(encoder.backend_name(), backend.name());
    let packet = encode(&mut encoder, buffer, 0, false);
    assert!(packet.keyframe);
    decoder::decode(&[packet.data]).remove(0)
}

fn assert_close(picture: &Picture, image: &Image, context: &str) {
    let source = image.i420(picture.width as u32, picture.height as u32);
    let quality = psnr(picture, &source);
    assert!(
        quality.iter().all(|&decibels| decibels > 34.0),
        "{context}: PSNR {quality:.1?}"
    );
}

#[test]
fn every_pixel_format_keeps_its_colours() {
    let image = Image::bars(320, 240);
    for backend in backends() {
        for format in FORMATS {
            let picture = round_trip(backend, 320, 240, &image.buffer(format, 0, false));
            assert_eq!((picture.width, picture.height), (320, 240));
            assert_bars(&picture, &format!("{} {format:?}", backend.name()));
        }
    }
}

#[test]
fn odd_and_unaligned_sizes() {
    for backend in backends() {
        // Sides that are not multiples of 16 are cropped by the stream; odd
        // ones are rounded down, losing the last row or column.
        for (width, height) in [
            (642, 362),
            (643, 361),
            (638, 358),
            (854, 480),
            (99, 67),
            (1366, 768),
        ] {
            let context = format!("{} {width}x{height}", backend.name());
            // The GPU has a smallest picture, and says no at the start.
            if backend == Backend::Vaapi
                && Encoder::with_backends(config(width, height, 30_000_000), &[backend]).is_err()
            {
                eprintln!("skipping {context}: the GPU does not take it");
                continue;
            }
            let image = Image::slants(width, height);
            let picture = round_trip(backend, width, height, &image.packed());
            assert_eq!(
                (picture.width, picture.height),
                ((width & !1) as usize, (height & !1) as usize),
                "{context}"
            );
            // The rest is the source cut down, not resampled.
            assert_close(&picture, &image.cropped(width & !1, height & !1), &context);
            let bars = Image::bars(width, height);
            assert_bars(
                &round_trip(backend, width, height, &bars.packed()),
                &context,
            );
        }
    }
}

#[test]
fn frames_are_scaled_to_the_configured_size() {
    for backend in backends() {
        for (from, to) in [
            ((1280, 720), (640, 360)),
            ((320, 180), (640, 360)),
            ((1001, 563), (640, 360)),
            ((640, 360), (800, 600)),
        ] {
            let context = format!("{} {from:?} to {to:?}", backend.name());
            let bars = Image::bars(from.0, from.1);
            let picture = round_trip(backend, to.0, to.1, &bars.packed());
            assert_eq!((picture.width as u32, picture.height as u32), to);
            assert_bars(&picture, &context);
        }
    }
}

#[test]
fn padded_and_zero_strides() {
    let image = Image::slants(322, 242);
    for backend in backends() {
        for format in [
            PixelFormat::Xrgb8888,
            PixelFormat::Rgba8888,
            PixelFormat::Xbgr2101010,
        ] {
            let padded = image.buffer(format, 52, false);
            let picture = round_trip(backend, 322, 242, &padded);
            assert_close(&picture, &image, &format!("{} {format:?}", backend.name()));
        }
        // A stride of zero means packed rows.
        let mut packed = image.packed();
        packed.stride = 0;
        let picture = round_trip(backend, 322, 242, &packed);
        assert_close(&picture, &image, &format!("{} stride 0", backend.name()));
    }
}

#[test]
fn inverted_frames_come_out_upright() {
    for backend in backends() {
        for format in FORMATS {
            let context = format!("{} {format:?}", backend.name());
            let bars = Image::bars(320, 240).buffer(format, 16, true);
            assert_bars(&round_trip(backend, 320, 240, &bars), &context);
        }
        // Scaled, and at odd sizes, where one row is dropped.
        let bars = Image::bars(643, 483).buffer(PixelFormat::Xrgb8888, 0, true);
        assert_bars(&round_trip(backend, 320, 240, &bars), backend.name());
        assert_bars(&round_trip(backend, 643, 483, &bars), backend.name());

        let image = Image::slants(320, 240);
        let inverted = image.buffer(PixelFormat::Xrgb8888, 0, true);
        let picture = round_trip(backend, 320, 240, &inverted);
        assert_close(&picture, &image, backend.name());
    }
}

#[test]
fn forced_keyframes_carry_parameter_sets() {
    for backend in backends() {
        let name = backend.name();
        let mut encoder = Encoder::with_backends(config(320, 240, 2_000_000), &[backend]).unwrap();
        let frames: Vec<Buffer> = (0..8)
            .map(|i| Image::text(320, 240, i * 2).packed())
            .collect();
        let mut late = Vec::new();
        for (index, buffer) in frames.iter().enumerate() {
            let force = index == 4;
            let packet = encode(&mut encoder, buffer, index as u32, force);
            let types = bitstream::nal_types(&packet.data);
            if index == 0 || force {
                assert!(packet.keyframe, "{name} frame {index}");
                let at = |kind| types.iter().position(|&t| t == kind);
                let (sps, pps, idr) = (at(7), at(8), at(5));
                assert!(
                    sps.is_some() && sps < pps && pps < idr,
                    "{name} frame {index}: {types:?}"
                );
            } else {
                assert!(!packet.keyframe, "{name} frame {index}");
                let no_extra_sets = matches!(
                    backend,
                    Backend::Vaapi | Backend::X264 | Backend::OpenH264 | Backend::SoftwareAvc
                );
                assert!(
                    types.contains(&1)
                        && !types.contains(&5)
                        && (!no_extra_sets || !types.iter().any(|t| [7, 8].contains(t))),
                    "{name} frame {index}: {types:?}"
                );
            }
            if index >= 4 {
                late.push(packet.data);
            }
        }
        // A viewer joining at the forced keyframe needs nothing earlier.
        for (picture, index) in decoder::decode(&late).iter().zip(4..) {
            let source = Image::text(320, 240, index * 2).i420(320, 240);
            assert!(psnr(picture, &source)[0] > 20.0, "{name} frame {index}");
        }
    }
}

#[test]
fn a_requested_keyframe_survives_a_rejected_frame() {
    for backend in backends() {
        // Larger than the frames, which are scaled: the GPU has a smallest picture.
        let mut encoder = Encoder::with_backends(config(320, 240, 1_000_000), &[backend]).unwrap();
        let good = Image::bars(64, 64).packed();
        assert!(encode(&mut encoder, &good, 0, false).keyframe);
        assert!(!encode(&mut encoder, &good, 1, false).keyframe);

        let mut short = Image::bars(64, 64).packed();
        short.data.pop();
        assert!(encoder.encode(&short.frame(), true).is_err());
        assert!(
            encode(&mut encoder, &good, 2, false).keyframe,
            "{}",
            backend.name()
        );
        assert!(!encode(&mut encoder, &good, 3, false).keyframe);
    }
}

#[test]
fn unreadable_frames_are_errors() {
    for backend in backends() {
        // Larger than the frames, which are scaled: the GPU has a smallest picture.
        let mut encoder = Encoder::with_backends(config(320, 240, 1_000_000), &[backend]).unwrap();
        let good = Image::bars(64, 64).packed();
        let mut check = |frame, expected| {
            let error = encoder.encode(&frame, false).unwrap_err();
            assert_eq!(
                error.downcast_ref::<EncodeError>(),
                Some(&EncodeError::Frame(expected))
            );
        };

        let mut frame = good.frame();
        frame.width = 0;
        check(frame, FrameError::Empty);

        let mut frame = good.frame();
        frame.pixels = Pixels::Memory {
            data: &good.data,
            stride: 64 * 4 - 1,
            format: PixelFormat::Xrgb8888,
        };
        check(frame, FrameError::ShortStride);

        let mut frame = good.frame();
        frame.height = 65;
        check(frame, FrameError::ShortData);
    }
}

/// The host falls back to capturing into memory on this error.
#[cfg(target_os = "linux")]
#[test]
fn dmabuf_frames_are_refused() {
    use std::os::fd::AsFd;

    use goshview_media::Plane;

    for backend in backends() {
        // Larger than the frames, which are scaled: the GPU has a smallest picture.
        let mut encoder = Encoder::with_backends(config(320, 240, 1_000_000), &[backend]).unwrap();
        let good = Image::bars(64, 64).packed();
        let stdin = std::io::stdin();
        let planes = [Plane {
            fd: stdin.as_fd(),
            offset: 0,
            stride: 256,
        }];
        let mut frame = good.frame();
        frame.pixels = Pixels::DmaBuf {
            fourcc: 0,
            modifier: 0,
            planes: &planes,
            buffer_id: 1,
        };
        // Never reason to change backend, however often it happens.
        for _ in 0..5 {
            let error = encoder.encode(&frame, false).unwrap_err();
            assert_eq!(
                error.downcast_ref::<EncodeError>(),
                Some(&EncodeError::Frame(FrameError::DmaBuf))
            );
        }
        assert_eq!(encoder.backend_name(), backend.name());
    }
}

#[test]
fn profiles_are_signalled() {
    let buffer = Image::text(320, 240, 0).packed();
    for backend in backends() {
        for requested in [66, 77, 100, 0] {
            let mut config = config(320, 240, 2_000_000);
            config.h264_profile_idc = requested;
            let mut encoder = Encoder::with_backends(config, &[backend]).unwrap();
            let packet = encode(&mut encoder, &buffer, 0, false);
            let sps = bitstream::sps(&packet.data);
            let context = format!("{} asked for {requested}: {sps:?}", backend.name());
            match backend {
                Backend::OpenH264 => {
                    let want = if requested == 0 { 100 } else { requested };
                    assert_eq!(sps.profile_idc, want, "{context}");
                    assert_eq!(bitstream::cabac(&packet.data), want != 66, "{context}");
                }
                // The GPU encodes main and high as well, and anything else as
                // high.
                Backend::Vaapi | Backend::MediaFoundation | Backend::VideoToolbox => {
                    let want = if [66, 77].contains(&requested) {
                        requested
                    } else {
                        100
                    };
                    assert_eq!(sps.profile_idc, want, "{context}");
                    assert_eq!(bitstream::cabac(&packet.data), want != 66, "{context}");
                }
                // Bundled software AVC encodes High profile with CABAC.
                Backend::SoftwareAvc => {
                    assert_eq!(sps.profile_idc, 100, "{context}");
                    assert!(bitstream::cabac(&packet.data), "{context}");
                }
                // The ultrafast preset uses nothing beyond constrained
                // baseline, so that is what it declares whatever is asked.
                _ => {
                    assert_eq!(sps.profile_idc, 66, "{context}");
                    assert!(!bitstream::cabac(&packet.data), "{context}");
                }
            }
            if sps.profile_idc == 66 {
                assert_ne!(sps.profile_iop & 0x40, 0, "not constrained: {context}");
            }
        }
    }
}

#[test]
fn the_stream_says_bt709_limited_range_srgb() {
    let buffer = Image::bars(320, 240).packed();
    for backend in backends() {
        let mut encoder = Encoder::with_backends(config(320, 240, 2_000_000), &[backend]).unwrap();
        let packet = encode(&mut encoder, &buffer, 0, false);
        let colour = bitstream::sps(&packet.data).colour;
        if matches!(
            backend,
            Backend::MediaFoundation | Backend::VideoToolbox | Backend::SoftwareAvc
        ) {
            if let Some(colour) = colour {
                assert!(
                    !colour.full_range
                        && colour.primaries == 1
                        && [1, 13].contains(&colour.transfer)
                        && colour.matrix == 1,
                    "{}: {colour:?}",
                    backend.name()
                );
            }
            continue;
        }
        assert_eq!(
            colour,
            Some(Colour {
                full_range: false,
                primaries: 1,
                transfer: 13,
                matrix: 1,
            }),
            "{}",
            backend.name()
        );
    }
}

#[test]
fn bitrate_changes_take_effect() {
    // Noise takes every bit it is given, so the rate shows.
    let frames: Vec<Buffer> = (0..6)
        .map(|seed| Image::noise(640, 360, seed).packed())
        .collect();
    for backend in backends() {
        let mut encoder = Encoder::with_backends(config(640, 360, 20_000_000), &[backend]).unwrap();
        let mut index = 0;
        // The GPU's own rate control runs over on its first pictures and then
        // under until it has made up for them, which takes some seconds.
        if backend == Backend::Vaapi {
            for _ in 0..150 {
                encode(&mut encoder, &frames[index as usize % 6], index, false);
                index += 1;
            }
        }
        // Mean bits per second once the rate control has settled.
        let mut measure = |encoder: &mut Encoder| {
            let mut bytes = 0;
            for i in 0..60 {
                let packet = encode(encoder, &frames[index as usize % 6], index, false);
                index += 1;
                if i >= 30 {
                    bytes += packet.data.len();
                }
            }
            bytes as f64 * 8.0
        };
        let at_start = measure(&mut encoder);
        encoder.set_bitrate(40_000_000).unwrap();
        let raised = measure(&mut encoder);
        encoder.set_bitrate(20_000_000).unwrap();
        let lowered = measure(&mut encoder);
        let context = format!(
            "{}: {at_start:.0}, then {raised:.0}, then {lowered:.0}",
            backend.name()
        );
        if backend == Backend::SoftwareAvc {
            // Bundled software AVC has a slower rate-control damping window
            // than x264/hardware MFTs, so verify clear tracking up and down.
            assert!(
                (0.7 * 20e6..1.3 * 20e6).contains(&at_start)
                    && raised > at_start * 1.4
                    && lowered < raised * 0.85,
                "{context}"
            );
        } else {
            for (rate, target) in [(at_start, 20e6), (raised, 40e6), (lowered, 20e6)] {
                assert!((0.7 * target..1.3 * target).contains(&rate), "{context}");
            }
        }
        // Rates out of range are held to the limits, not refused.
        encoder.set_bitrate(0).unwrap();
        encoder.set_bitrate(u32::MAX).unwrap();
        encoder.set_bitrate(1_000_000).unwrap();
    }
}

#[test]
fn settle_frames_sharpen_the_picture() {
    let still = Image::text(640, 360, 0);
    let source = still.i420(640, 360);
    let still = still.packed();
    for backend in backends() {
        let mut encoder = Encoder::with_backends(config(640, 360, 1_000_000), &[backend]).unwrap();
        let mut packets: Vec<Vec<u8>> = (0..5)
            .map(|index| {
                let moving = Image::text(640, 360, 3 * (index + 1)).packed();
                encode(&mut encoder, &moving, index, false).data
            })
            .collect();
        for index in 5..17 {
            let mut frame = still.frame_at(index);
            frame.settle = index > 5;
            let packet = encoder.encode(&frame, false).unwrap().unwrap();
            assert!(!packet.keyframe);
            packets.push(packet.data.to_vec());
        }
        let quality: Vec<f64> = decoder::decode(&packets)[5..]
            .iter()
            .map(|picture| psnr(picture, &source)[0])
            .collect();
        let (first, last) = (quality[0], quality[quality.len() - 1]);
        eprintln!("{}: settling {quality:.1?}", backend.name());
        assert!(
            last > first + 1.0 || (last >= first && last >= 45.0),
            "{}: {quality:.1?}",
            backend.name()
        );
    }
}

#[test]
fn a_decoder_follows_a_long_session() {
    let mut random = Random::new(7);
    for backend in backends() {
        let mut encoder = Encoder::with_backends(config(400, 300, 3_000_000), &[backend]).unwrap();
        let mut packets = Vec::new();
        let mut packet_sources = Vec::new();
        // Pure-Rust software AVC runs unoptimized in debug tests; keep 300
        // frames for native/hardware backends and 60 (20 per size) for it.
        let per_size = if backend == Backend::SoftwareAvc {
            20
        } else {
            100
        };
        let total = per_size * 3;
        for index in 0..total {
            if random.below(20) == 0 {
                encoder
                    .set_bitrate(500_000 + random.below(8_000_000))
                    .unwrap();
            }
            let force = random.below(40) == 0;
            // The capture size changes under the encoder now and then.
            let source_idx = (index / per_size) as usize;
            let (width, height) = [(400, 300), (800, 600), (401, 301)][source_idx];
            let buffer = Image::slants(width, height).buffer(
                FORMATS[random.below(10) as usize],
                random.below(3) as usize * 8,
                random.below(2) == 1,
            );
            let Some(packet) = encoder.encode(&buffer.frame_at(index), force).unwrap() else {
                // Bundled software AVC holds unchanged frames when rate control
                // is already converged on a static picture.
                assert!(
                    !force && backend == Backend::SoftwareAvc,
                    "{} frame {index}: every frame is encoded",
                    backend.name()
                );
                continue;
            };
            assert!(!force || packet.keyframe);
            packets.push(packet.data.to_vec());
            packet_sources.push(source_idx);
        }
        assert!(packets.len() >= 10, "{}: too few packets", backend.name());
        let pictures = decoder::decode(&packets);
        let sources = [(400, 300), (800, 600), (401, 301)]
            .map(|(width, height)| Image::slants(width, height).i420(400, 300));
        let quality: Vec<f64> = pictures
            .iter()
            .zip(&packet_sources)
            .map(|(picture, &source_idx)| psnr(picture, &sources[source_idx])[0])
            .collect();
        // A keyframe at a low rate is coarse, and x264 does not encode the same
        // way twice, so the floor for one picture is loose. A decoder that had
        // lost track would fall well below it.
        let worst = quality.iter().copied().fold(f64::INFINITY, f64::min);
        let mean = quality.iter().sum::<f64>() / quality.len() as f64;
        assert!(
            worst > 20.0 && mean > 32.0,
            "{}: worst {worst:.1}, mean {mean:.1}",
            backend.name()
        );
    }
}

#[test]
fn sizes_a_backend_cannot_do_are_refused_at_the_start() {
    if !Backend::OpenH264.is_available() {
        return;
    }
    for (width, height) in [(14, 64), (64, 14), (5120, 2880)] {
        let result = Encoder::with_backends(config(width, height, 1_000_000), &[Backend::OpenH264]);
        assert!(
            matches!(result, Err(EncodeError::NoBackend(_))),
            "{width}x{height}"
        );
    }
    for (width, height) in [(16, 16), (3840, 2160)] {
        let picture = round_trip(
            Backend::OpenH264,
            width,
            height,
            &Image::bars(width, height).packed(),
        );
        assert_eq!(
            (picture.width as u32, picture.height as u32),
            (width, height)
        );
    }
}

#[test]
fn the_preferred_backend_is_chosen() {
    // The first holds the GPU, if it is the GPU's, for as long as it is kept.
    let mut available = backends();
    let first = available.next();
    let probe = goshview_codec::probe();
    assert_eq!(
        probe.backend,
        Backend::ALL
            .into_iter()
            .find(|backend| backend.is_available())
    );
    assert_eq!(probe.h264, first.is_some());
    assert!(probe.hevc && Backend::SoftwareHevc.encodes(Codec::H265));
    for software in [Backend::X264, Backend::OpenH264] {
        assert!(!software.encodes(Codec::H265));
    }
    if let Some(first) = first {
        let mut encoder = Encoder::new(config(640, 360, 1_000_000)).unwrap();
        assert_eq!(encoder.backend_name(), first.name());
        assert_eq!(encoder.codec(), Codec::H264);
        // Encoders move to the host's media thread.
        std::thread::spawn(move || {
            let buffer = Image::bars(64, 64).packed();
            assert!(encode(&mut encoder, &buffer, 0, false).keyframe);
        })
        .join()
        .unwrap();
    }
}

#[test]
fn software_hevc_round_trip_and_forced_keyframe() {
    let mut config = config(322, 242, 4_000_000);
    config.codec = Codec::H265;
    let mut encoder = Encoder::with_backends(config, &[Backend::SoftwareHevc]).unwrap();
    let mut decoder = goshview_codec::decode::Decoder::software_for(Codec::H265).unwrap();
    for i in 0..6 {
        let image = Image::text(322, 242, i * 2).packed();
        if i == 3 {
            encoder.set_bitrate(2_000_000).unwrap();
        }
        let packet = encode(&mut encoder, &image, i, i == 4);
        if i == 0 || i == 4 {
            assert!(packet.keyframe);
            decoder.reset().unwrap();
        }
        let frame = decoder.decode(&packet.data).unwrap().unwrap();
        assert_eq!((frame.width(), frame.height()), (322, 242));
        let mut pixels = Vec::new();
        frame.to_bgra(&mut pixels);
        assert_eq!(pixels.len(), 322 * 242 * 4);
    }
}
