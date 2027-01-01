//! The GPU's encoder, through VA-API: HEVC, which `decode.rs` has no decoder
//! for, and what is particular to a GPU. H.264 on the GPU also takes its turn
//! in every test of `decode.rs`.
//!
//! Skipped, with a word of why, where no GPU encodes in a way the backend can
//! use. `GOSHVIEW_REQUIRE_VAAPI_ENCODE=1` makes that a failure.
//!
//! One test decodes HEVC with this crate's own decoder, where there is a GPU
//! for that; the others read the stream's structure. To see the pictures of
//! another decoder, have `streams_for_another_decoder` write some out, decode
//! them with something else and compare with the `source.i420` beside them:
//!
//! ```sh
//! GOSHVIEW_STREAMS=/some/directory cargo test -p goshview-codec --release \
//!     --test vaapi -- --ignored streams_for_another_decoder
//! gst-launch-1.0 -q filesrc location=h265-2000k.h265 ! h265parse ! avdec_h265 \
//!     ! videoconvert ! video/x-raw,format=I420 ! filesink location=decoded.i420
//! ```

mod support;

use std::sync::MutexGuard;

use goshview_codec::convert::I420;
use goshview_codec::{Backend, EncodeError, Encoder};
use goshview_media::{Codec, EncoderConfig, VideoEncoder};
use support::bitstream::{self, Colour};
use support::{Buffer, Image, available, config, decoder, gpu, psnr};

const VPS: u8 = 32;
const SPS: u8 = 33;
const PPS: u8 = 34;

/// BT.709 in limited range with the sRGB curve, which is what the encoders
/// are handed.
const COLOUR: Colour = Colour {
    full_range: false,
    primaries: 1,
    transfer: 13,
    matrix: 1,
};

fn hevc(width: u32, height: u32, bitrate_bps: u32) -> EncoderConfig {
    EncoderConfig {
        codec: Codec::H265,
        ..config(width, height, bitrate_bps)
    }
}

/// The GPU, for a test to hold while it encodes `codec` there. `None`, having
/// said why, where it cannot.
fn turn(codec: Codec) -> Option<MutexGuard<'static, ()>> {
    available(Backend::Vaapi, codec).then(gpu)
}

fn start(config: EncoderConfig) -> Encoder {
    let encoder = Encoder::with_backends(config, &[Backend::Vaapi]).unwrap();
    assert_eq!(encoder.backend_name(), "vaapi");
    assert_eq!(encoder.codec(), config.codec);
    encoder
}

/// An encoded access unit, copied out of the encoder.
struct Packet {
    data: Vec<u8>,
    keyframe: bool,
}

/// Every frame comes back encoded from the call that took it.
fn encode(encoder: &mut Encoder, buffer: &Buffer, index: u32, force: bool) -> Packet {
    let packet = encoder
        .encode(&buffer.frame_at(index), force)
        .unwrap()
        .expect("every frame is encoded");
    Packet {
        data: packet.data.to_vec(),
        keyframe: packet.keyframe,
    }
}

/// Shapes that move four pixels a frame, sixteen frames of them.
fn moving(width: u32, height: u32) -> Vec<Image> {
    let wide = Image::slants(width + 64, height);
    (0..16).map(|i| wide.cropped_at(i * 4, width)).collect()
}

fn hevc_types(data: &[u8]) -> Vec<u8> {
    bitstream::nals(data)
        .iter()
        .map(|nal| nal[0] >> 1 & 0x3f)
        .collect()
}

