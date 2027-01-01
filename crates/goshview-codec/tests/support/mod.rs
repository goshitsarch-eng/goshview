//! Pictures to encode, and ways to look at what comes back.

// Each test binary uses its own part of this.
#![allow(dead_code)]

#[path = "../../src/ffi/abi_check.rs"]
pub mod abi_check;
pub mod bitstream;
pub mod decoder;

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use goshview_codec::Backend;
use goshview_codec::convert::I420;
use goshview_media::{Codec, EncoderConfig, Frame, PixelFormat, Pixels};

pub const FORMATS: [PixelFormat; 10] = [
    PixelFormat::Xrgb8888,
    PixelFormat::Argb8888,
    PixelFormat::Xbgr8888,
    PixelFormat::Abgr8888,
    PixelFormat::Bgrx8888,
    PixelFormat::Bgra8888,
    PixelFormat::Rgbx8888,
    PixelFormat::Rgba8888,
    PixelFormat::Xbgr2101010,
    PixelFormat::Abgr2101010,
];

/// The backends that encode H.264 here, most preferred first.
/// `GOSHVIEW_REQUIRE_X264`, `GOSHVIEW_REQUIRE_OPENH264` and
/// `GOSHVIEW_REQUIRE_VAAPI_ENCODE` turn a missing one into a failure.
///
/// While a loop over them is at the GPU's, it holds [`gpu`], so that tests
/// running side by side take the GPU in turn.
pub fn backends() -> Backends {
    let backends: Vec<Backend> = Backend::ALL
        .into_iter()
        .filter(|&backend| available(backend, Codec::H264))
        .collect();
    Backends {
        rest: backends.into_iter(),
        gpu: None,
    }
}

pub struct Backends {
    rest: std::vec::IntoIter<Backend>,
    gpu: Option<MutexGuard<'static, ()>>,
}

impl Iterator for Backends {
    type Item = Backend;

    fn next(&mut self) -> Option<Backend> {
        self.gpu = None;
        let backend = self.rest.next()?;
        if matches!(
            backend,
            Backend::Vaapi | Backend::MediaFoundation | Backend::VideoToolbox
        ) {
            self.gpu = Some(gpu());
        }
        Some(backend)
    }
}

/// Held by a test while it encodes on the GPU. A GPU runs only so many
/// encoders at once, the Apple M5 two, and tests run side by side.
pub fn gpu() -> MutexGuard<'static, ()> {
    static GPU: Mutex<()> = Mutex::new(());
    // A test that failed on the GPU does not stop the others using it.
    GPU.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `backend` encodes `codec` here. Says so if it does not, for a test
/// that then skips it.
pub fn available(backend: Backend, codec: Codec) -> bool {
    let available = backend.encodes(codec);
    if !available {
        let require = match backend {
            Backend::Vaapi => "GOSHVIEW_REQUIRE_VAAPI_ENCODE",
            Backend::SoftwareHevc
            | Backend::SoftwareAvc
            | Backend::MediaFoundation
            | Backend::VideoToolbox => return false,
            Backend::X264 => "GOSHVIEW_REQUIRE_X264",
            Backend::OpenH264 => "GOSHVIEW_REQUIRE_OPENH264",
            _ => return false,
        };
        assert!(
            std::env::var_os(require).is_none(),
            "{require} is set but {} cannot encode {codec:?}",
            backend.name()
        );
        eprintln!(
            "skipping {}: it cannot encode {codec:?} here",
            backend.name()
        );
    }
    available
}

pub fn config(width: u32, height: u32, bitrate_bps: u32) -> EncoderConfig {
    EncoderConfig {
        codec: Codec::H264,
        width,
        height,
        fps: 30,
        bitrate_bps,
        h264_profile_idc: 100,
        h264_profile_iop: 0,
        hdr: false,
    }
}

/// An upright picture, independent of how a frame lays it out in memory.
#[derive(Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    rgb: Vec<[u8; 3]>,
}

