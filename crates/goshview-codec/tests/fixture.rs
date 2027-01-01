//! A few stored frames every decoder must turn into the very same pictures:
//! H.264 and H.265 leave a decoder no freedom. It needs no encoder, so it runs
//! where only the system's decoder is, as on a Mac without libopenh264.

use goshview_codec::decode::{self, Decoder, Picture};
use goshview_media::Codec;

/// Five access units of High profile, 130 by 98, each behind its length. The
/// first and last are keyframes.
const UNITS: &[u8] = include_bytes!("data/pictures.units");

/// The planes of each picture, hashed (FNV-1a). Taken from OpenH264.
const PICTURES: [u64; 5] = [
    17_819_348_592_787_487_517,
    15_539_341_603_374_192_854,
    3_453_390_627_854_833_441,
    16_428_264_638_847_765_789,
    7_376_619_353_324_870_235,
];

/// Six access units of H.265 from a hardware encoder, 324 by 242. The first
/// and fifth are keyframes.
const H265_UNITS: &[u8] = include_bytes!("data/pictures-h265.units");

/// Their pictures, hashed the same way. Taken from FFmpeg's decoder.
const H265_PICTURES: [u64; 6] = [
    6_998_864_080_855_836_373,
    2_624_921_448_928_581_411,
    1_209_121_643_829_063_351,
    15_804_718_572_514_059_741,
    7_472_655_079_252_089_581,
    11_755_730_768_204_630_030,
];

fn units() -> Vec<&'static [u8]> {
    split(UNITS)
}

fn split(mut rest: &'static [u8]) -> Vec<&'static [u8]> {
    let mut units = Vec::new();
    while let Some((length, after)) = rest.split_first_chunk::<4>() {
        let (unit, after) = after.split_at(u32::from_be_bytes(*length) as usize);
        units.push(unit);
        rest = after;
    }
    units
}

fn hash(picture: &Picture<'_>) -> u64 {
    let (mut u, mut v) = (Vec::new(), Vec::new());
    picture.chroma(&mut u, &mut v);
    let luma = picture.y_rows().flatten();
    luma.chain(&u)
        .chain(&v)
        .fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        })
}

fn size(picture: &Picture<'_>) -> (usize, usize) {
    (picture.width(), picture.height())
}

thread_local! {
    /// The size of the pictures `decode` last gave.
    static SIZE: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// Every picture of `units`, the ones held back included.
fn decode(decoder: &mut Decoder, units: &[&[u8]]) -> Vec<u64> {
    let mut pictures = Vec::new();
    for unit in units {
        let picture = decoder.decode(unit).expect("decodes");
        pictures.extend(
            picture
                .as_ref()
                .map(|picture| (size(picture), hash(picture))),
        );
    }
    let last = decoder.flush().expect("flushes");
    pictures.extend(last.as_ref().map(|picture| (size(picture), hash(picture))));
    let (sizes, hashes): (Vec<_>, Vec<u64>) = pictures.into_iter().unzip();
    assert!(sizes.iter().all(|&found| found == sizes[0]));
    SIZE.set(sizes[0]);
    hashes
}

#[test]
fn the_stored_frames_give_the_stored_pictures() {
    let mut decoder = Decoder::new().expect("a decoder");
    let units = units();
    assert_eq!(decode(&mut decoder, &units), PICTURES);
    assert_eq!(SIZE.get(), (130, 98));

    // Started over, a keyframe alone is enough.
    decoder.reset().expect("resets");
    assert_eq!(decode(&mut decoder, &units[4..]), PICTURES[4..]);
}

#[test]
fn software_hevc_decodes_and_recovers() {
    let decoder = Decoder::software_for(Codec::H265).unwrap();
    assert!(!decoder.is_hardware());
    check_hevc(decoder);
}

#[test]
fn the_stored_h265_frames_give_the_stored_pictures() {
    if !decode::decodes_h265() {
        assert!(
            std::env::var_os("GOSHVIEW_REQUIRE_VAAPI").is_none(),
            "GOSHVIEW_REQUIRE_VAAPI is set but nothing here decodes H.265"
        );
        eprintln!("skipping: nothing here decodes H.265");
        assert!(Decoder::hardware_only(Codec::H265).is_err());
        return;
    }
    let decoder = Decoder::hardware_only(Codec::H265).expect("a decoder");
    assert!(decoder.is_hardware());
    check_hevc(decoder);
}

fn check_hevc(mut decoder: Decoder) {
    let units = split(H265_UNITS);
    assert_eq!(decode(&mut decoder, &units), H265_PICTURES);
    assert_eq!(SIZE.get(), (324, 242));

    // A picture whose reference never came is refused, not guessed at.
    decoder.reset().expect("resets");
    assert!(decoder.decode(units[1]).is_err(), "no keyframe yet");
    decoder
        .decode(units[0])
        .expect("a keyframe")
        .expect("a picture");
    assert!(decoder.decode(units[2]).is_err(), "unit 1 never arrived");
    // Started over, a keyframe alone is enough.
    decoder.reset().expect("resets");
    assert_eq!(decode(&mut decoder, &units[4..]), H265_PICTURES[4..]);
}