/// Checks that an HEVC access unit is one whole picture, with all three
/// parameter sets in front of it if it is a keyframe, and says whether it is.
fn check_hevc(data: &[u8], context: &str) -> bool {
    let nals = bitstream::nals(data);
    let types = hevc_types(data);
    // Slices come below 32, and the first of a picture says so.
    let pictures = nals
        .iter()
        .zip(&types)
        .filter(|&(nal, &kind)| kind < 32 && nal[2] & 0x80 != 0)
        .count();
    assert_eq!(pictures, 1, "{context}: {types:?}");
    let slices: Vec<u8> = types.iter().copied().filter(|&kind| kind < 32).collect();
    // BLA, IDR and CRA pictures.
    let keyframe = slices.iter().all(|kind| (16..=21).contains(kind));
    assert!(
        keyframe || slices.iter().all(|&kind| kind < 16),
        "{context}: {types:?}"
    );
    let at = |kind| types.iter().position(|&t| t == kind);
    if keyframe {
        let (vps, sps, pps) = (at(VPS), at(SPS), at(PPS));
        let slice = types.iter().position(|&kind| kind < 32);
        assert!(
            vps.is_some() && vps < sps && sps < pps && pps < slice,
            "{context}: {types:?}"
        );
    } else {
        assert!(
            [VPS, SPS, PPS].iter().all(|&kind| at(kind).is_none()),
            "{context}: {types:?}"
        );
    }
    keyframe
}

/// What these tests read of an HEVC sequence parameter set.
#[derive(Debug, PartialEq, Eq)]
struct HevcSps {
    profile_idc: u32,
    level_idc: u32,
    /// The picture a decoder shows, with the conformance window taken off.
    size: (u32, u32),
    /// `log2_max_pic_order_cnt_lsb`.
    order_count_bits: u32,
    /// `sps_max_num_reorder_pics` of the highest sub-layer.
    reorder: u32,
    /// `None` if the set says nothing of colours, or has parts not read here
    /// in front of where it would.
    colour: Option<Colour>,
}

struct Bits {
    bytes: Vec<u8>,
    at: usize,
}

impl Bits {
    fn get(&mut self, count: u32) -> u32 {
        (0..count).fold(0, |value, _| {
            let bit = self.bytes[self.at / 8] >> (7 - self.at % 8) & 1;
            self.at += 1;
            value << 1 | u32::from(bit)
        })
    }

    fn flag(&mut self) -> bool {
        self.get(1) == 1
    }

    fn unsigned(&mut self) -> u32 {
        let mut zeros = 0;
        while !self.flag() {
            zeros += 1;
        }
        (1 << zeros) - 1 + self.get(zeros)
    }
}

/// Reads the sequence parameter set of an HEVC access unit that has one.
fn hevc_sps(access_unit: &[u8]) -> HevcSps {
    let nals = bitstream::nals(access_unit);
    let nal = nals
        .iter()
        .find(|nal| nal[0] >> 1 & 0x3f == SPS)
        .expect("no sequence parameter set");
    // Emulation prevention removed.
    let mut bytes: Vec<u8> = Vec::new();
    for &byte in &nal[2..] {
        if byte == 3 && bytes.ends_with(&[0, 0]) {
            continue;
        }
        bytes.push(byte);
    }
    let mut bits = Bits { bytes, at: 0 };
    bits.get(4);
    let sub_layers = bits.get(3);
    bits.get(1);
    // The general profile, tier and level.
    bits.get(3);
    let profile_idc = bits.get(5);
    bits.at += 80;
    let level_idc = bits.get(8);
    let present: Vec<(bool, bool)> = (0..sub_layers)
        .map(|_| (bits.flag(), bits.flag()))
        .collect();
    if sub_layers > 0 {
        bits.at += 2 * (8 - sub_layers as usize);
    }
    for (profile, level) in present {
        bits.at += if profile { 88 } else { 0 } + if level { 8 } else { 0 };
    }
    bits.unsigned();
    let chroma = bits.unsigned();
    assert_eq!(chroma, 1, "not 4:2:0");
    let (width, height) = (bits.unsigned(), bits.unsigned());
    let window: Vec<u32> = if bits.flag() {
        (0..4).map(|_| bits.unsigned()).collect()
    } else {
        vec![0; 4]
    };
    // The window is counted in chroma samples.
    let size = (
        width - 2 * (window[0] + window[1]),
        height - 2 * (window[2] + window[3]),
    );
    assert_eq!((bits.unsigned(), bits.unsigned()), (0, 0), "not 8 bits");
    let order_count_bits = bits.unsigned() + 4;
    let from = if bits.flag() { 0 } else { sub_layers };
    let mut reorder = 0;
    for _ in from..=sub_layers {
        bits.unsigned();
        reorder = bits.unsigned();
        bits.unsigned();
    }
    let colour = hevc_colour(&mut bits, order_count_bits);
    HevcSps {
        profile_idc,
        level_idc,
        size,
        order_count_bits,
        reorder,
        colour,
    }
}

