//! A few stored frames every decoder must turn into the very same pictures:
//! H.264 leaves a decoder no freedom. It needs no encoder, so it runs where
//! only the system's decoder is, as on a Mac without libopenh264.

use goshview_codec::decode::{Decoder, Picture};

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

fn units() -> Vec<&'static [u8]> {
    let mut rest = UNITS;
    let mut units = Vec::new();
    while let Some((length, after)) = rest.split_first_chunk::<4>() {
        let (unit, after) = after.split_at(u32::from_be_bytes(*length) as usize);
        units.push(unit);
        rest = after;
    }
    units
}

fn hash(picture: &Picture<'_>) -> u64 {
    assert_eq!((picture.width(), picture.height()), (130, 98));
    let (mut u, mut v) = (Vec::new(), Vec::new());
    picture.chroma(&mut u, &mut v);
    let luma = picture.y_rows().flatten();
    luma.chain(&u)
        .chain(&v)
        .fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        })
}

/// Every picture of `units`, the ones held back included.
fn decode(decoder: &mut Decoder, units: &[&[u8]]) -> Vec<u64> {
    let mut pictures = Vec::new();
    for unit in units {
        pictures.extend(decoder.decode(unit).expect("decodes").as_ref().map(hash));
    }
    pictures.extend(decoder.flush().expect("flushes").as_ref().map(hash));
    pictures
}

#[test]
fn the_stored_frames_give_the_stored_pictures() {
    let mut decoder = Decoder::new().expect("a decoder");
    let units = units();
    assert_eq!(decode(&mut decoder, &units), PICTURES);

    // Started over, a keyframe alone is enough.
    decoder.reset().expect("resets");
    assert_eq!(decode(&mut decoder, &units[4..]), PICTURES[4..]);
}
