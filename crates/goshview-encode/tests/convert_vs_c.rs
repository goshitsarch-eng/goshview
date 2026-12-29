//! Compares the colour conversion byte for byte with
//! `linux/src/encoder/tr_sw_csc.c`.

#[path = "support/c_csc.rs"]
mod c_csc;
mod support;

use c_csc::{CConverter, Planes};
use goshview_encode::convert::I420;
use goshview_media::PixelFormat;
use support::{Buffer, FORMATS, Random};

/// The formats the C converts. It has no case for the ten bit ones.
fn eight_bit() -> impl Iterator<Item = PixelFormat> {
    use PixelFormat as F;
    FORMATS
        .into_iter()
        .filter(|f| !matches!(f, F::Xbgr2101010 | F::Abgr2101010))
}

fn rows(plane: &[u8], stride: usize, width: usize) -> Vec<u8> {
    plane
        .chunks_exact(stride)
        .flat_map(|row| &row[..width])
        .copied()
        .collect()
}

fn planes(picture: &I420) -> Planes {
    let width = picture.width() as usize;
    Planes {
        y: rows(picture.y(), picture.y_stride(), width),
        u: rows(picture.u(), picture.uv_stride(), width / 2),
        v: rows(picture.v(), picture.uv_stride(), width / 2),
    }
}

fn junk(
    random: &mut Random,
    format: PixelFormat,
    width: u32,
    height: u32,
    padding: u32,
    bottom_up: bool,
) -> Buffer {
    let stride = width * 4 + padding;
    let data = (0..stride * height)
        .map(|_| (random.next() >> 11) as u8)
        .collect();
    Buffer {
        width,
        height,
        stride,
        format,
        bottom_up,
        data,
    }
}

fn check(c: &CConverter, picture: &mut I420, buffer: &Buffer) {
    let (width, height) = (picture.width(), picture.height());
    let expected = c.convert(buffer, width, height).expect("C accepts it");
    picture.load(&buffer.frame()).unwrap();
    let got = planes(picture);
    // Not `assert_eq`, which would print whole pictures.
    assert!(
        got == expected,
        "{:?} {}x{} (stride {}, bottom up {}) to {width}x{height} differs from C",
        buffer.format,
        buffer.width,
        buffer.height,
        buffer.stride,
        buffer.bottom_up,
    );
}

#[test]
fn every_eight_bit_format_matches() {
    let Some(c) = CConverter::build("formats") else {
        return;
    };
    let mut random = Random::new(1);
    for format in eight_bit() {
        for bottom_up in [false, true] {
            // Same size, odd to even, up and down.
            for (from, to) in [
                ((64, 48), (64, 48)),
                ((66, 50), (66, 50)),
                ((67, 49), (66, 48)),
                ((128, 96), (64, 48)),
                ((31, 17), (96, 64)),
            ] {
                let buffer = junk(&mut random, format, from.0, from.1, 12, bottom_up);
                check(&c, &mut I420::new(to.0, to.1), &buffer);
            }
        }
    }
}

#[test]
fn random_shapes_match() {
    let Some(c) = CConverter::build("shapes") else {
        return;
    };
    let mut random = Random::new(2);
    let formats: Vec<_> = eight_bit().collect();
    // One picture is reused while the source width changes under it, which
    // exercises the cached column table.
    let mut picture = I420::new(34, 20);
    for round in 0..3000 {
        let format = formats[random.below(8) as usize];
        let (width, height) = (1 + random.below(90), 1 + random.below(60));
        let padding = random.below(3) * 7;
        let bottom_up = random.below(2) == 1;
        let buffer = junk(&mut random, format, width, height, padding, bottom_up);
        if round % 100 == 0 {
            picture = I420::new(2 + 2 * random.below(40), 2 + 2 * random.below(30));
        }
        check(&c, &mut picture, &buffer);
        // Straight through, when the sides allow.
        if width % 2 == 0 && height % 2 == 0 {
            check(&c, &mut I420::new(width, height), &buffer);
        }
    }
}

#[test]
fn large_frames_match() {
    let Some(c) = CConverter::build("large") else {
        return;
    };
    let mut random = Random::new(3);
    for (from, to) in [
        ((1920, 1080), (1920, 1080)),
        ((2560, 1440), (1280, 720)),
        ((1366, 768), (1920, 1080)),
    ] {
        let buffer = junk(&mut random, PixelFormat::Xrgb8888, from.0, from.1, 0, false);
        check(&c, &mut I420::new(to.0, to.1), &buffer);
    }
}

#[test]
fn both_refuse_the_same_frames() {
    let Some(c) = CConverter::build("refusals") else {
        return;
    };
    let mut random = Random::new(4);
    let mut picture = I420::new(4, 2);
    let mut refused = |buffer: &Buffer| {
        assert!(c.convert(buffer, 4, 2).is_none());
        assert!(picture.load(&buffer.frame()).is_err());
    };
    let mut short_stride = junk(&mut random, PixelFormat::Xrgb8888, 4, 2, 0, false);
    short_stride.stride = 12;
    refused(&short_stride);
    let mut short_data = junk(&mut random, PixelFormat::Xrgb8888, 4, 2, 4, false);
    short_data.data.pop();
    refused(&short_data);
}

/// The C converts ten bit frames as though they were XRGB8888. Here each
/// channel keeps its top eight bits, which must give what C makes of the same
/// colours in an eight bit layout.
#[test]
fn ten_bit_frames_match_their_eight_bit_colours() {
    let Some(c) = CConverter::build("ten-bit") else {
        return;
    };
    let mut random = Random::new(5);
    let eight = junk(&mut random, PixelFormat::Abgr8888, 80, 46, 0, false);
    for format in [PixelFormat::Xbgr2101010, PixelFormat::Abgr2101010] {
        let data = eight
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                let [r, g, b] = [p[0], p[1], p[2]].map(|c| u32::from(c) << 2 | random.below(4));
                (random.below(4) << 30 | b << 20 | g << 10 | r).to_le_bytes()
            })
            .collect();
        let ten = Buffer {
            data,
            format,
            ..junk(&mut Random::new(6), format, 80, 46, 0, false)
        };
        for (width, height) in [(80, 46), (40, 22)] {
            let expected = c.convert(&eight, width, height).unwrap();
            let mut picture = I420::new(width, height);
            picture.load(&ten.frame()).unwrap();
            assert!(planes(&picture) == expected, "{format:?} {width}x{height}");
        }
    }
}