/// Reads on from the block sizes to the colours in the usability information.
fn hevc_colour(bits: &mut Bits, order_count_bits: u32) -> Option<Colour> {
    for _ in 0..6 {
        bits.unsigned();
    }
    // Scaling lists of the set's own are not read.
    if bits.flag() && bits.flag() {
        return None;
    }
    bits.get(2);
    if bits.flag() {
        bits.get(8);
        bits.unsigned();
        bits.unsigned();
        bits.get(1);
    }
    // Nor are reference picture sets.
    if bits.unsigned() != 0 {
        return None;
    }
    if bits.flag() {
        for _ in 0..bits.unsigned() {
            bits.get(order_count_bits + 1);
        }
    }
    bits.get(2);
    if !bits.flag() {
        return None;
    }
    if bits.flag() && bits.get(8) == 255 {
        bits.get(32);
    }
    if bits.flag() {
        bits.get(1);
    }
    if !bits.flag() {
        return None;
    }
    bits.get(3);
    let full_range = bits.flag();
    if !bits.flag() {
        return None;
    }
    Some(Colour {
        full_range,
        primaries: bits.get(8) as u8,
        transfer: bits.get(8) as u8,
        matrix: bits.get(8) as u8,
    })
}

#[test]
fn hevc_streams_are_well_formed() {
    let Some(_gpu) = turn(Codec::H265) else {
        return;
    };
    // Sides that are whole blocks, and sides the stream has to crop.
    for (width, height) in [(1280, 720), (642, 362)] {
        let frames: Vec<Buffer> = moving(width, height).iter().map(Image::packed).collect();
        let mut encoder = start(hevc(width, height, 2_000_000));
        let forced = [17, 18, 30];
        let mut sets = Vec::new();
        for index in 0..40 {
            let context = format!("{width}x{height} frame {index}");
            let force = forced.contains(&index);
            let packet = encode(&mut encoder, &frames[index % 16], index as u32, force);
            let keyframe = check_hevc(&packet.data, &context);
            assert_eq!(packet.keyframe, keyframe, "{context}");
            // A keyframe when asked, at once, and at no other time.
            assert_eq!(keyframe, index == 0 || force, "{context}");
            if keyframe {
                let sps = hevc_sps(&packet.data);
                // Main.
                assert_eq!(sps.profile_idc, 1, "{context}");
                assert_eq!(sps.size, (width, height), "{context}");
                // Pictures come out of a decoder in the order they went in.
                assert_eq!(sps.reorder, 0, "{context}");
                assert_eq!(sps.colour, Some(COLOUR), "{context}");
                sets.push(sps);
            }
        }
        // Every keyframe describes the same stream.
        assert!(sets.windows(2).all(|pair| pair[0] == pair[1]), "{sets:?}");
        eprintln!("vaapi HEVC {width}x{height}: {:?}", sets[0]);
    }
}