/// The colours of [`Image::bars`], rows of four. No row or column reads the
/// same backwards, so a flipped or mirrored picture shows.
pub const BARS: [[[u8; 3]; 4]; 3] = [
    [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255]],
    [[0, 0, 0], [255, 255, 0], [0, 255, 255], [255, 0, 255]],
    [
        [128, 128, 128],
        [255, 128, 0],
        [0, 64, 128],
        [200, 120, 160],
    ],
];

impl Image {
    pub fn from_fn(width: u32, height: u32, at: impl Fn(u32, u32) -> [u8; 3]) -> Self {
        let rgb = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| at(x, y))
            .collect();
        Self { width, height, rgb }
    }

    /// Twelve flat blocks of colour.
    pub fn bars(width: u32, height: u32) -> Self {
        Self::from_fn(width, height, |x, y| {
            BARS[(y * 3 / height) as usize][(x * 4 / width) as usize]
        })
    }

    /// Smooth ramps under slanted stripes: any row or column put in the wrong
    /// place changes many pixels.
    pub fn slants(width: u32, height: u32) -> Self {
        Self::from_fn(width, height, |x, y| {
            let stripe = if (x + 2 * y) % 48 < 24 { 60 } else { 0 };
            [
                (x * 180 / width + stripe) as u8,
                (y * 180 / height + stripe) as u8,
                ((x + y) * 90 / (width + height) + 60) as u8,
            ]
        })
    }

    /// Rows of small glyphs on white, `shift` pixels scrolled up.
    pub fn text(width: u32, height: u32, shift: u32) -> Self {
        Self::from_fn(width, height, |x, y| {
            let y = y + shift;
            let (line, column) = (y / 16, x / 8);
            let inked = y % 16 < 12 && x % 8 < 6 && (line * 7 + column) % 11 != 0 && {
                let dot = x % 8 / 2 + y % 16 / 2 * 3 + line * 31 + column * 17;
                dot.wrapping_mul(2_654_435_761) >> 29 < 3
            };
            if inked { [20; 3] } else { [255; 3] }
        })
    }

    pub fn noise(width: u32, height: u32, seed: u32) -> Self {
        let mut random = Random::new(seed);
        let rgb = (0..width * height)
            .map(|_| {
                let [r, g, b, _] = random.next().to_le_bytes();
                [r, g, b]
            })
            .collect();
        Self { width, height, rgb }
    }

    /// Lays the picture out as `format` with `padding` junk bytes after each
    /// row, rows running bottom to top if `bottom_up`.
    pub fn buffer(&self, format: PixelFormat, padding: usize, bottom_up: bool) -> Buffer {
        let stride = self.width as usize * 4 + padding;
        let mut data = vec![0xa5; stride * self.height as usize];
        for (y, row) in self.rgb.chunks_exact(self.width as usize).enumerate() {
            let y = if bottom_up {
                self.height as usize - 1 - y
            } else {
                y
            };
            for (x, &rgb) in row.iter().enumerate() {
                data[y * stride + x * 4..][..4].copy_from_slice(&pack(format, rgb));
            }
        }
        Buffer {
            width: self.width,
            height: self.height,
            stride: stride as u32,
            format,
            bottom_up,
            data,
        }
    }

    pub fn packed(&self) -> Buffer {
        self.buffer(PixelFormat::Xrgb8888, 0, false)
    }

    /// The top left corner.
    pub fn cropped(&self, width: u32, height: u32) -> Self {
        Self::from_fn(width, height, |x, y| {
            self.rgb[(y * self.width + x) as usize]
        })
    }

    /// A window `width` wide starting `left` pixels in.
    pub fn cropped_at(&self, left: u32, width: u32) -> Self {
        Self::from_fn(width, self.height, |x, y| {
            self.rgb[(y * self.width + left + x) as usize]
        })
    }

    /// The I420 an encoder of the given size should be handed.
    pub fn i420(&self, width: u32, height: u32) -> I420 {
        let mut picture = I420::new(width, height);
        picture.load(&self.packed().frame()).unwrap();
        picture
    }
}