#[test]
fn hevc_follows_the_bitrate() {
    let Some(_gpu) = turn(Codec::H265) else {
        return;
    };
    // Noise takes every bit it is given, so the rate shows.
    let frames: Vec<Buffer> = (0..6)
        .map(|seed| Image::noise(640, 360, seed).packed())
        .collect();
    let mut encoder = start(hevc(640, 360, 20_000_000));
    let mut index = 0;
    let mut run = |encoder: &mut Encoder, count: u32| {
        let mut sizes = Vec::new();
        for _ in 0..count {
            let packet = encode(encoder, &frames[index as usize % 6], index, false);
            check_hevc(&packet.data, &format!("frame {index}"));
            sizes.push(packet.data.len());
            index += 1;
        }
        sizes
    };
    // The GPU's own rate control runs over on the first pictures and then
    // under until it has made up for them, which takes some seconds.
    let opening = run(&mut encoder, 150).iter().sum::<usize>() as f64 * 8.0 / 5.0;
    // Bits per second over the last second of two.
    let mut measure = |encoder: &mut Encoder| {
        let sizes = run(encoder, 60);
        sizes[30..].iter().sum::<usize>() as f64 * 8.0
    };
    let settled = measure(&mut encoder);
    encoder.set_bitrate(40_000_000).unwrap();
    let raised = measure(&mut encoder);
    encoder.set_bitrate(20_000_000).unwrap();
    let lowered = measure(&mut encoder);
    let context = format!(
        "{opening:.0} over the first five seconds, {settled:.0}, then {raised:.0}, then {lowered:.0}"
    );
    eprintln!("vaapi HEVC bitrate: {context}");
    for (rate, target) in [
        (opening, 20e6),
        (settled, 20e6),
        (raised, 40e6),
        (lowered, 20e6),
    ] {
        assert!((0.7 * target..1.3 * target).contains(&rate), "{context}");
    }
    // Rates out of range are held to the limits, not refused.
    encoder.set_bitrate(0).unwrap();
    encoder.set_bitrate(u32::MAX).unwrap();
    encode(&mut encoder, &frames[0], 0, false);
}

/// The Apple M5 writes a slice header no decoder takes when its count of
/// pictures wraps. A keyframe starts the count again, so one has to come
/// first.
#[test]
fn hevc_keyframes_come_before_the_picture_count_wraps() {
    let Some(_gpu) = turn(Codec::H265) else {
        return;
    };
    let still = Image::text(320, 240, 0).packed();
    let mut encoder = start(hevc(320, 240, 1_000_000));
    let first = encode(&mut encoder, &still, 0, false);
    assert!(first.keyframe);
    let wrap = 1u32 << hevc_sps(&first.data).order_count_bits;
    if wrap > 8192 {
        eprintln!("skipping: the picture count wraps only every {wrap} pictures");
        return;
    }
    let keyframes: Vec<u32> = (1..wrap + 50)
        .filter(|&index| {
            let packet = encode(&mut encoder, &still, index, false);
            assert_eq!(
                packet.keyframe,
                check_hevc(&packet.data, &format!("{index}"))
            );
            packet.keyframe
        })
        .collect();
    eprintln!("vaapi HEVC: the count wraps every {wrap} pictures; keyframes at {keyframes:?}");
    // One, shortly before the wrap would have happened.
    assert_eq!(keyframes.len(), 1, "{keyframes:?}");
    assert!((wrap - 32..wrap).contains(&keyframes[0]), "{keyframes:?}");
}

/// H.264 counts frames in far fewer bits than HEVC, so a stream with no
/// keyframe but its first wraps many times over. Every picture has to come
/// out of a decoder all the same, and be the one that went in.
#[test]
fn h264_decodes_through_many_wraps_of_its_counts() {
    let Some(_gpu) = turn(Codec::H264) else {
        return;
    };
    // The M5 counts frames in five bits, so this is five times round.
    const COUNT: usize = 160;
    let (width, height) = (640, 360);
    let images = moving(width, height);
    let frames: Vec<Buffer> = images.iter().map(Image::packed).collect();
    let sources: Vec<I420> = images.iter().map(|i| i.i420(width, height)).collect();
    for profile in [66, 100] {
        let mut config = config(width, height, 2_000_000);
        config.h264_profile_idc = profile;
        let mut encoder = start(config);
        let mut decoder = decoder::Decoder::new();
        let mut pictures = Vec::new();
        let mut held = 0;
        for index in 0..COUNT {
            let packet = encode(&mut encoder, &frames[index % 16], index as u32, false);
            assert_eq!(packet.keyframe, index == 0, "frame {index}");
            match decoder.push(&packet.data) {
                Some(picture) => pictures.push(picture),
                None => held += 1,
            }
        }
        pictures.extend(decoder.finish());
        assert_eq!(pictures.len(), COUNT, "profile {profile}");
        let mut worst = f64::INFINITY;
        let mut total = 0.0;
        for (index, picture) in pictures.iter().enumerate() {
            let quality = psnr(picture, &sources[index % 16])[0];
            // The frame before would be a poor match.
            let other = psnr(picture, &sources[(index + 15) % 16])[0];
            assert!(
                quality > 30.0 && quality > other + 3.0,
                "profile {profile} frame {index}: {quality:.1} dB, {other:.1} dB against its neighbour"
            );
            worst = worst.min(quality);
            total += quality;
        }
        eprintln!(
            "vaapi H.264 profile {profile}: {COUNT} pictures decoded, luma PSNR mean {:.1} dB, worst {worst:.1} dB; the decoder held {held} back",
            total / COUNT as f64
        );
    }
}

/// Luma PSNR of a picture from this crate's own decoder against what went in.
fn luma_psnr(picture: &goshview_codec::decode::Picture<'_>, source: &I420) -> f64 {
    assert_eq!(
        (picture.width(), picture.height()),
        (source.width() as usize, source.height() as usize)
    );
    let error: u64 = picture
        .y_rows()
        .zip(source.y().chunks(source.y_stride()))
        .flat_map(|(got, want)| got.iter().zip(want))
        .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
        .sum();
    let samples = (picture.width() * picture.height()) as f64;
    10.0 * (255.0f64.powi(2) * samples / (error as f64).max(1e-9)).log10()
}

/// What the GPU encodes as HEVC, the viewer's decoder turns back into the
/// pictures that went in: every one, in order, past the keyframe the encoder
/// makes before its picture count wraps, and at a size that is cropped.
#[test]
fn hevc_from_the_gpu_decodes_to_what_went_in() {
    use goshview_codec::decode;

    let Some(_gpu) = turn(Codec::H265) else {
        return;
    };
    if !decode::decodes_h265() {
        eprintln!("skipping: nothing here decodes H.265");
        return;
    }
    // The second is no whole number of blocks either way.
    for (width, height, count) in [(640, 360, 2100), (1284, 722, 48)] {
        let images = moving(width, height);
        let frames: Vec<Buffer> = images.iter().map(Image::packed).collect();
        let sources: Vec<I420> = images.iter().map(|i| i.i420(width, height)).collect();
        let mut encoder = start(hevc(width, height, 3_000_000));
        let mut decoder = decode::Decoder::for_codec(Codec::H265).expect("a decoder");
        assert!(decoder.is_hardware());
        let (mut worst, mut total, mut keyframes) = (f64::INFINITY, 0.0, 0);
        for index in 0..count {
            // One asked for part of the way, as a viewer that lost a packet does.
            let packet = encode(&mut encoder, &frames[index % 16], index as u32, index == 30);
            keyframes += usize::from(packet.keyframe);
            let picture = decoder
                .decode(&packet.data)
                .unwrap_or_else(|error| panic!("{width}x{height} frame {index}: {error}"))
                .unwrap_or_else(|| panic!("{width}x{height} frame {index}: held back"));
            let quality = luma_psnr(&picture, &sources[index % 16]);
            let other = luma_psnr(&picture, &sources[(index + 15) % 16]);
            assert!(
                quality > 30.0 && quality > other + 3.0,
                "{width}x{height} frame {index}: {quality:.1} dB, {other:.1} dB against its neighbour"
            );
            worst = worst.min(quality);
            total += quality;
        }
        // The first, the one asked for, and one before each wrap of the count.
        assert_eq!(keyframes, 2 + count / 2040, "{width}x{height}");
        eprintln!(
            "vaapi HEVC {width}x{height}: {count} pictures decoded on the GPU, luma PSNR mean {:.1} dB, worst {worst:.1} dB",
            total / count as f64
        );
    }
}