/// One pixel in memory. The unused bits are set, as junk that must be ignored.
fn pack(format: PixelFormat, [r, g, b]: [u8; 3]) -> [u8; 4] {
    use PixelFormat as F;
    match format {
        F::Xrgb8888 | F::Argb8888 => [b, g, r, 0x7f],
        F::Xbgr8888 | F::Abgr8888 => [r, g, b, 0x7f],
        F::Bgrx8888 | F::Bgra8888 => [0x7f, r, g, b],
        F::Rgbx8888 | F::Rgba8888 => [0x7f, b, g, r],
        F::Xbgr2101010 | F::Abgr2101010 => {
            // Eight bits widened to ten, so the low two vary.
            let wide = |c: u8| u32::from(c) << 2 | u32::from(c) >> 6;
            (1 << 30 | wide(b) << 20 | wide(g) << 10 | wide(r)).to_le_bytes()
        }
    }
}

pub struct Buffer {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub bottom_up: bool,
    pub data: Vec<u8>,
}

impl Buffer {
    pub fn frame(&self) -> Frame<'_> {
        Frame {
            width: self.width,
            height: self.height,
            pixels: Pixels::Memory {
                data: &self.data,
                stride: self.stride,
                format: self.format,
            },
            captured: clock(0),
            y_invert: self.bottom_up,
            settle: false,
            cursor_shape: None,
        }
    }

    /// The frame as captured `index` thirtieths of a second in.
    pub fn frame_at(&self, index: u32) -> Frame<'_> {
        Frame {
            captured: clock(index),
            ..self.frame()
        }
    }
}

fn clock(index: u32) -> Instant {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    *START.get_or_init(Instant::now) + Duration::from_secs(1) / 30 * index
}

/// BT.709 limited range worked out in floating point, apart from the integer
/// formulas under test.
pub fn yuv([r, g, b]: [u8; 3]) -> [f64; 3] {
    let [r, g, b] = [r, g, b].map(|c| f64::from(c) / 255.0);
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [
        16.0 + 219.0 * luma,
        128.0 + 224.0 * (b - luma) / 1.8556,
        128.0 + 224.0 * (r - luma) / 1.5748,
    ]
}

/// Checks the middle of each of the twelve blocks of a decoded picture of
/// [`Image::bars`].
pub fn assert_bars(picture: &decoder::Picture, context: &str) {
    for (row, colours) in BARS.iter().enumerate() {
        for (column, &colour) in colours.iter().enumerate() {
            let x = picture.width * (2 * column + 1) / 8;
            let y = picture.height * (2 * row + 1) / 6;
            let chroma = y / 2 * (picture.width / 2) + x / 2;
            let got = [
                picture.y[y * picture.width + x],
                picture.u[chroma],
                picture.v[chroma],
            ];
            let want = yuv(colour);
            assert!(
                got.iter()
                    .zip(want)
                    .all(|(&got, want)| (f64::from(got) - want).abs() <= 4.0),
                "{context}: block {column},{row} of {colour:?} came out as {got:?}, not {want:?}"
            );
        }
    }
}

/// Peak signal to noise ratio of a decoded picture's three planes against what
/// the encoder was given.
pub fn psnr(picture: &decoder::Picture, source: &I420) -> [f64; 3] {
    assert_eq!(
        (picture.width, picture.height),
        (source.width() as usize, source.height() as usize)
    );
    let plane = |got: &[u8], want: &[u8], stride: usize, width: usize| {
        let error: u64 = got
            .chunks_exact(width)
            .zip(want.chunks_exact(stride))
            .flat_map(|(got, want)| got.iter().zip(want))
            .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
            .sum();
        10.0 * (255.0f64.powi(2) * got.len() as f64 / (error as f64).max(1e-9)).log10()
    };
    [
        plane(&picture.y, source.y(), source.y_stride(), picture.width),
        plane(
            &picture.u,
            source.u(),
            source.uv_stride(),
            picture.width / 2,
        ),
        plane(
            &picture.v,
            source.v(),
            source.uv_stride(),
            picture.width / 2,
        ),
    ]
}

/// Xorshift, for repeatable junk.
pub struct Random(u32);

impl Random {
    pub fn new(seed: u32) -> Self {
        Self(seed.wrapping_mul(2_654_435_761) | 1)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0
    }

    pub fn below(&mut self, limit: u32) -> u32 {
        self.next() % limit
    }
}