#[test]
fn software_hevc_is_available_even_without_vaapi() {
    let config = hevc(640, 360, 2_000_000);
    let software = [Backend::X264, Backend::OpenH264];
    match Encoder::with_backends(config, &software) {
        Err(EncodeError::NoBackend(tried)) => assert_eq!(tried.len(), 2),
        Err(other) => panic!("{other}"),
        Ok(encoder) => panic!("{} encodes HEVC", encoder.backend_name()),
    }
    assert!(goshview_codec::probe().hevc);
    assert_eq!(goshview_codec::sizes(Codec::H265), None);
    let cpu = Encoder::with_backends(config, &[Backend::SoftwareHevc]).unwrap();
    assert_eq!(cpu.backend_name(), "sw_hevc");
    if !Backend::Vaapi.encodes(Codec::H265)
        && !Backend::MediaFoundation.encodes(Codec::H265)
        && !Backend::VideoToolbox.encodes(Codec::H265)
    {
        assert_eq!(Encoder::new(config).unwrap().backend_name(), "sw_hevc");
    }
}

#[test]
fn pictures_the_gpu_does_not_take_are_refused_at_the_start() {
    let Some(_gpu) = turn(Codec::H265) else {
        return;
    };
    let sizes = goshview_codec::hardware_sizes(Codec::H265).expect("the GPU encodes HEVC");
    eprintln!("vaapi HEVC takes {sizes:?}");
    let (min, max) = (sizes.min, sizes.max);
    // The widest picture of the smallest height, and of the most pixels.
    let tallest = (sizes.max_pixels / u64::from(max.0)) as u32 / 16 * 16;
    // Scaled to whatever size the encoder is for.
    let bars = Image::bars(320, 240).packed();
    for (width, height) in [min, (max.0, min.1), (max.0, tallest.min(max.1))] {
        let mut encoder = start(hevc(width, height, 4_000_000));
        let packet = encode(&mut encoder, &bars, 0, false);
        assert!(check_hevc(&packet.data, &format!("{width}x{height}")));
        assert_eq!(hevc_sps(&packet.data).size, (width, height));
    }
    let mut outside = vec![(max.0 + 16, min.1), (min.0, max.1 + 16)];
    if min.0 > 16 && min.1 > 16 {
        outside.extend([(min.0 - 2, min.1), (min.0, min.1 - 2)]);
    }
    if tallest < max.1 {
        outside.push((max.0, tallest + 16));
    }
    for (width, height) in outside {
        for codec in [Codec::H264, Codec::H265] {
            let config = EncoderConfig {
                codec,
                ..config(width, height, 4_000_000)
            };
            // H.264 may be allowed more pixels than HEVC.
            if codec == Codec::H264 && (width, height) == (max.0, tallest + 16) {
                continue;
            }
            let result = Encoder::with_backends(config, &[Backend::Vaapi]);
            assert!(
                matches!(result, Err(EncodeError::NoBackend(_))),
                "{codec:?} {width}x{height}"
            );
        }
        // Outside the GPU bounds, only software may accept this size.
        let config = hevc(width, height, 4_000_000);
        let cpu = Encoder::with_backends(config, &[Backend::SoftwareHevc]).is_ok();
        assert_eq!(
            Encoder::new(config).map(|e| e.backend_name()).ok(),
            cpu.then_some("sw_hevc")
        );
    }
    // H.264 goes to software, if there is any.
    let software = [Backend::X264, Backend::OpenH264];
    if min.0 > 16 && software.iter().any(|backend| backend.is_available()) {
        let encoder = Encoder::new(config(min.0 - 2, min.1, 4_000_000)).unwrap();
        assert_ne!(encoder.backend_name(), "vaapi");
    }
}

/// A GPU runs only so many encoders at once. One more has to start somewhere,
/// not fail on every frame.
#[test]
fn encoders_the_gpu_has_no_room_for_go_to_software() {
    let Some(_gpu) = turn(Codec::H264) else {
        return;
    };
    let software = [Backend::X264, Backend::OpenH264];
    if !software.iter().any(|backend| backend.is_available()) {
        eprintln!("skipping: there is no software encoder to go to");
        return;
    }
    let buffer = Image::bars(640, 360).packed();
    let mut encoders: Vec<Encoder> = (0..5)
        .map(|_| Encoder::new(config(640, 360, 2_000_000)).unwrap())
        .collect();
    assert_eq!(encoders[0].backend_name(), "vaapi");
    for index in 0..4 {
        for encoder in &mut encoders {
            let packet = encode(encoder, &buffer, index, false);
            assert_eq!(packet.keyframe, index == 0, "{}", encoder.backend_name());
        }
    }
    let names: Vec<&str> = encoders.iter().map(|e| e.backend_name()).collect();
    eprintln!("five encoders at once: {names:?}");
}

/// Writes streams and the pictures they were made from, for decoding with
/// something else. See the top of this file.
#[test]
#[ignore = "writes files for checking by hand; set GOSHVIEW_STREAMS"]
fn streams_for_another_decoder() {
    let directory = std::path::PathBuf::from(
        std::env::var_os("GOSHVIEW_STREAMS").expect("GOSHVIEW_STREAMS names a directory"),
    );
    let (width, height) = (1280, 720);
    let images = moving(width, height);
    let frames: Vec<Buffer> = images.iter().map(Image::packed).collect();
    let mut source = Vec::new();
    for index in 0..90 {
        let picture = images[index % 16].i420(width, height);
        let rows = |plane: &[u8], stride: usize, width: usize| -> Vec<u8> {
            plane
                .chunks(stride)
                .flat_map(|row| &row[..width])
                .copied()
                .collect()
        };
        let (wide, half) = (width as usize, width as usize / 2);
        source.extend(rows(picture.y(), picture.y_stride(), wide));
        source.extend(rows(picture.u(), picture.uv_stride(), half));
        source.extend(rows(picture.v(), picture.uv_stride(), half));
    }
    std::fs::write(directory.join("source.i420"), &source).unwrap();
    for (codec, name) in [(Codec::H264, "h264"), (Codec::H265, "h265")] {
        let Some(_gpu) = turn(codec) else {
            continue;
        };
        for bitrate in [500_000, 2_000_000, 8_000_000] {
            let mut encoder = start(EncoderConfig {
                codec,
                ..config(width, height, bitrate)
            });
            let mut stream = Vec::new();
            for index in 0..90 {
                // One keyframe in the middle, as a viewer might ask for.
                let packet = encode(&mut encoder, &frames[index % 16], index as u32, index == 45);
                stream.extend(packet.data);
            }
            let file = format!("{name}-{}k.{name}", bitrate / 1000);
            std::fs::write(directory.join(&file), &stream).unwrap();
            println!(
                "{file}: 90 frames of {width}x{height} at 30 a second, {:.0} kbit/s",
                stream.len() as f64 * 8.0 / 3.0 / 1000.0
            );
        }
        // Long enough for every count in the stream to wrap, with no keyframe
        // asked for. A decoder should find 5000 pictures in it.
        let small: Vec<Buffer> = moving(320, 240).iter().map(Image::packed).collect();
        let mut encoder = start(EncoderConfig {
            codec,
            ..config(320, 240, 1_000_000)
        });
        let mut stream = Vec::new();
        let mut keyframes = Vec::new();
        for index in 0..5000 {
            let packet = encode(&mut encoder, &small[index % 16], index as u32, false);
            if packet.keyframe {
                keyframes.push(index);
            }
            stream.extend(packet.data);
        }
        let file = format!("{name}-long.{name}");
        std::fs::write(directory.join(&file), &stream).unwrap();
        println!("{file}: 5000 frames of 320x240, keyframes at {keyframes:?}");
    }
}
